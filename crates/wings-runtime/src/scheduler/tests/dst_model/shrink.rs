//! Operation language, deterministic PRNG scenario generator, and ddmin
//! delta-debugging shrinker for Actor runtime DST (`dst_model`).

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PressureLevel {
    Runtime,
    Tenant,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum DstOp {
    SpawnWorker {
        slot: usize,
        supervised: bool,
        max_restarts: u32,
        window_ms: u64,
    },
    SendBump {
        slot: usize,
        delta: i64,
        yields: i64,
    },
    IngressAsk {
        slot: usize,
        payload: i64,
        yields: i64,
        timeout_ms: u64,
    },
    PeerAsk {
        caller: usize,
        target: usize,
        payload: i64,
        yields: i64,
        timeout_ms: u64,
    },
    CancelAsk {
        caller: usize,
        pick: usize,
    },
    ArmTimer {
        slot: usize,
        delay_ms: u64,
        delta: i64,
    },
    CancelTimer {
        slot: usize,
        pick: usize,
    },
    MonitorPeer {
        watcher: usize,
        target: usize,
    },
    DemonitorPeer {
        watcher: usize,
        pick: usize,
    },
    DirtyFail {
        slot: usize,
        notify: Option<usize>,
    },
    StopActor {
        slot: usize,
    },
    QuotaSpike {
        level: PressureLevel,
        tight_messages: bool,
        tight_requests: bool,
        tight_bytes: bool,
    },
    ReleaseQuotaSpike,
    AdvanceTime {
        ms: u64,
    },
    WaitQuiescent,
}

pub(super) struct SplitMix64(u64);

impl SplitMix64 {
    pub(super) fn new(seed: u64) -> Self {
        Self(seed ^ 0x9E37_79B9_7F4A_7C15)
    }

    pub(super) fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub(super) fn range(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper.max(1)
    }

    pub(super) fn chance(&mut self, num: usize, den: usize) -> bool {
        self.range(den) < num
    }
}

pub(super) const DST_SLOTS: usize = 5;

pub(super) fn generate_scenario(seed: u64, steps: usize, virtual_time: bool) -> Vec<DstOp> {
    let mut rng = SplitMix64::new(seed);
    let mut ops = Vec::with_capacity(steps + 4);
    // Always seed 3 initial actors (mix of supervised and plain) so early ops hit live slots.
    for slot in 0..3 {
        ops.push(DstOp::SpawnWorker {
            slot,
            supervised: rng.chance(2, 3),
            max_restarts: 1 + rng.range(3) as u32,
            window_ms: 80 + (rng.range(4) as u64) * 60,
        });
    }
    for _ in 0..steps {
        let roll = rng.range(100);
        let op = match roll {
            0..=9 => DstOp::SpawnWorker {
                slot: rng.range(DST_SLOTS),
                supervised: rng.chance(2, 3),
                max_restarts: 1 + rng.range(3) as u32,
                window_ms: 60 + (rng.range(5) as u64) * 50,
            },
            10..=23 => DstOp::SendBump {
                slot: rng.range(DST_SLOTS),
                delta: 1 + rng.range(5) as i64,
                yields: if rng.chance(1, 2) {
                    1 + rng.range(3) as i64
                } else {
                    0
                },
            },
            24..=34 => DstOp::IngressAsk {
                slot: rng.range(DST_SLOTS),
                payload: if rng.chance(1, 6) {
                    -1
                } else {
                    rng.range(200) as i64
                },
                yields: rng.range(3) as i64,
                timeout_ms: if virtual_time {
                    20 + (rng.range(6) as u64) * 30
                } else {
                    250
                },
            },
            35..=49 => DstOp::PeerAsk {
                caller: rng.range(DST_SLOTS),
                target: rng.range(DST_SLOTS),
                payload: if rng.chance(1, 5) {
                    -1
                } else {
                    rng.range(500) as i64
                },
                yields: rng.range(3) as i64,
                timeout_ms: if virtual_time {
                    15 + (rng.range(6) as u64) * 25
                } else {
                    15 + (rng.range(4) as u64) * 15
                },
            },
            50..=55 => DstOp::CancelAsk {
                caller: rng.range(DST_SLOTS),
                pick: rng.range(4),
            },
            56..=65 => DstOp::ArmTimer {
                slot: rng.range(DST_SLOTS),
                delay_ms: if virtual_time {
                    10 + (rng.range(8) as u64) * 20
                } else {
                    3 + (rng.range(4) as u64) * 4
                },
                delta: 1 + rng.range(4) as i64,
            },
            66..=70 => DstOp::CancelTimer {
                slot: rng.range(DST_SLOTS),
                pick: rng.range(4),
            },
            71..=76 => DstOp::MonitorPeer {
                watcher: rng.range(DST_SLOTS),
                target: rng.range(DST_SLOTS),
            },
            77..=79 => DstOp::DemonitorPeer {
                watcher: rng.range(DST_SLOTS),
                pick: rng.range(4),
            },
            80..=85 => DstOp::DirtyFail {
                slot: rng.range(DST_SLOTS),
                notify: rng.chance(1, 2).then(|| rng.range(DST_SLOTS)),
            },
            86..=89 => DstOp::StopActor {
                slot: rng.range(DST_SLOTS),
            },
            90..=92 => DstOp::QuotaSpike {
                level: if rng.chance(1, 2) {
                    PressureLevel::Tenant
                } else {
                    PressureLevel::Runtime
                },
                tight_messages: rng.chance(2, 3),
                tight_requests: rng.chance(2, 3),
                tight_bytes: rng.chance(1, 2),
            },
            93..=95 => DstOp::ReleaseQuotaSpike,
            96..=98 if virtual_time => DstOp::AdvanceTime {
                ms: 15 + (rng.range(8) as u64) * 25,
            },
            _ => DstOp::WaitQuiescent,
        };
        ops.push(op);
    }
    ops
}

fn simplify_op(op: &DstOp) -> Option<DstOp> {
    match op {
        DstOp::SendBump {
            slot,
            delta,
            yields,
        } if *yields > 0 => Some(DstOp::SendBump {
            slot: *slot,
            delta: *delta,
            yields: 0,
        }),
        DstOp::PeerAsk {
            caller,
            target,
            payload,
            yields,
            timeout_ms,
        } if *yields > 0 => Some(DstOp::PeerAsk {
            caller: *caller,
            target: *target,
            payload: *payload,
            yields: 0,
            timeout_ms: *timeout_ms,
        }),
        DstOp::AdvanceTime { ms } if *ms > 10 => Some(DstOp::AdvanceTime { ms: 10 }),
        DstOp::DirtyFail {
            slot,
            notify: Some(_),
        } => Some(DstOp::DirtyFail {
            slot: *slot,
            notify: None,
        }),
        _ => None,
    }
}

/// Delta-debugging (ddmin) shrinker for failing DST scenarios:
/// 1. Binary chunk deletion (complements, then single chunks).
/// 2. Single-operation deletion until fixed point.
/// 3. Parameter simplification (dropping yields/side-effects/long delays).
pub(super) fn shrink_ops<F>(initial: &[DstOp], still_fails: F) -> Vec<DstOp>
where
    F: Fn(&[DstOp]) -> bool,
{
    let mut best = initial.to_vec();
    if best.len() <= 1 || !still_fails(&best) {
        return best;
    }

    let mut granularity = 2usize;
    while best.len() >= 2 {
        let chunk_len = best.len().div_ceil(granularity);
        let mut reduced = false;
        let mut offset = 0usize;
        while offset < best.len() {
            let end = (offset + chunk_len).min(best.len());
            let mut candidate = Vec::with_capacity(best.len() - (end - offset));
            candidate.extend_from_slice(&best[..offset]);
            candidate.extend_from_slice(&best[end..]);
            if !candidate.is_empty() && still_fails(&candidate) {
                best = candidate;
                granularity = granularity.saturating_sub(1).max(2);
                reduced = true;
                break;
            }
            offset = end;
        }
        if !reduced {
            if granularity >= best.len() {
                break;
            }
            granularity = (granularity * 2).min(best.len());
        }
    }

    // Single-op deletion pass to catch residual dependencies missed by chunking.
    let mut changed = true;
    while changed && best.len() > 1 {
        changed = false;
        for idx in (0..best.len()).rev() {
            let mut candidate = best.clone();
            candidate.remove(idx);
            if still_fails(&candidate) {
                best = candidate;
                changed = true;
                break;
            }
        }
    }

    // Parameter simplification pass.
    for idx in 0..best.len() {
        if let Some(simpler) = simplify_op(&best[idx]) {
            let mut candidate = best.clone();
            candidate[idx] = simpler;
            if still_fails(&candidate) {
                best = candidate;
            }
        }
    }
    best
}

#[test]
fn dst_shrinker_minimizes_synthetic_fault_trace() {
    let mut trace = generate_scenario(0xD57_5EED, 55, true);
    // Inject a hidden 2-op failure pattern buried inside noisy traffic.
    trace.insert(
        17,
        DstOp::QuotaSpike {
            level: PressureLevel::Tenant,
            tight_messages: true,
            tight_requests: true,
            tight_bytes: false,
        },
    );
    trace.insert(
        41,
        DstOp::DirtyFail {
            slot: 2,
            notify: Some(1),
        },
    );

    let triggers_bug = |ops: &[DstOp]| {
        let spike_pos = ops.iter().position(|op| {
            matches!(
                op,
                DstOp::QuotaSpike {
                    level: PressureLevel::Tenant,
                    ..
                }
            )
        });
        let fail_pos = ops
            .iter()
            .rposition(|op| matches!(op, DstOp::DirtyFail { slot: 2, .. }));
        matches!((spike_pos, fail_pos), (Some(a), Some(b)) if a < b)
    };
    assert!(triggers_bug(&trace));
    let shrunk = shrink_ops(&trace, triggers_bug);
    assert!(triggers_bug(&shrunk));
    assert_eq!(
        shrunk.len(),
        2,
        "expected shrinker to reduce 60-op trace to minimal 2-op reproducer, got {shrunk:?}"
    );
    assert_eq!(
        shrunk[1],
        DstOp::DirtyFail {
            slot: 2,
            notify: None
        },
        "expected shrinker to simplify unnecessary notify target"
    );
}
