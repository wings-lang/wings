//! P2 profiler for `io.store`: measures lock wait vs persist latency across
//! sequential writes, same-key concurrent contention, and distinct-key concurrent writes.

use std::fs;
use std::path::PathBuf;
use std::sync::Barrier;
use std::time::{Duration, Instant};

use serde_json::json;
use wings_runtime::{
    AsyncHostCapability, CancellationToken, HostcallContext, ResourceAccount, Resources,
    StoreCapability,
};

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn percentile(values: &mut [u64], pct: f64) -> u64 {
    if values.is_empty() {
        return 0;
    }
    values.sort_unstable();
    let idx = (((values.len() - 1) as f64) * pct).round() as usize;
    values[idx.min(values.len() - 1)]
}

fn make_store(tag: &str) -> Result<(TempDir, StoreCapability, ResourceAccount), String> {
    let root = std::env::temp_dir().join(format!("wings-p2-store-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    let limits = Resources {
        bytes: 64 << 20,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let account = runtime
        .tenant(limits)
        .map_err(|e| e.to_string())?
        .process(limits)
        .map_err(|e| e.to_string())?;
    let store = StoreCapability::open(&root).map_err(|e| e.to_string())?;
    Ok((TempDir(root), store, account))
}

fn write_key(
    store: &StoreCapability,
    account: &ResourceAccount,
    key: u16,
    expected: u64,
    val: u64,
) -> Result<u64, String> {
    let payload = format!(r#"{{"key":{key},"expected":{expected},"value":{{"v":{val}}}}}"#);
    let token = CancellationToken::default();
    let ctx = HostcallContext {
        account,
        cancellation: &token,
        max_response_bytes: 64 << 10,
        deadline: Instant::now() + Duration::from_secs(10),
    };
    let t0 = Instant::now();
    store
        .execute(&ctx, payload.as_bytes())
        .map_err(|e| format!("{e:?}"))?;
    Ok(t0.elapsed().as_nanos() as u64)
}

fn run_sequential(writes: usize) -> Result<serde_json::Value, String> {
    let (_dir, store, account) = make_store("seq")?;
    let mut lats = Vec::with_capacity(writes);
    let t0 = Instant::now();
    for rev in 0..writes as u64 {
        lats.push(write_key(&store, &account, 1, rev, rev)?);
    }
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let stats = store.stats();
    Ok(json!({
        "writes": writes,
        "elapsed_ms": (elapsed_ms * 100.0).round() / 100.0,
        "p50_us": percentile(&mut lats, 0.50) / 1000,
        "p99_us": percentile(&mut lats, 0.99) / 1000,
        "stats": stats,
        "avg_lock_wait_us": stats.lock_wait_ns / (writes.max(1) as u64 * 1000),
        "avg_persist_us": stats.persist_ns / (writes.max(1) as u64 * 1000),
    }))
}

fn run_distinct_keys(threads: usize, writes_per_key: usize) -> Result<serde_json::Value, String> {
    let (_dir, store, account) = make_store("distinct")?;
    let barrier = Barrier::new(threads);
    let t0 = Instant::now();
    let mut all_lats = std::thread::scope(|scope| -> Result<Vec<u64>, String> {
        let mut handles = Vec::with_capacity(threads);
        for tid in 0..threads {
            let store = &store;
            let account = &account;
            let barrier = &barrier;
            handles.push(scope.spawn(move || -> Result<Vec<u64>, String> {
                let key = (tid + 1) as u16;
                let mut lats = Vec::with_capacity(writes_per_key);
                barrier.wait();
                for rev in 0..writes_per_key as u64 {
                    lats.push(write_key(store, account, key, rev, rev)?);
                }
                Ok(lats)
            }));
        }
        let mut out = Vec::with_capacity(threads * writes_per_key);
        for h in handles {
            out.extend(h.join().map_err(|_| "thread panicked".to_owned())??);
        }
        Ok(out)
    })?;
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let stats = store.stats();
    let total = (threads * writes_per_key).max(1) as u64;
    Ok(json!({
        "threads": threads,
        "writes_per_key": writes_per_key,
        "total_writes": total,
        "elapsed_ms": (elapsed_ms * 100.0).round() / 100.0,
        "p50_us": percentile(&mut all_lats, 0.50) / 1000,
        "p99_us": percentile(&mut all_lats, 0.99) / 1000,
        "stats": stats,
        "avg_lock_wait_us": stats.lock_wait_ns / (total * 1000),
        "avg_persist_us": stats.persist_ns / (total * 1000),
        "lock_wait_to_persist_ratio": if stats.persist_ns > 0 {
            ((stats.lock_wait_ns as f64 / stats.persist_ns as f64) * 100.0).round() / 100.0
        } else {
            0.0
        },
    }))
}

fn run_same_key_contention(threads: usize, rounds: usize) -> Result<serde_json::Value, String> {
    let (_dir, store, account) = make_store("samekey")?;
    let barrier = Barrier::new(threads);
    let mut ok_lats = Vec::new();
    let mut conflicts = 0u64;
    let t0 = Instant::now();
    for rev in 0..rounds as u64 {
        let results = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(threads);
            for tid in 0..threads {
                let store = &store;
                let account = &account;
                let barrier = &barrier;
                handles.push(scope.spawn(move || {
                    barrier.wait();
                    write_key(store, account, 1, rev, tid as u64)
                }));
            }
            handles
                .into_iter()
                .map(|h| h.join().unwrap())
                .collect::<Vec<_>>()
        });
        for r in results {
            match r {
                Ok(ns) => ok_lats.push(ns),
                Err(msg) if msg.contains("revision conflict") => conflicts += 1,
                Err(other) => return Err(other),
            }
        }
    }
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let stats = store.stats();
    let total_ops = (threads * rounds).max(1) as u64;
    Ok(json!({
        "threads": threads,
        "rounds": rounds,
        "committed_writes": ok_lats.len(),
        "conflicts": conflicts,
        "elapsed_ms": (elapsed_ms * 100.0).round() / 100.0,
        "committed_p50_us": percentile(&mut ok_lats, 0.50) / 1000,
        "committed_p99_us": percentile(&mut ok_lats, 0.99) / 1000,
        "stats": stats,
        "avg_lock_wait_us": stats.lock_wait_ns / (total_ops * 1000),
        "avg_persist_us": stats.persist_ns / (ok_lats.len().max(1) as u64 * 1000),
    }))
}

fn read_key(store: &StoreCapability, account: &ResourceAccount, key: u16) -> Result<u64, String> {
    let payload = format!(r#"{{"key":{key}}}"#);
    let token = CancellationToken::default();
    let ctx = HostcallContext {
        account,
        cancellation: &token,
        max_response_bytes: 64 << 10,
        deadline: Instant::now() + Duration::from_secs(10),
    };
    let t0 = Instant::now();
    store
        .execute(&ctx, payload.as_bytes())
        .map_err(|e| format!("{e:?}"))?;
    Ok(t0.elapsed().as_nanos() as u64)
}

fn run_reads(reads: usize) -> Result<serde_json::Value, String> {
    let (_dir, store, account) = make_store("reads")?;
    write_key(&store, &account, 1, 0, 42)?;
    let mut lats = Vec::with_capacity(reads);
    let t0 = Instant::now();
    for _ in 0..reads {
        lats.push(read_key(&store, &account, 1)?);
    }
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let stats = store.stats();
    Ok(json!({
        "reads": reads,
        "elapsed_ms": (elapsed_ms * 100.0).round() / 100.0,
        "ops_per_sec": ((reads as f64) / t0.elapsed().as_secs_f64().max(1e-9)).round(),
        "p50_us": percentile(&mut lats, 0.50) / 1000,
        "p99_us": percentile(&mut lats, 0.99) / 1000,
        "stats": stats,
    }))
}

fn main() -> Result<(), String> {
    let reads = run_reads(2000)?;
    let seq = run_sequential(32)?;
    let distinct = run_distinct_keys(8, 12)?;
    let same_key = run_same_key_contention(8, 16)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "sequential_reads": reads,
            "sequential_single_key": seq,
            "concurrent_8_distinct_keys": distinct,
            "concurrent_8_same_key": same_key,
        }))
        .map_err(|e| e.to_string())?
    );
    Ok(())
}
