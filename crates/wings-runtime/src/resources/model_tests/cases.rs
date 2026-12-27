use super::*;

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_add(0x9e37_79b9_7f4a_7c15))
    }
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn range(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }
}

fn generate_ops(seed: u64, count: usize) -> Vec<Op> {
    let mut rng = Rng::new(seed);
    let mut ops = Vec::with_capacity(count);
    let acct_count = 10; // rt0, t0, t1, p00, p01, p10, p11, rt1, ot0, op0
    for _ in 0..count {
        let op = match rng.range(12) {
            0 => {
                let acct = rng.range(acct_count);
                let bytes = [0, 64, 4096, 32 * 1024, 70 * 1024][rng.range(5)];
                let processes = [0, 0, 1][rng.range(3)];
                let messages = [0, 1, 2][rng.range(3)];
                let requests = [0, 1, 2][rng.range(3)];
                Op::Reserve {
                    acct,
                    amount: Resources {
                        bytes,
                        processes,
                        messages,
                        requests,
                    },
                }
            }
            1 => Op::ReserveBytes {
                acct: rng.range(acct_count),
                bytes: [0, 128, 8192, 48 * 1024][rng.range(4)],
            },
            2 => Op::MergeSameAccount {
                dst_idx: rng.range(32),
                src_idx: rng.range(32),
            },
            3 => Op::ResizeBytes {
                ticket_idx: rng.range(32),
                target_bytes: [0, 64, 2048, 40 * 1024, 80 * 1024][rng.range(5)],
            },
            4 => Op::Transfer {
                ticket_idx: rng.range(32),
                target: rng.range(acct_count),
            },
            5 => Op::ReserveRequestEnvelope {
                acct: 3 + rng.range(4), // processes under rt0
                bytes: [64, 512, 16 * 1024][rng.range(3)],
            },
            6 => Op::ForwardRequest {
                req_idx: rng.range(32),
                target: 3 + rng.range(4),
                publish_ok: rng.range(2) == 0,
            },
            7 => Op::ConvertEnvelopeRoundtrip {
                env_idx: rng.range(32),
                release_raw: rng.range(2) == 0,
            },
            8 => Op::ReserveActor {
                acct: 3 + rng.range(4),
                bytes: [128, 4096, 70 * 1024][rng.range(3)],
            },
            9 => Op::ReleaseReservation {
                ticket_idx: rng.range(32),
            },
            10 => Op::ReleaseRawEnvelope {
                env_idx: rng.range(32),
            },
            _ => Op::ReleaseActor {
                actor_idx: rng.range(32),
            },
        };
        ops.push(op);
    }
    ops
}

#[test]
fn calibration_runtime_request_exhaustion_rolls_back_all_three_levels() {
    let rt_limit = Resources {
        bytes: 1 << 20,
        processes: 8,
        messages: 64,
        requests: 2,
    };
    let t_limit = Resources {
        bytes: 1 << 19,
        processes: 4,
        messages: 32,
        requests: 4,
    };
    let p_limit = Resources {
        bytes: 1 << 18,
        processes: 2,
        messages: 16,
        requests: 4,
    };
    let runtime = ResourceAccount::runtime_accounted(rt_limit).unwrap();
    let tenant = runtime.tenant_accounted(t_limit).unwrap();
    let process = tenant.process_accounted(p_limit).unwrap();

    let held_reqs = runtime
        .reserve(Resources {
            requests: 2,
            ..Resources::default()
        })
        .unwrap();
    let before = [&process, &tenant, &runtime].map(ResourceAccount::used);

    // Requesting bytes + 1 message + 1 request must fail at Runtime and leave all 4 dims unchanged.
    let err = process
        .reserve_checked(Resources {
            bytes: 256,
            messages: 1,
            requests: 1,
            ..Resources::default()
        })
        .err();
    assert!(matches!(
        err,
        Some(crate::RuntimeError::ResourceExhausted(detail))
            if detail.level == ResourceLevel::Runtime
                && detail.dimension == ResourceDimension::Requests
    ));
    assert_eq!(
        [&process, &tenant, &runtime].map(ResourceAccount::used),
        before
    );

    // Retrying without the request succeeds immediately, and releasing returns to `before`.
    let ok = process
        .reserve_checked(Resources {
            bytes: 256,
            messages: 1,
            ..Resources::default()
        })
        .unwrap();
    drop(ok);
    assert_eq!(
        [&process, &tenant, &runtime].map(ResourceAccount::used),
        before
    );
    drop(held_reqs);
}

