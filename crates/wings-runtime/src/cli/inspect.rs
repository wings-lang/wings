use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use serde_json::Value;

const INSPECT_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_INSPECT_RESPONSE_BYTES: usize = 4 << 20;

pub fn run(addr: SocketAddr, token: Option<&str>, json_output: bool) -> Result<(), String> {
    let body = fetch_admin_info(addr, token)?;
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
    let value: Value =
        serde_json::from_str(&body).map_err(|e| format!("invalid JSON from admin /info: {e}"))?;
    let summary = format_summary(addr, &value);
    let mut stdout = std::io::stdout().lock();
    stdout
        .write_all(summary.as_bytes())
        .and_then(|_| stdout.flush())
        .map_err(|e| format!("write inspect output: {e}"))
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

fn estimate_p99_ns(hist: &Value) -> Option<u64> {
    let count = hist.get("count")?.as_u64()?;
    if count == 0 {
        return None;
    }
    let buckets = hist.get("buckets")?.as_array()?;
    let target = (count.saturating_mul(99)).div_ceil(100);
    let mut cumulative = 0u64;
    for (idx, bucket) in buckets.iter().enumerate() {
        cumulative = cumulative.saturating_add(bucket.as_u64().unwrap_or(0));
        if cumulative >= target {
            return if idx + 1 == buckets.len() {
                hist.get("max_ns").and_then(Value::as_u64)
            } else {
                Some(256u64.checked_shl(idx as u32).unwrap_or(u64::MAX))
            };
        }
    }
    hist.get("max_ns").and_then(Value::as_u64)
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

pub(crate) fn format_summary(addr: SocketAddr, info: &Value) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let version = info
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let m = info.get("metrics").unwrap_or(&Value::Null);
    let draining = m.get("draining").and_then(Value::as_bool).unwrap_or(false);
    let closed = m.get("closed").and_then(Value::as_bool).unwrap_or(false);
    let workers = m.get("workers").and_then(Value::as_u64).unwrap_or(0);

    let _ = writeln!(out, "Wings Runtime Inspect ({addr})");
    let _ = writeln!(
        out,
        "  version:  {version}  workers: {workers}  draining: {draining}  closed: {closed}"
    );
    let _ = writeln!(
        out,
        "  actors:   live={} active={} queued_messages={} timers_pending={} host_io_inflight={}",
        m.get("live_actors").and_then(Value::as_u64).unwrap_or(0),
        m.get("active_actors").and_then(Value::as_u64).unwrap_or(0),
        m.get("queued_messages")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        m.get("timers_pending").and_then(Value::as_u64).unwrap_or(0),
        m.get("host_io_inflight")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    );
    let _ = writeln!(
        out,
        "  requests: active={} ready={} replied={} timed_out={} cancelled={} failed={}",
        m.get("requests_active")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        m.get("requests_ready").and_then(Value::as_u64).unwrap_or(0),
        m.get("requests_replied")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        m.get("requests_timed_out")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        m.get("requests_cancelled")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        m.get("requests_failed")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    );
    let _ = writeln!(
        out,
        "  messages: completed={} failed={} rejected={} outbound_tcp_denied={}",
        m.get("completed_messages")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        m.get("failed_messages")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        m.get("rejected_messages")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        m.get("outbound_tcp_denied")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    );

    if let Some(rej) = m.get("rejections").and_then(Value::as_object) {
        let nonzero: Vec<String> = rej
            .iter()
            .filter_map(|(k, v)| v.as_u64().filter(|&n| n > 0).map(|n| format!("{k}={n}")))
            .collect();
        if !nonzero.is_empty() {
            let _ = writeln!(out, "  rejections: {}", nonzero.join(" "));
        }
    }

    let req_bytes = m
        .get("allocator_requested_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let usable_bytes = m
        .get("allocator_usable_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let slack_bytes = m
        .get("allocator_slack_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let rss = m
        .get("process_rss_bytes")
        .and_then(Value::as_u64)
        .map(format_bytes)
        .unwrap_or_else(|| "n/a".into());
    let _ = writeln!(
        out,
        "  memory:   requested={} usable={} slack={} rss={rss}",
        format_bytes(req_bytes),
        format_bytes(usable_bytes),
        format_bytes(slack_bytes),
    );

    if let Some(lat) = m.get("latencies").and_then(Value::as_object) {
        let _ = writeln!(out, "  latencies:");
        for key in [
            "ask_lifecycle",
            "ask_timeout_lag",
            "execution_slice",
            "schedule_delay",
            "gc_pause",
        ] {
            if let Some(hist) = lat.get(key) {
                let count = hist.get("count").and_then(Value::as_u64).unwrap_or(0);
                let max_ns = hist.get("max_ns").and_then(Value::as_u64).unwrap_or(0);
                let p99 = estimate_p99_ns(hist)
                    .map(format_ns)
                    .unwrap_or_else(|| "n/a".into());
                let _ = writeln!(
                    out,
                    "    {key:<16} count={count:<8} p99~={p99:<12} max={}",
                    format_ns(max_ns)
                );
            }
        }
    }

    if let Some(handlers) = m.get("handlers").and_then(Value::as_array) {
        let mut rows: Vec<(&str, &str, u64, u64, u64)> = handlers
            .iter()
            .filter_map(|row| {
                let samples = row.get("samples")?.as_u64()?;
                if samples == 0 {
                    return None;
                }
                Some((
                    row.get("actor")?.as_str()?,
                    row.get("handler")?.as_str()?,
                    samples,
                    row.get("sum_ns")?.as_u64()?,
                    row.get("max_ns")?.as_u64()?,
                ))
            })
            .collect();
        rows.sort_by_key(|a| std::cmp::Reverse(a.3));
        if !rows.is_empty() {
            let _ = writeln!(out, "  top handlers (by sampled total time):");
            for (actor, handler, samples, sum_ns, max_ns) in rows.into_iter().take(5) {
                let mean_ns = sum_ns / samples;
                let _ = writeln!(
                    out,
                    "    {actor}.{handler:<16} samples={samples:<6} mean={} max={}",
                    format_ns(mean_ns),
                    format_ns(max_ns)
                );
            }
        }
    }

    let fault_total = m
        .get("fault_reports_recorded")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let recent = info
        .get("recent_faults")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let _ = writeln!(
        out,
        "  faults:   total={fault_total} recent_buffered={}",
        recent.len()
    );
    for fault in recent.iter().rev().take(5) {
        let actor = fault.get("actor").and_then(Value::as_str).unwrap_or("?");
        let handler = fault.get("handler").and_then(Value::as_str).unwrap_or("-");
        let reason = fault.get("reason").and_then(Value::as_str).unwrap_or("?");
        let line = fault
            .get("source_line")
            .and_then(Value::as_u64)
            .map(|n| format!(":L{n}"))
            .unwrap_or_default();
        let _ = writeln!(out, "    - {actor}.{handler}{line}: {reason}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::args::AdminConfig;
    use crate::cli::serve::AdminServer;
    use wings_runtime::{ResourceAccount, Resources, Scheduler, SchedulerConfig};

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
        let value: Value = serde_json::from_str(&body).unwrap();
        let summary = format_summary(admin.addr(), &value);
        assert!(summary.contains("Wings Runtime Inspect"), "{summary}");
        assert!(summary.contains("workers: 1"), "{summary}");
        assert!(summary.contains("latencies:"), "{summary}");
        assert!(summary.contains("faults:"), "{summary}");

        drop(admin);
        drop((handle, scheduler, tenant));
        assert_eq!(runtime.used(), Resources::default());
    }
}
