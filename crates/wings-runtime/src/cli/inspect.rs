use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use wings_runtime::{HistogramSnapshot, RejectionMetrics, RuntimeInfoSnapshot};

const INSPECT_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_INSPECT_RESPONSE_BYTES: usize = 4 << 20;

pub fn run(addr: SocketAddr, token: Option<&str>, json_output: bool) -> Result<(), String> {
    let body = fetch_admin_info(addr, token)?;
    let info = parse_runtime_info(&body)?;
    if json_output {
        let mut stdout = std::io::stdout().lock();
        stdout
            .write_all(body.as_bytes())
            .map_err(|e| format!("write inspect output: {e}"))?;
        if !body.ends_with('\n') {
            stdout
                .write_all(b"\n")
                .map_err(|e| format!("write inspect output: {e}"))?;
        }
        return stdout
            .flush()
            .map_err(|e| format!("flush inspect output: {e}"));
    }
    let summary = format_summary(addr, &info);
    let mut stdout = std::io::stdout().lock();
    stdout
        .write_all(summary.as_bytes())
        .and_then(|_| stdout.flush())
        .map_err(|e| format!("write inspect output: {e}"))
}

pub(crate) fn parse_runtime_info(body: &str) -> Result<RuntimeInfoSnapshot, String> {
    let info: RuntimeInfoSnapshot =
        serde_json::from_str(body).map_err(|e| format!("invalid admin /info snapshot: {e}"))?;
    info.validate()?;
    Ok(info)
}

pub(crate) fn fetch_admin_info(addr: SocketAddr, token: Option<&str>) -> Result<String, String> {
    let mut stream = TcpStream::connect_timeout(&addr, INSPECT_TIMEOUT)
        .map_err(|e| format!("failed to connect to admin endpoint {addr}: {e}"))?;
    stream
        .set_read_timeout(Some(INSPECT_TIMEOUT))
        .map_err(|e| format!("configure read timeout: {e}"))?;
    stream
        .set_write_timeout(Some(INSPECT_TIMEOUT))
        .map_err(|e| format!("configure write timeout: {e}"))?;

    let mut request = format!("GET /info HTTP/1.1\r\nHost: {addr}\r\n");
    if let Some(tok) = token {
        request.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    request.push_str("Connection: close\r\n\r\n");

    stream
        .write_all(request.as_bytes())
        .map_err(|e| format!("send admin request: {e}"))?;

    let mut response = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    loop {
        let n = stream
            .read(&mut chunk)
            .map_err(|e| format!("read admin response: {e}"))?;
        if n == 0 {
            break;
        }
        if response.len() + n > MAX_INSPECT_RESPONSE_BYTES {
            return Err("admin /info response exceeded 4 MiB limit".into());
        }
        response.extend_from_slice(&chunk[..n]);
    }
    let text = String::from_utf8(response)
        .map_err(|_| "admin /info response is not valid UTF-8".to_owned())?;
    let Some((head, body)) = text.split_once("\r\n\r\n") else {
        return Err("malformed HTTP response from admin endpoint".into());
    };
    let status_line = head.lines().next().unwrap_or_default();
    let code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| format!("malformed HTTP status line: {status_line}"))?;
    match code {
        200 => Ok(body.to_owned()),
        401 => Err(
            "admin endpoint returned 401 Unauthorized; pass --token or set WINGS_ADMIN_TOKEN"
                .into(),
        ),
        404 => Err(
            "admin endpoint returned 404 Not Found; ensure the target is an --admin-http listener"
                .into(),
        ),
        other => Err(format!(
            "admin endpoint returned HTTP {other}: {}",
            body.trim()
        )),
    }
}

fn estimate_p99_ns(hist: &HistogramSnapshot) -> Option<u64> {
    if hist.count == 0 {
        return None;
    }
    hist.quantile_upper_ns(0.99).or(Some(hist.max_ns))
}

fn format_ns(ns: u64) -> String {
    if ns >= 1_000_000 {
        format!("{:.2} ms", ns as f64 / 1_000_000.0)
    } else if ns >= 1_000 {
        format!("{:.2} us", ns as f64 / 1_000.0)
    } else {
        format!("{ns} ns")
    }
}

