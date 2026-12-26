use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

#[derive(Debug)]
pub(crate) struct ReplayRecord {
    pub(crate) input: PathBuf,
    pub(crate) case: String,
    pub(crate) seed: i64,
    pub(crate) mock_host: Option<String>,
    pub(crate) reject_host: Option<String>,
    pub(crate) frozen: bool,
    pub(crate) error: String,
    pub(crate) invariant: Option<String>,
    pub(crate) shrunk_events: Option<Value>,
    pub(crate) host_results: Option<Value>,
    pub(crate) trace: Value,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct FailureDetails {
    pub(crate) invariant: Option<String>,
    pub(crate) shrunk_events: Option<Value>,
    pub(crate) host_results: Option<Value>,
}

pub(crate) const REPLAY_PAYLOAD_MARKER: &str = "WINGS_REPLAY_JSON:";

pub(crate) fn extract_failure_details(error: &str) -> FailureDetails {
    let mut details = FailureDetails::default();
    if let Some((_, raw)) = error.split_once(REPLAY_PAYLOAD_MARKER)
        && let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(raw.trim())
    {
        details.invariant = obj
            .get("invariant")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        details.shrunk_events = obj.get("shrunk_events").cloned().filter(|v| !v.is_null());
        details.host_results = obj.get("host_results").cloned().filter(|v| !v.is_null());
        return details;
    }
    if let Some(pos) = error.find("invariant:") {
        let token: String = error[pos..]
            .chars()
            .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == ':' || *ch == '_' || *ch == '-')
            .collect();
        if !token.is_empty() {
            details.invariant = Some(token);
        }
    }
    details
}

pub(crate) fn verify_invariant_match(
    expected_invariant: Option<&str>,
    actual_error: &str,
) -> Result<(), String> {
    let Some(expected) = expected_invariant.filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    let actual = extract_failure_details(actual_error);
    match actual.invariant.as_deref() {
        Some(found) if found == expected => Ok(()),
        Some(found) => Err(format!(
            "failure diverged: expected invariant '{expected}', got '{found}'"
        )),
        None => Err(format!(
            "failure diverged: expected invariant '{expected}', got different error: {actual_error}"
        )),
    }
}

pub(crate) fn save_replay(record: &ReplayRecord) -> Result<PathBuf, String> {
    let dir = std::env::var_os("WINGS_REPLAY_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("target/wings-replay"));
    fs::create_dir_all(&dir)
        .map_err(|e| format!("create replay directory {}: {e}", dir.display()))?;
    let sanitized: String = record
        .case
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let file = dir.join(format!("{sanitized}-seed-{}.json", record.seed));
    let payload = json!({
        "version": 2,
        "input": record.input.display().to_string(),
        "case": record.case,
        "seed": record.seed,
        "mock_host": record.mock_host,
        "reject_host": record.reject_host,
        "frozen": record.frozen,
        "error": record.error,
        "invariant": record.invariant,
        "shrunk_events": record.shrunk_events,
        "host_results": record.host_results,
        "trace": record.trace,
    });
    let bytes =
        serde_json::to_vec_pretty(&payload).map_err(|e| format!("encode replay record: {e}"))?;
    fs::write(&file, bytes).map_err(|e| format!("write replay {}: {e}", file.display()))?;
    Ok(file)
}

pub(crate) fn load_replay(path: &Path) -> Result<ReplayRecord, String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("missing replay input {}: {e}", path.display()))?;
    let value: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("invalid replay JSON {}: {e}", path.display()))?;
    let obj = value
        .as_object()
        .ok_or_else(|| format!("invalid replay {}: expected JSON object", path.display()))?;
    let input = obj
        .get("input")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| format!("replay {} missing required field 'input'", path.display()))?;
    let case = obj
        .get("case")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| format!("replay {} missing required field 'case'", path.display()))?;
    let seed = obj
        .get("seed")
        .and_then(Value::as_i64)
        .ok_or_else(|| format!("replay {} missing required field 'seed'", path.display()))?;
    let error = obj
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let trace = obj
        .get("trace")
        .cloned()
        .ok_or_else(|| format!("replay {} missing required field 'trace'", path.display()))?;
    if !trace.is_object() || trace.get("events").and_then(Value::as_array).is_none() {
        return Err(format!(
            "replay {} has malformed 'trace' (missing events array)",
            path.display()
        ));
    }
    let mock_host = obj
        .get("mock_host")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let reject_host = obj
        .get("reject_host")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let frozen = obj.get("frozen").and_then(Value::as_bool).unwrap_or(false);
    let invariant = obj
        .get("invariant")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let shrunk_events = obj.get("shrunk_events").cloned().filter(|v| !v.is_null());
    let host_results = obj.get("host_results").cloned().filter(|v| !v.is_null());
    Ok(ReplayRecord {
        input,
        case,
        seed,
        mock_host,
        reject_host,
        frozen,
        error,
        invariant,
        shrunk_events,
        host_results,
        trace,
    })
}

