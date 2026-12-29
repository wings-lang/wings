use super::*;

/// Independent on-demand worker lane so slow external subprocess ports cannot
/// starve fast local host capabilities (`io.store`, `log.json`).
pub(super) struct WorkerLane {
    pub(super) name_prefix: &'static str,
    pub(super) queue: Mutex<QueueState>,
    pub(super) wake: Condvar,
    pub(super) threads: Mutex<Vec<JoinHandle<()>>>,
}

impl WorkerLane {
    pub(super) fn new(name_prefix: &'static str) -> Self {
        Self {
            name_prefix,
            queue: crate::native::sync::mutex(QueueState {
                jobs: VecDeque::new(),
                closed: false,
            }),
            wake: Condvar::new(),
            threads: crate::native::sync::mutex(Vec::new()),
        }
    }

    pub(super) fn drain_on_close(&self, inflight: &AtomicUsize) -> Vec<PendingJob> {
        let mut state = self
            .queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.closed = true;
        let jobs: Vec<_> = state.jobs.drain(..).collect();
        inflight.fetch_sub(jobs.len(), Ordering::AcqRel);
        self.wake.notify_all();
        jobs
    }

    pub(super) fn join_all(&self) {
        let handles: Vec<_> = {
            let mut threads = self
                .threads
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            threads.drain(..).collect()
        };
        for handle in handles {
            let _ = handle.join();
        }
    }
}

pub(super) fn complete_without_running(jobs: Vec<PendingJob>, status: u32) {
    for job in jobs {
        let PendingJob {
            request_id,
            payload,
            _payload_charge,
            on_complete,
            ..
        } = job;
        drop(_payload_charge);
        drop(payload);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            on_complete(request_id, status, None);
        }));
    }
}

pub(super) fn driver_worker_loop(inner: Arc<DriverInner>, is_port: bool) {
    let lane = inner.lane(is_port);
    loop {
        let job = {
            let mut state = lane
                .queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            loop {
                if let Some(job) = state.jobs.pop_front() {
                    break Some(job);
                }
                if state.closed {
                    break None;
                }
                state = lane
                    .wake
                    .wait(state)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        };
        let Some(job) = job else {
            return;
        };
        let inflight = JobInflightGuard(Arc::clone(&inner));
        let PendingJob {
            request_id,
            handler,
            account,
            cancellation,
            deadline,
            max_response_bytes,
            payload,
            _payload_charge,
            on_complete,
        } = job;

        let ctx = HostcallContext {
            account: &account,
            cancellation: &cancellation,
            deadline,
            max_response_bytes,
        };
        let outcome =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match ctx.check_control() {
                Ok(()) => handler.execute(&ctx, &payload),
                Err(err) => Err(err),
            }))
            .unwrap_or_else(|_| {
                Err(HostcallError::ExecutionFailed(
                    "async host capability panicked".into(),
                ))
            });
        drop(_payload_charge);
        drop(payload);

        let outcome = outcome.and_then(|response| {
            (response.as_slice().len() <= max_response_bytes)
                .then_some(response)
                .ok_or(HostcallError::PayloadTooLarge)
        });
        complete_job(request_id, on_complete, outcome);
        drop(inflight);
    }
}

pub(super) fn complete_job(
    request_id: u64,
    on_complete: AsyncCompletion,
    outcome: Result<HostcallResponse, HostcallError>,
) {
    let (status, response) = match outcome {
        Ok(resp) => (wings_abi::STATUS_OK, Some(resp)),
        Err(HostcallError::Cancelled) => (wings_abi::STATUS_CANCELLED, None),
        Err(HostcallError::Timeout) => (wings_abi::STATUS_TIMEOUT, None),
        Err(HostcallError::ResourceExhausted(_)) => (wings_abi::STATUS_HEAP_EXHAUSTED, None),
        Err(_) => (wings_abi::STATUS_HOSTCALL_REJECTED, None),
    };
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        on_complete(request_id, status, response);
    }));
}
