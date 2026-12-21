use std::fmt;

use crate::ResourceLevel;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuntimeError {
    ResourceExhausted(ResourceLevel),
    RequestTableFull,
    SchedulerClosed,
    SchedulerDraining,
    WorkerIndexOutOfRange,
    StackPoolExhausted,
    StackPoolUnbound,
    ProcessFailed,
    HeapCapacityExhausted,
    StalePid,
    ForeignPid,
    UnknownHandler,
    InvalidHandler,
    InvalidCapability,
    InvalidArguments(&'static str),
    ArgumentCountMismatch,
    ScalarArgumentMismatch,
    ReferencePayloadMismatch,
    ByteBufferTooLarge,
    OneWayHandlerRequired,
    RequestDeadlineOverflow,
    SupervisorCapacityExhausted,
    StaleSupervisorChild,
    TimerFailure,
    StackSizeOverflow,
    RequestTimedOut,
    RequestCancelled,
    RequestAlreadyConsumed,
    ManagedHandlerFailed,
    Other(&'static str),
}

impl RuntimeError {
    pub fn is_backpressure(message: &str) -> bool {
        message == Self::RequestTableFull.as_str()
            || [
                ResourceLevel::Runtime,
                ResourceLevel::Tenant,
                ResourceLevel::Process,
            ]
            .iter()
            .any(|level| message == Self::ResourceExhausted(*level).as_str())
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ResourceExhausted(ResourceLevel::Runtime) => {
                "resource_exhausted at Runtime account"
            }
            Self::ResourceExhausted(ResourceLevel::Tenant) => {
                "resource_exhausted at Tenant account"
            }
            Self::ResourceExhausted(ResourceLevel::Process) => {
                "resource_exhausted at Process account"
            }
            Self::RequestTableFull => "request_table_full",
            Self::SchedulerClosed => "scheduler is closed",
            Self::SchedulerDraining => "scheduler is draining",
            Self::WorkerIndexOutOfRange => "scheduler worker index out of range",
            Self::StackPoolExhausted => "execution stack pool exhausted",
            Self::StackPoolUnbound => "accounted stack pool must be bound to a process",
            Self::ProcessFailed => "scalar process has failed and must be restarted",
            Self::HeapCapacityExhausted => "record heap capacity exhausted",
            Self::StalePid => "stale scheduler Pid",
            Self::ForeignPid => "Pid belongs to another scheduler",
            Self::UnknownHandler => "unknown handler",
            Self::InvalidHandler => "invalid handler",
            Self::InvalidCapability => "invalid capability",
            Self::InvalidArguments(msg) => msg,
            Self::ArgumentCountMismatch => "handler argument count mismatch",
            Self::ScalarArgumentMismatch => "scalar argument mismatch",
            Self::ReferencePayloadMismatch => "reference payload mismatch",
            Self::ByteBufferTooLarge => "byte buffer exceeds 65536 bytes",
            Self::OneWayHandlerRequired => "send requires a one-way handler",
            Self::RequestDeadlineOverflow => "request deadline overflow",
            Self::SupervisorCapacityExhausted => "supervisor child capacity exhausted",
            Self::StaleSupervisorChild => "stale or foreign scheduler child ID",
            Self::TimerFailure => "scheduler timer failure",
            Self::StackSizeOverflow => "stack size overflow",
            Self::RequestTimedOut => "request timed out",
            Self::RequestCancelled => "request cancelled",
            Self::RequestAlreadyConsumed => "ingress request result has already been consumed",
            Self::ManagedHandlerFailed => "managed actor handler failed",
            Self::Other(msg) => msg,
        }
    }
}

impl fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::error::Error for RuntimeError {}

impl From<RuntimeError> for String {
    fn from(err: RuntimeError) -> Self {
        Self::from(err.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_error_variants_have_stable_messages_and_conversions() {
        let cases = [
            (
                RuntimeError::ResourceExhausted(ResourceLevel::Runtime),
                "resource_exhausted at Runtime account",
            ),
            (
                RuntimeError::ResourceExhausted(ResourceLevel::Tenant),
                "resource_exhausted at Tenant account",
            ),
            (
                RuntimeError::ResourceExhausted(ResourceLevel::Process),
                "resource_exhausted at Process account",
            ),
            (RuntimeError::RequestTableFull, "request_table_full"),
            (RuntimeError::SchedulerClosed, "scheduler is closed"),
            (RuntimeError::SchedulerDraining, "scheduler is draining"),
            (
                RuntimeError::WorkerIndexOutOfRange,
                "scheduler worker index out of range",
            ),
            (
                RuntimeError::StackPoolExhausted,
                "execution stack pool exhausted",
            ),
            (
                RuntimeError::StackPoolUnbound,
                "accounted stack pool must be bound to a process",
            ),
            (
                RuntimeError::ProcessFailed,
                "scalar process has failed and must be restarted",
            ),
            (
                RuntimeError::HeapCapacityExhausted,
                "record heap capacity exhausted",
            ),
            (RuntimeError::StalePid, "stale scheduler Pid"),
            (RuntimeError::ForeignPid, "Pid belongs to another scheduler"),
            (RuntimeError::UnknownHandler, "unknown handler"),
            (RuntimeError::InvalidHandler, "invalid handler"),
            (RuntimeError::InvalidCapability, "invalid capability"),
            (RuntimeError::InvalidArguments("bad arg"), "bad arg"),
            (
                RuntimeError::ArgumentCountMismatch,
                "handler argument count mismatch",
            ),
            (
                RuntimeError::ScalarArgumentMismatch,
                "scalar argument mismatch",
            ),
            (
                RuntimeError::ReferencePayloadMismatch,
                "reference payload mismatch",
            ),
            (
                RuntimeError::ByteBufferTooLarge,
                "byte buffer exceeds 65536 bytes",
            ),
            (
                RuntimeError::OneWayHandlerRequired,
                "send requires a one-way handler",
            ),
            (
                RuntimeError::RequestDeadlineOverflow,
                "request deadline overflow",
            ),
            (
                RuntimeError::SupervisorCapacityExhausted,
                "supervisor child capacity exhausted",
            ),
            (
                RuntimeError::StaleSupervisorChild,
                "stale or foreign scheduler child ID",
            ),
            (RuntimeError::TimerFailure, "scheduler timer failure"),
            (RuntimeError::StackSizeOverflow, "stack size overflow"),
            (RuntimeError::RequestTimedOut, "request timed out"),
            (RuntimeError::RequestCancelled, "request cancelled"),
            (
                RuntimeError::RequestAlreadyConsumed,
                "ingress request result has already been consumed",
            ),
            (
                RuntimeError::ManagedHandlerFailed,
                "managed actor handler failed",
            ),
            (RuntimeError::Other("custom"), "custom"),
        ];

        for (err, expected) in cases {
            assert_eq!(err.as_str(), expected);
            assert_eq!(err.to_string(), expected);
            let as_string: String = err.into();
            assert_eq!(as_string, expected);
            let dyn_err: &dyn std::error::Error = &err;
            assert_eq!(dyn_err.to_string(), expected);
        }
    }
}