pub(crate) fn check_trace_complete(side: &str, trace: &Value) -> Result<(), String> {
    let truncated = trace
        .get("truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if truncated {
        let recorded = trace
            .get("events")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        let capacity = trace.get("capacity").and_then(Value::as_u64).unwrap_or(0);
        return Err(format!(
            "{side} trace is incomplete (truncated at {recorded}/{capacity} events)"
        ));
    }
    Ok(())
}

pub(crate) fn verify_trace_replay(expected: &Value, actual: &Value) -> Result<(), String> {
    check_trace_complete("expected", expected)?;
    check_trace_complete("replay", actual)?;
    let exp_events = expected
        .get("events")
        .and_then(Value::as_array)
        .ok_or("expected trace missing events array")?;
    let act_events = actual
        .get("events")
        .and_then(Value::as_array)
        .ok_or("replay trace missing events array")?;
    for (index, (exp, got)) in exp_events.iter().zip(act_events.iter()).enumerate() {
        if exp != got {
            return Err(format!(
                "trace diverged at event {index}: expected {exp}, got {got}"
            ));
        }
    }
    if exp_events.len() != act_events.len() {
        return Err(format!(
            "trace length mismatch: expected {} events, got {}",
            exp_events.len(),
            act_events.len()
        ));
    }
    Ok(())
}

pub(crate) fn read_trace_file(path: &Path) -> Result<Value, String> {
    let raw =
        fs::read_to_string(path).map_err(|e| format!("read trace {}: {e}", path.display()))?;
    serde_json::from_str(&raw).map_err(|e| format!("parse trace {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verify_trace_replay_detects_truncation_divergence_and_length_mismatch() {
        let ok = json!({
            "events": [{"TimeAdvanced": {"to_ms": 10}}],
            "capacity": 16,
            "truncated": false
        });
        assert!(verify_trace_replay(&ok, &ok).is_ok());

        let truncated = json!({
            "events": [{"TimeAdvanced": {"to_ms": 10}}],
            "capacity": 1,
            "truncated": true
        });
        let err = verify_trace_replay(&truncated, &ok).unwrap_err();
        assert!(err.contains("expected trace is incomplete"), "{err}");
        let err = verify_trace_replay(&ok, &truncated).unwrap_err();
        assert!(err.contains("replay trace is incomplete"), "{err}");

        let diverged = json!({
            "events": [{"TimeAdvanced": {"to_ms": 20}}],
            "capacity": 16,
            "truncated": false
        });
        let err = verify_trace_replay(&ok, &diverged).unwrap_err();
        assert!(err.contains("trace diverged at event 0"), "{err}");

        let shorter = json!({
            "events": [],
            "capacity": 16,
            "truncated": false
        });
        let err = verify_trace_replay(&ok, &shorter).unwrap_err();
        assert!(err.contains("trace length mismatch"), "{err}");
    }

    #[test]
    fn load_replay_rejects_missing_file_and_missing_fields() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("does-not-exist.json");
        assert!(
            load_replay(&missing)
                .unwrap_err()
                .contains("missing replay input")
        );

        let bad = temp.path().join("bad.json");
        fs::write(&bad, r#"{"case":"foo"}"#).unwrap();
        assert!(
            load_replay(&bad)
                .unwrap_err()
                .contains("missing required field 'input'")
        );
    }
}
