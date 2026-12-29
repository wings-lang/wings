use std::time::{Duration, Instant};

use wings_runtime::{
    CapabilityGrant, FaultFrame, FaultReport, HistogramSnapshot, HostcallError, HostcallResponse,
    MAX_HOSTCALL_PAYLOAD_BYTES, PreemptionToken, RUNTIME_INFO_SCHEMA_VERSION, RejectionMetrics,
    RequestTraceConfig, ResourceAccount, ResourceDimension, ResourceExhaustion, ResourceLevel,
    Resources, RuntimeError, RuntimeInfoSnapshot, SchedulerLatencies, SchedulerMetrics,
    YieldObservation, profiler_enabled, set_profiler_enabled,
};

fn valid_histogram() -> HistogramSnapshot {
    let mut buckets = vec![0u64; 28];
    buckets[0] = 3;
    buckets[2] = 2;
    HistogramSnapshot {
        buckets,
        count: 5,
        sum_ns: 2400,
        max_ns: 900,
    }
}

fn valid_snapshot() -> RuntimeInfoSnapshot {
    RuntimeInfoSnapshot {
        schema_version: RUNTIME_INFO_SCHEMA_VERSION,
        version: "0.0.7".into(),
        draining: false,
        metrics: SchedulerMetrics {
            reactor_wake_writes: 0,
            workers: 2,
            draining: false,
            closed: false,
            live_actors: 1,
            active_actors: 0,
            queued_messages: 0,
            host_io_inflight: 0,
            outbound_tcp_denied: 0,
            completed_messages: 5,
            failed_messages: 0,
            rejected_messages: 0,
            rejections: RejectionMetrics::default(),
            ingress_replies_active: 0,
            requests_active: 0,
            requests_ready: 0,
            requests_replied: 0,
            requests_timed_out: 0,
            requests_cancelled: 0,
            requests_failed: 0,
            timers_pending: 0,
            latencies: SchedulerLatencies {
                ask_lifecycle: valid_histogram(),
                ask_timeout_lag: valid_histogram(),
                execution_slice: valid_histogram(),
                schedule_delay: valid_histogram(),
                gc_pause: valid_histogram(),
            },
            handlers: vec![],
            fault_reports_recorded: 1,
            allocator_requested_bytes: 0,
            allocator_usable_bytes: 0,
            allocator_slack_bytes: 0,
            process_rss_bytes: None,
        },
        fault_count: 1,
        recent_faults: vec![FaultReport {
            pid_slot: 0,
            pid_generation: 1,
            actor: "Main".into(),
            handler: Some("ping".into()),
            source_line: Some(12),
            call_stack: vec![FaultFrame {
                function: "ping".into(),
                source_line: Some(12),
            }],
            reason: "boom".into(),
            fault: Some("Overflow".into()),
            steps_consumed: 10,
            max_steps: 1000,
            heap_allocated: None,
            heap_collections: None,
            elapsed_ms: 1,
        }],
    }
}

#[test]
fn runtime_info_snapshot_validation_checks_all_invariants() {
    let ok = valid_snapshot();
    assert!(ok.validate().is_ok());

    // Wrong schema_version.
    let mut bad = ok.clone();
    bad.schema_version = RUNTIME_INFO_SCHEMA_VERSION + 1;
    assert!(bad.validate().unwrap_err().contains("schema_version"));

    // Blank version string.
    let mut bad = ok.clone();
    bad.version = "   ".into();
    assert!(bad.validate().unwrap_err().contains("empty version"));

    // Draining mismatch between top-level and metrics.
    let mut bad = ok.clone();
    bad.draining = true;
    assert!(bad.validate().unwrap_err().contains("draining"));

    // Fault count mismatch.
    let mut bad = ok.clone();
    bad.fault_count = 2;
    assert!(bad.validate().unwrap_err().contains("fault_count"));

    // Wrong bucket length in each histogram.
    let mut bad = ok.clone();
    bad.metrics.latencies.gc_pause.buckets.pop();
    assert!(bad.validate().unwrap_err().contains("gc_pause"));

    // Bucket sum disagrees with histogram count.
    let mut bad = ok.clone();
    bad.metrics.latencies.ask_lifecycle.count = 99;
    assert!(bad.validate().unwrap_err().contains("ask_lifecycle"));

    let mut bad = ok.clone();
    bad.metrics.latencies.schedule_delay.buckets[0] += 1;
    assert!(bad.validate().unwrap_err().contains("schedule_delay"));
}

