use serde::{Deserialize, Serialize};
use std::sync::Mutex;

pub const MAX_TRACE_EVENTS: usize = 65_536;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TraceEvent {
    Schedule {
        worker: usize,
        slot: u32,
        generation: u32,
        handler: u16,
    },
    TimerFired {
        slot: u32,
        generation: u32,
        handler: u16,
        at_ms: u64,
    },
    RequestTimedOut {
        slot: u32,
        generation: u32,
        at_ms: u64,
    },
    HostInput {
        capability: String,
        payload_len: usize,
        status: u32,
        at_ms: u64,
    },
    ActorExited {
        slot: u32,
        generation: u32,
        reason: i64,
        at_ms: u64,
    },
    TimeAdvanced {
        to_ms: u64,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeterministicTrace {
    events: Vec<TraceEvent>,
    capacity: usize,
    truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TraceReplayError {
    IncompleteTrace {
        side: &'static str,
        recorded: usize,
        capacity: usize,
    },
    Diverged {
        index: usize,
        expected: Box<TraceEvent>,
        actual: Box<TraceEvent>,
    },
    LengthMismatch {
        expected: usize,
        actual: usize,
    },
}

impl std::fmt::Display for TraceReplayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::IncompleteTrace {
                side,
                recorded,
                capacity,
            } => write!(
                f,
                "{side} trace is incomplete (truncated at {recorded}/{capacity} events)"
            ),
            Self::Diverged {
                index,
                expected,
                actual,
            } => write!(
                f,
                "trace diverged at event {index}: expected {expected:?}, got {actual:?}"
            ),
            Self::LengthMismatch { expected, actual } => write!(
                f,
                "trace length mismatch: expected {expected} events, got {actual}"
            ),
        }
    }
}

impl std::error::Error for TraceReplayError {}

impl DeterministicTrace {
    pub fn events(&self) -> &[TraceEvent] {
        &self.events
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn is_truncated(&self) -> bool {
        self.truncated
    }

    pub fn verify_replay(&self, actual: &Self) -> Result<(), TraceReplayError> {
        if self.truncated {
            return Err(TraceReplayError::IncompleteTrace {
                side: "expected",
                recorded: self.events.len(),
                capacity: self.capacity,
            });
        }
        if actual.truncated {
            return Err(TraceReplayError::IncompleteTrace {
                side: "replay",
                recorded: actual.events.len(),
                capacity: actual.capacity,
            });
        }
        for (index, (expected, got)) in self.events.iter().zip(actual.events.iter()).enumerate() {
            if expected != got {
                return Err(TraceReplayError::Diverged {
                    index,
                    expected: Box::new(expected.clone()),
                    actual: Box::new(got.clone()),
                });
            }
        }
        if self.events.len() != actual.events.len() {
            return Err(TraceReplayError::LengthMismatch {
                expected: self.events.len(),
                actual: actual.events.len(),
            });
        }
        Ok(())
    }
}

struct TraceBuffer {
    events: Vec<TraceEvent>,
    capacity: usize,
    truncated: bool,
}

pub(crate) struct TraceLog {
    inner: Mutex<TraceBuffer>,
}

impl TraceLog {
    pub(crate) fn new(capacity: usize) -> Self {
        let cap = capacity.min(MAX_TRACE_EVENTS);
        Self {
            inner: crate::native::sync::mutex(TraceBuffer {
                events: Vec::with_capacity(cap.min(1024)),
                capacity: cap,
                truncated: false,
            }),
        }
    }

    pub(crate) fn record(&self, event: TraceEvent) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.events.len() < guard.capacity {
            guard.events.push(event);
        } else {
            guard.truncated = true;
        }
    }

    pub(crate) fn snapshot(&self) -> DeterministicTrace {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        DeterministicTrace {
            events: guard.events.clone(),
            capacity: guard.capacity,
            truncated: guard.truncated,
        }
    }
}