#[test]
fn field_width_truncation_and_adjacent_packed_isolation() {
    // Configured limits above field widths saturate to the field maximum.
    let runtime = ResourceAccount::runtime(Resources {
        bytes: u64::MAX,
        processes: u64::MAX,
        messages: u64::MAX,
        requests: u64::MAX,
    });
    assert_eq!(
        runtime.limit(),
        Resources {
            bytes: BYTES_FIELD_MAX,
            processes: COUNT_FIELD_MAX,
            messages: MESSAGES_FIELD_MAX,
            requests: COUNT_FIELD_MAX,
        }
    );

    // Fill bytes to exact field max, verify messages stays 0 and +1 byte fails without touching messages.
    let b_full = runtime
        .reserve_checked(Resources {
            bytes: BYTES_FIELD_MAX,
            ..Resources::default()
        })
        .unwrap();
    assert_eq!(runtime.used().bytes, BYTES_FIELD_MAX);
    assert_eq!(runtime.used().messages, 0);
    assert!(matches!(
        runtime
            .reserve_checked(Resources {
                bytes: 1,
                ..Resources::default()
            })
            .err(),
        Some(crate::RuntimeError::ResourceExhausted(detail))
            if detail.level == ResourceLevel::Runtime
                && detail.dimension == ResourceDimension::Bytes
    ));
    assert_eq!(runtime.used().messages, 0);

    // Fill messages to exact field max alongside full bytes; verify +1 message fails and bytes stays exact.
    let m_full = runtime
        .reserve_checked(Resources {
            messages: MESSAGES_FIELD_MAX,
            ..Resources::default()
        })
        .unwrap();
    assert_eq!(runtime.used().bytes, BYTES_FIELD_MAX);
    assert_eq!(runtime.used().messages, MESSAGES_FIELD_MAX);
    assert!(matches!(
        runtime
            .reserve_checked(Resources {
                messages: 1,
                ..Resources::default()
            })
            .err(),
        Some(crate::RuntimeError::ResourceExhausted(detail))
            if detail.level == ResourceLevel::Runtime
                && detail.dimension == ResourceDimension::Messages
    ));
    assert_eq!(runtime.used().bytes, BYTES_FIELD_MAX);
    drop((b_full, m_full));
    assert_eq!(runtime.used(), Resources::default());

    // Same isolation check for processes + requests in word[1].
    let p_full = runtime
        .reserve_checked(Resources {
            processes: COUNT_FIELD_MAX,
            ..Resources::default()
        })
        .unwrap();
    let r_full = runtime
        .reserve_checked(Resources {
            requests: COUNT_FIELD_MAX,
            ..Resources::default()
        })
        .unwrap();
    assert_eq!(runtime.used().processes, COUNT_FIELD_MAX);
    assert_eq!(runtime.used().requests, COUNT_FIELD_MAX);
    assert!(matches!(
        runtime
            .reserve_checked(Resources {
                processes: 1,
                ..Resources::default()
            })
            .err(),
        Some(crate::RuntimeError::ResourceExhausted(detail))
            if detail.level == ResourceLevel::Runtime
                && detail.dimension == ResourceDimension::Processes
    ));
    assert!(matches!(
        runtime
            .reserve_checked(Resources {
                requests: 1,
                ..Resources::default()
            })
            .err(),
        Some(crate::RuntimeError::ResourceExhausted(detail))
            if detail.level == ResourceLevel::Runtime
                && detail.dimension == ResourceDimension::Requests
    ));
    assert_eq!(runtime.used().processes, COUNT_FIELD_MAX);
    assert_eq!(runtime.used().requests, COUNT_FIELD_MAX);
    drop((p_full, r_full));
    assert_eq!(runtime.used(), Resources::default());

    // Over-width request deltas are rejected without changing usage.
    for bad in [
        Resources {
            bytes: BYTES_FIELD_MAX + 1,
            ..Resources::default()
        },
        Resources {
            processes: COUNT_FIELD_MAX + 1,
            ..Resources::default()
        },
        Resources {
            messages: MESSAGES_FIELD_MAX + 1,
            ..Resources::default()
        },
        Resources {
            requests: COUNT_FIELD_MAX + 1,
            ..Resources::default()
        },
    ] {
        assert!(matches!(
            runtime.reserve_checked(bad).err(),
            Some(crate::RuntimeError::ResourceExhausted(detail))
                if detail.level == ResourceLevel::Runtime
        ));
        assert_eq!(runtime.used(), Resources::default());
    }
}