#[test]
fn runtime_error_codes_hints_and_backpressure_classification() {
    let ex = ResourceExhaustion::new(
        ResourceLevel::Tenant,
        ResourceDimension::Processes,
        1,
        10,
        Some(10),
    );
    let res_err = RuntimeError::ResourceExhausted(ex);
    assert!(res_err.is_backpressure());
    assert!(res_err.is_resource_exhausted_at(ResourceLevel::Tenant));
    assert!(!res_err.is_resource_exhausted_at(ResourceLevel::Runtime));
    assert_eq!(res_err.resource_exhaustion(), Some(ex));
    assert_eq!(res_err.code(), "resource_exhausted");
    assert!(res_err.hint().is_some());

    assert!(RuntimeError::RequestTableFull.is_backpressure());
    assert_eq!(RuntimeError::RequestTableFull.code(), "request_table_full");
    assert!(RuntimeError::RequestTableFull.hint().is_some());

    assert!(RuntimeError::TimerCapacityExhausted.is_backpressure());
    assert_eq!(
        RuntimeError::TimerCapacityExhausted.code(),
        "timer_capacity_exhausted"
    );
    assert!(RuntimeError::MonitorCapacityExhausted.is_backpressure());
    assert_eq!(
        RuntimeError::MonitorCapacityExhausted.code(),
        "monitor_capacity_exhausted"
    );

    assert!(!RuntimeError::SchedulerDraining.is_backpressure());
    assert_eq!(RuntimeError::SchedulerDraining.code(), "scheduler_draining");
    assert!(RuntimeError::SchedulerDraining.hint().is_some());

    // Non-backpressure errors have distinct stable codes and no hint.
    let non_bp = [
        (RuntimeError::SchedulerClosed, "scheduler_closed"),
        (
            RuntimeError::WorkerIndexOutOfRange,
            "worker_index_out_of_range",
        ),
        (RuntimeError::StackPoolExhausted, "stack_pool_exhausted"),
        (RuntimeError::StackPoolUnbound, "stack_pool_unbound"),
        (RuntimeError::ProcessFailed, "process_failed"),
        (
            RuntimeError::HeapCapacityExhausted,
            "heap_capacity_exhausted",
        ),
        (RuntimeError::StalePid, "stale_pid"),
        (RuntimeError::ForeignPid, "foreign_pid"),
        (RuntimeError::UnknownHandler, "unknown_handler"),
        (RuntimeError::InvalidHandler, "invalid_handler"),
        (RuntimeError::InvalidCapability, "invalid_capability"),
        (RuntimeError::InvalidArguments("x"), "invalid_arguments"),
        (
            RuntimeError::ArgumentCountMismatch,
            "argument_count_mismatch",
        ),
        (
            RuntimeError::ScalarArgumentMismatch,
            "scalar_argument_mismatch",
        ),
        (
            RuntimeError::ReferencePayloadMismatch,
            "reference_payload_mismatch",
        ),
        (RuntimeError::ByteBufferTooLarge, "byte_buffer_too_large"),
        (
            RuntimeError::OneWayHandlerRequired,
            "one_way_handler_required",
        ),
        (
            RuntimeError::RequestDeadlineOverflow,
            "request_deadline_overflow",
        ),
        (
            RuntimeError::SupervisorCapacityExhausted,
            "supervisor_capacity_exhausted",
        ),
        (RuntimeError::StaleSupervisorChild, "stale_supervisor_child"),
        (RuntimeError::TimerFailure, "timer_failure"),
        (RuntimeError::StackSizeOverflow, "stack_size_overflow"),
        (RuntimeError::RequestTimedOut, "request_timed_out"),
        (RuntimeError::RequestCancelled, "request_cancelled"),
        (
            RuntimeError::RequestAlreadyConsumed,
            "request_already_consumed",
        ),
        (RuntimeError::ManagedHandlerFailed, "managed_handler_failed"),
        (RuntimeError::Other("x"), "runtime_error"),
    ];
    for (err, expected_code) in non_bp {
        assert!(!err.is_backpressure(), "{expected_code}");
        assert_eq!(err.code(), expected_code);
        assert_eq!(err.hint(), None, "{expected_code}");
        assert_eq!(err.resource_exhaustion(), None);
        assert!(!err.is_resource_exhausted_at(ResourceLevel::Process));
    }
}