fn format_bytes(bytes: u64) -> String {
    const MIB: f64 = (1 << 20) as f64;
    const KIB: f64 = (1 << 10) as f64;
    if bytes >= (1 << 20) {
        format!("{:.2} MiB ({bytes} B)", bytes as f64 / MIB)
    } else if bytes >= (1 << 10) {
        format!("{:.2} KiB ({bytes} B)", bytes as f64 / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn nonzero_rejections(r: RejectionMetrics) -> Vec<String> {
    let entries = [
        ("draining", r.draining),
        ("request_table_full", r.request_table_full),
        ("runtime_quota", r.runtime_quota),
        ("tenant_quota", r.tenant_quota),
        ("process_quota", r.process_quota),
        ("quota_bytes", r.quota_bytes),
        ("quota_processes", r.quota_processes),
        ("quota_messages", r.quota_messages),
        ("quota_requests", r.quota_requests),
    ];
    entries
        .into_iter()
        .filter(|&(_, v)| v > 0)
        .map(|(k, v)| format!("{k}={v}"))
        .collect()
}

pub(crate) fn format_summary(addr: SocketAddr, info: &RuntimeInfoSnapshot) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let m = &info.metrics;

    let _ = writeln!(out, "Wings Runtime Inspect ({addr})");
    let _ = writeln!(
        out,
        "  version:  {} (schema v{})  workers: {}  draining: {}  closed: {}",
        info.version, info.schema_version, m.workers, m.draining, m.closed
    );
    let _ = writeln!(
        out,
        "  actors:   live={} active={} queued_messages={} timers_pending={} host_io_inflight={}",
        m.live_actors, m.active_actors, m.queued_messages, m.timers_pending, m.host_io_inflight,
    );
    let _ = writeln!(
        out,
        "  ingress:  reply_slots_active={} reactor_wake_writes={}",
        m.ingress_replies_active, m.reactor_wake_writes,
    );
    let _ = writeln!(
        out,
        "  ask:      active={} ready={} replied={} timed_out={} cancelled={} failed={}",
        m.requests_active,
        m.requests_ready,
        m.requests_replied,
        m.requests_timed_out,
        m.requests_cancelled,
        m.requests_failed,
    );
    let _ = writeln!(
        out,
        "  messages: completed={} failed={} rejected={} outbound_tcp_denied={}",
        m.completed_messages, m.failed_messages, m.rejected_messages, m.outbound_tcp_denied,
    );

    let nonzero = nonzero_rejections(m.rejections);
    if !nonzero.is_empty() {
        let _ = writeln!(out, "  rejections: {}", nonzero.join(" "));
    }

    let rss = m
        .process_rss_bytes
        .map(format_bytes)
        .unwrap_or_else(|| "n/a".into());
    let _ = writeln!(
        out,
        "  memory:   requested={} usable={} slack={} rss={rss}",
        format_bytes(m.allocator_requested_bytes),
        format_bytes(m.allocator_usable_bytes),
        format_bytes(m.allocator_slack_bytes),
    );

    let _ = writeln!(out, "  latencies:");
    for (key, hist) in [
        ("ask_lifecycle", &m.latencies.ask_lifecycle),
        ("ask_timeout_lag", &m.latencies.ask_timeout_lag),
        ("execution_slice", &m.latencies.execution_slice),
        ("schedule_delay", &m.latencies.schedule_delay),
        ("gc_pause", &m.latencies.gc_pause),
    ] {
        let p99 = estimate_p99_ns(hist)
            .map(format_ns)
            .unwrap_or_else(|| "n/a".into());
        let max_display = if hist.count == 0 {
            "n/a".to_owned()
        } else {
            format_ns(hist.max_ns)
        };
        let _ = writeln!(
            out,
            "    {key:<16} count={:<8} p99~={p99:<12} max={max_display}",
            hist.count,
        );
    }

    let mut rows: Vec<_> = m.handlers.iter().filter(|row| row.samples > 0).collect();
    rows.sort_by_key(|row| std::cmp::Reverse(row.sum_ns));
    if !rows.is_empty() {
        let _ = writeln!(out, "  top handlers (by sampled total time):");
        for row in rows.into_iter().take(5) {
            let mean_ns = row.sum_ns / row.samples;
            let _ = writeln!(
                out,
                "    {}.{:<16} samples={:<6} mean={} max={}",
                row.actor,
                row.handler,
                row.samples,
                format_ns(mean_ns),
                format_ns(row.max_ns),
            );
        }
    }

    let _ = writeln!(
        out,
        "  faults:   total={} recent_buffered={}",
        m.fault_reports_recorded,
        info.recent_faults.len(),
    );
    for fault in info.recent_faults.iter().rev().take(5) {
        let handler = fault.handler.as_deref().unwrap_or("-");
        let line = fault
            .source_line
            .map(|n| format!(":L{n}"))
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "    - {}.{handler}{line}: {}",
            fault.actor, fault.reason
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::args::AdminConfig;
    use crate::cli::serve::AdminServer;
    use wings_runtime::{
        RUNTIME_INFO_SCHEMA_VERSION, ResourceAccount, Resources, Scheduler, SchedulerConfig,
        SchedulerLatencies, SchedulerMetrics,
    };

    fn zero_metrics(rss: Option<u64>) -> SchedulerMetrics {
        let empty_hist = || HistogramSnapshot {
            buckets: vec![0; 28],
            count: 0,
            sum_ns: 0,
            max_ns: 0,
        };
        SchedulerMetrics {
            reactor_wake_writes: 0,
            workers: 2,
            draining: false,
            closed: false,
            live_actors: 0,
            active_actors: 0,
            queued_messages: 0,
            host_io_inflight: 0,
            outbound_tcp_denied: 0,
            completed_messages: 0,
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
                ask_lifecycle: empty_hist(),
                ask_timeout_lag: empty_hist(),
                execution_slice: empty_hist(),
                schedule_delay: empty_hist(),
                gc_pause: empty_hist(),
            },
            handlers: Vec::new(),
            fault_reports_recorded: 0,
            allocator_requested_bytes: 0,
            allocator_usable_bytes: 0,
            allocator_slack_bytes: 0,
            process_rss_bytes: rss,
        }
    }

    fn zero_info(rss: Option<u64>) -> RuntimeInfoSnapshot {
        RuntimeInfoSnapshot {
            schema_version: RUNTIME_INFO_SCHEMA_VERSION,
            version: "0.0.10".into(),
            draining: false,
            metrics: zero_metrics(rss),
            fault_count: 0,
            recent_faults: Vec::new(),
        }
    }

    #[test]
    fn inspect_fetches_authenticated_admin_info_and_renders_summary() {
        let limits = Resources {
            bytes: 32 << 20,
            processes: 8,
            messages: 32,
            requests: 32,
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant_accounted(limits).unwrap();
        let scheduler = Scheduler::new(
            &tenant,
            SchedulerConfig {
                workers: 1,
                capacity: 4,
                requests: 8,
                ..SchedulerConfig::default()
            },
        )
        .unwrap();
        let handle = scheduler.handle();
        let admin = AdminServer::start(
            &AdminConfig {
                addr: "127.0.0.1:0".parse().unwrap(),
                token: Some("inspect-secret".into()),
            },
            handle.clone(),
            None,
        )
        .unwrap();

        let denied = fetch_admin_info(admin.addr(), None).unwrap_err();
        assert!(denied.contains("401 Unauthorized"), "{denied}");

        let body = fetch_admin_info(admin.addr(), Some("inspect-secret")).unwrap();
        let info = parse_runtime_info(&body).unwrap();
        let summary = format_summary(admin.addr(), &info);
        assert!(summary.contains("Wings Runtime Inspect"), "{summary}");
        assert!(summary.contains("schema v1"), "{summary}");
        assert!(summary.contains("workers: 1"), "{summary}");
        assert!(
            summary.contains("ingress:  reply_slots_active=0"),
            "{summary}"
        );
        assert!(summary.contains("ask:      active=0"), "{summary}");
        assert!(summary.contains("latencies:"), "{summary}");
        assert!(summary.contains("faults:"), "{summary}");

        drop(admin);
        drop((handle, scheduler, tenant));
        assert_eq!(runtime.used(), Resources::default());
    }

    #[test]
    fn inspect_distinguishes_real_zero_optional_rss_and_unsampled_latencies() {
        let addr: SocketAddr = "127.0.0.1:9090".parse().unwrap();

        let with_zero_rss = zero_info(Some(0));
        let summary_zero = format_summary(addr, &with_zero_rss);
        assert!(summary_zero.contains("rss=0 B"), "{summary_zero}");
        assert!(
            summary_zero.contains("ask_lifecycle    count=0        p99~=n/a          max=n/a"),
            "{summary_zero}"
        );

        let without_rss = zero_info(None);
        let summary_na = format_summary(addr, &without_rss);
        assert!(summary_na.contains("rss=n/a"), "{summary_na}");

        let mut sampled = zero_info(Some(4096));
        sampled.metrics.ingress_replies_active = 4;
        sampled.metrics.requests_active = 2;
        sampled.metrics.latencies.ask_lifecycle.buckets[2] = 10;
        sampled.metrics.latencies.ask_lifecycle.count = 10;
        sampled.metrics.latencies.ask_lifecycle.sum_ns = 8_000;
        sampled.metrics.latencies.ask_lifecycle.max_ns = 900;
        sampled.validate().unwrap();
        let summary_sampled = format_summary(addr, &sampled);
        assert!(
            summary_sampled.contains("ingress:  reply_slots_active=4"),
            "{summary_sampled}"
        );
        assert!(
            summary_sampled.contains("ask:      active=2"),
            "{summary_sampled}"
        );
        assert!(
            summary_sampled
                .contains("ask_lifecycle    count=10       p99~=1.02 us      max=900 ns"),
            "{summary_sampled}"
        );
    }

    #[test]
    fn inspect_rejects_missing_mistyped_or_inconsistent_snapshots() {
        let valid_json = serde_json::to_string(&zero_info(None)).unwrap();
        assert!(parse_runtime_info(&valid_json).is_ok());

        // Missing required field must fail rather than defaulting to 0.
        let mut missing: serde_json::Value = serde_json::from_str(&valid_json).unwrap();
        missing["metrics"]
            .as_object_mut()
            .unwrap()
            .remove("live_actors");
        let err = parse_runtime_info(&missing.to_string()).unwrap_err();
        assert!(err.contains("live_actors"), "{err}");

        // Wrong type for required field must fail.
        let mut mistyped: serde_json::Value = serde_json::from_str(&valid_json).unwrap();
        mistyped["metrics"]["workers"] = serde_json::json!("two");
        let err = parse_runtime_info(&mistyped.to_string()).unwrap_err();
        assert!(err.contains("invalid type"), "{err}");

        // Unsupported schema_version must fail.
        let mut bad_schema: serde_json::Value = serde_json::from_str(&valid_json).unwrap();
        bad_schema["schema_version"] = serde_json::json!(999);
        let err = parse_runtime_info(&bad_schema.to_string()).unwrap_err();
        assert!(err.contains("schema_version"), "{err}");

        // Histogram bucket sum mismatch must fail.
        let mut bad_hist: serde_json::Value = serde_json::from_str(&valid_json).unwrap();
        bad_hist["metrics"]["latencies"]["gc_pause"]["count"] = serde_json::json!(5);
        let err = parse_runtime_info(&bad_hist.to_string()).unwrap_err();
        assert!(err.contains("bucket sum"), "{err}");

        // Inconsistent draining flag must fail.
        let mut bad_drain: serde_json::Value = serde_json::from_str(&valid_json).unwrap();
        bad_drain["draining"] = serde_json::json!(true);
        let err = parse_runtime_info(&bad_drain.to_string()).unwrap_err();
        assert!(err.contains("draining"), "{err}");

        // Truncated / empty object must never render as healthy.
        assert!(parse_runtime_info("{}").is_err());
    }
}