#[test]
fn request_envelope_raw_release_order_and_actor_rollback_conserve_quotas() {
    let limit = Resources {
        bytes: 4096,
        processes: 2,
        messages: 4,
        requests: 4,
    };
    let runtime = ResourceAccount::runtime(limit);
    let tenant = runtime.tenant(limit).unwrap();
    let process = tenant.process(limit).unwrap();

    // Swap release order of (envelope, request): env first then req, and req first then env.
    for release_env_first in [true, false] {
        let (bytes, req) = process.reserve_request_envelope_raw(512).unwrap();
        assert_eq!(
            process.used(),
            Resources {
                bytes: 512,
                messages: 1,
                requests: 1,
                ..Resources::default()
            }
        );
        if release_env_first {
            process.release_envelope_raw(u64::from(bytes), 1, false);
            assert_eq!(
                process.used(),
                Resources {
                    requests: 1,
                    ..Resources::default()
                }
            );
            drop(req);
        } else {
            drop(req);
            assert_eq!(
                process.used(),
                Resources {
                    bytes: 512,
                    messages: 1,
                    ..Resources::default()
                }
            );
            process.release_envelope_raw(u64::from(bytes), 1, false);
        }
        assert_eq!(runtime.used(), Resources::default());
    }

    // `reserve_actor` failing on bytes must refund the process slot.
    let err = process.reserve_actor(limit.bytes + 1).err();
    assert!(matches!(
        err,
        Some(crate::RuntimeError::ResourceExhausted(detail))
            if detail.level == ResourceLevel::Process
                && detail.dimension == ResourceDimension::Bytes
    ));
    assert_eq!(process.used(), Resources::default());
    assert_eq!(runtime.used(), Resources::default());

    let actor_res = process.reserve_actor(1024).unwrap();
    let raw_bytes = actor_res.into_raw_actor_bytes();
    assert_eq!(
        runtime.used(),
        Resources {
            bytes: 1024,
            processes: 1,
            ..Resources::default()
        }
    );
    process.refund_actor(raw_bytes);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn last_owner_drop_refunds_accounted_child_metadata_along_parent_path() {
    let bootstrap = ResourceAccount::runtime_accounted(Resources {
        bytes: 1 << 20,
        ..Resources::default()
    })
    .unwrap()
    .used()
    .bytes;
    let tenant_meta = arc_inner_bytes::<AccountNode>() + SHARD_TABLE_BYTES as u64;
    let process_meta = arc_inner_bytes::<AccountNode>();
    let big = Resources {
        bytes: 1 << 20,
        processes: 8,
        messages: 8,
        requests: 8,
    };
    let runtime = ResourceAccount::runtime_accounted(big).unwrap();
    let tenant = runtime.tenant_accounted(big).unwrap();
    let process = tenant.process_accounted(big).unwrap();
    let ticket = process.reserve_bytes(256).unwrap();
    assert_eq!(
        runtime.used().bytes,
        bootstrap + tenant_meta + process_meta + 256
    );
    assert_eq!(tenant.used().bytes, process_meta + 256);

    drop(process);
    // Process account stays alive via `ticket`.
    assert_eq!(
        runtime.used().bytes,
        bootstrap + tenant_meta + process_meta + 256
    );
    drop(ticket);
    // Dropping the last holder releases both the business bytes and process metadata.
    assert_eq!(tenant.used().bytes, 0);
    assert_eq!(runtime.used().bytes, bootstrap + tenant_meta);
    drop(tenant);
    assert_eq!(runtime.used().bytes, bootstrap);
}

fn sample_count(default: u64) -> u64 {
    std::env::var("WINGS_RELIABILITY_SAMPLES")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(default)
}

#[test]
fn differential_quota_sequences_match_model_in_both_reconciliation_modes() {
    let samples = sample_count(40);
    for seed in 1u64..=samples {
        let ops = generate_ops(seed, 80);
        shrink::check_sequence(&ops, Mode::StepDrain, seed);
        shrink::check_sequence(&ops, Mode::Continuous, seed);
    }
}