#[test]
fn request_trace_config_histogram_quantiles_and_hostcall_grants() {
    // RequestTraceConfig validation.
    let cfg = RequestTraceConfig::default();
    assert_eq!(cfg.label_argument, 0);
    assert_eq!(cfg.sample_stride, 0);
    assert_eq!(cfg.max_requests, 64);
    assert!(cfg.targets().is_empty());

    let with = cfg.with_targets(&[1, 42, 99]).unwrap();
    assert_eq!(with.targets(), &[1, 42, 99]);

    assert!(cfg.with_targets(&[1, 0, 2]).is_err());
    let too_many: Vec<u64> = (1..=65).collect();
    assert!(cfg.with_targets(&too_many).is_err());

    // HistogramSnapshot quantiles at extreme clamp boundaries.
    let hist = valid_histogram();
    assert_eq!(hist.quantile_upper_ns(-1.0), Some(256));
    assert_eq!(hist.quantile_upper_ns(0.0), Some(256));
    assert_eq!(hist.quantile_upper_ns(0.6), Some(256));
    assert_eq!(hist.quantile_upper_ns(0.8), Some(1024));
    assert_eq!(hist.quantile_upper_ns(2.0), Some(1024));

    let mut unbounded = HistogramSnapshot {
        buckets: vec![0u64; 28],
        count: 1,
        sum_ns: u64::MAX,
        max_ns: u64::MAX,
    };
    unbounded.buckets[27] = 1;
    assert_eq!(unbounded.quantile_upper_ns(0.5), None);

    // CapabilityGrant & HostcallResponse accounting.
    let grant = CapabilityGrant::default()
        .allow("sys.clock")
        .with_max_response_bytes(1024);
    assert!(grant.allows("sys.clock"));
    assert!(!grant.allows("io.tcp"));
    assert_eq!(grant.max_response_bytes(), 1024);
    // Clamps to MAX_HOSTCALL_PAYLOAD_BYTES.
    let clamped = CapabilityGrant::new(["io.log"]).with_max_response_bytes(usize::MAX);
    assert!(clamped.allows("io.log"));
    assert_eq!(clamped.max_response_bytes(), MAX_HOSTCALL_PAYLOAD_BYTES);

    let rt = ResourceAccount::runtime(Resources {
        bytes: 4096,
        ..Resources::default()
    });
    let resp = HostcallResponse::from_bytes(&rt, 128, b"hello").unwrap();
    assert_eq!(rt.used().bytes, 5);
    drop(resp);
    assert_eq!(rt.used().bytes, 0);

    // Exceeding max_bytes yields PayloadTooLarge.
    assert_eq!(
        HostcallResponse::from_bytes(&rt, 4, b"hello").err(),
        Some(HostcallError::PayloadTooLarge)
    );
    // Exceeding account quota yields ResourceExhausted.
    let tiny = ResourceAccount::runtime(Resources {
        bytes: 2,
        ..Resources::default()
    });
    assert!(matches!(
        HostcallResponse::from_bytes(&tiny, 128, b"hello"),
        Err(HostcallError::ResourceExhausted(_))
    ));

    // HostcallResponse::from_vec charges full vector capacity and refunds on drop.
    let mut vec_buf = Vec::with_capacity(64);
    vec_buf.extend_from_slice(b"abc");
    let resp_vec = HostcallResponse::from_vec(&rt, 128, vec_buf).unwrap();
    assert_eq!(rt.used().bytes, 64);
    drop(resp_vec);
    assert_eq!(rt.used().bytes, 0);

    // HostcallError Display messages.
    for err in [
        HostcallError::Unauthorized("io.tcp".into()),
        HostcallError::UnknownCapability("io.bad".into()),
        HostcallError::Cancelled,
        HostcallError::Timeout,
        HostcallError::PayloadTooLarge,
        HostcallError::ResourceExhausted("limit".into()),
        HostcallError::ExecutionFailed("err".into()),
    ] {
        assert!(!err.to_string().is_empty());
    }
}

#[test]
fn yield_observation_latency_and_profiler_toggle() {
    let start = Instant::now();
    let end = start + Duration::from_millis(5);
    let obs = YieldObservation {
        requested_at: start,
        yielded_at: end,
    };
    assert_eq!(obs.latency(), Duration::from_millis(5));

    let rt = ResourceAccount::runtime(Resources {
        bytes: 16384,
        ..Resources::default()
    });
    let tok = PreemptionToken::new_observed(&rt).unwrap();
    tok.request();
    tok.request();
    let snap = tok.observation().unwrap();
    assert_eq!(snap.counters.requests, 2);
    assert_eq!(snap.counters.coalesced, 1);
    assert!(snap.pending_since.is_some());
    drop(tok);
    assert_eq!(rt.used().bytes, 0);

    // Profiler enable/disable toggle round-trips cleanly.
    let prev = profiler_enabled();
    set_profiler_enabled(true);
    assert!(profiler_enabled());
    set_profiler_enabled(false);
    assert!(!profiler_enabled());
    set_profiler_enabled(prev);
}
