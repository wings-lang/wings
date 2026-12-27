use std::sync::atomic::{AtomicU64, Ordering};

use crate::scheduler::CachePadded;

pub(in crate::scheduler) struct RejectionCounters {
    total: CachePadded<AtomicU64>,
    draining: AtomicU64,
    request_table_full: AtomicU64,
    runtime_quota: AtomicU64,
    tenant_quota: AtomicU64,
    process_quota: AtomicU64,
    quota_bytes: AtomicU64,
    quota_processes: AtomicU64,
    quota_messages: AtomicU64,
    quota_requests: AtomicU64,
}

impl Default for RejectionCounters {
    fn default() -> Self {
        Self {
            total: CachePadded(AtomicU64::new(0)),
            draining: AtomicU64::new(0),
            request_table_full: AtomicU64::new(0),
            runtime_quota: AtomicU64::new(0),
            tenant_quota: AtomicU64::new(0),
            process_quota: AtomicU64::new(0),
            quota_bytes: AtomicU64::new(0),
            quota_processes: AtomicU64::new(0),
            quota_messages: AtomicU64::new(0),
            quota_requests: AtomicU64::new(0),
        }
    }
}

impl RejectionCounters {
    #[cfg(test)]
    #[inline]
    pub(in crate::scheduler) fn inc_total(&self) {
        self.total.0.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub(in crate::scheduler) fn total(&self) -> u64 {
        self.total.0.load(Ordering::Relaxed)
    }

    #[inline]
    pub(in crate::scheduler) fn record(&self, error: crate::RuntimeError) {
        self.total.0.fetch_add(1, Ordering::Relaxed);
        match error {
            crate::RuntimeError::SchedulerDraining => {
                self.draining.fetch_add(1, Ordering::Relaxed);
            }
            crate::RuntimeError::RequestTableFull => {
                self.request_table_full.fetch_add(1, Ordering::Relaxed);
            }
            crate::RuntimeError::ResourceExhausted(detail) => {
                match detail.level {
                    crate::ResourceLevel::Runtime => {
                        self.runtime_quota.fetch_add(1, Ordering::Relaxed);
                    }
                    crate::ResourceLevel::Tenant => {
                        self.tenant_quota.fetch_add(1, Ordering::Relaxed);
                    }
                    crate::ResourceLevel::Process => {
                        self.process_quota.fetch_add(1, Ordering::Relaxed);
                    }
                }
                match detail.dimension {
                    crate::ResourceDimension::Bytes => {
                        self.quota_bytes.fetch_add(1, Ordering::Relaxed);
                    }
                    crate::ResourceDimension::Processes => {
                        self.quota_processes.fetch_add(1, Ordering::Relaxed);
                    }
                    crate::ResourceDimension::Messages => {
                        self.quota_messages.fetch_add(1, Ordering::Relaxed);
                    }
                    crate::ResourceDimension::Requests => {
                        self.quota_requests.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            _ => {}
        }
    }

    #[inline]
    pub(in crate::scheduler) fn snapshot(&self) -> crate::RejectionMetrics {
        crate::RejectionMetrics {
            draining: self.draining.load(Ordering::Relaxed),
            request_table_full: self.request_table_full.load(Ordering::Relaxed),
            runtime_quota: self.runtime_quota.load(Ordering::Relaxed),
            tenant_quota: self.tenant_quota.load(Ordering::Relaxed),
            process_quota: self.process_quota.load(Ordering::Relaxed),
            quota_bytes: self.quota_bytes.load(Ordering::Relaxed),
            quota_processes: self.quota_processes.load(Ordering::Relaxed),
            quota_messages: self.quota_messages.load(Ordering::Relaxed),
            quota_requests: self.quota_requests.load(Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ResourceDimension, ResourceExhaustion, ResourceLevel, RuntimeError};

    #[test]
    fn rejection_counters_record_single_total_and_orthogonal_level_dimension_views() {
        let levels = [
            ResourceLevel::Runtime,
            ResourceLevel::Tenant,
            ResourceLevel::Process,
        ];
        let dimensions = [
            ResourceDimension::Bytes,
            ResourceDimension::Processes,
            ResourceDimension::Messages,
            ResourceDimension::Requests,
        ];
        let counters = RejectionCounters::default();
        for level in levels {
            for dimension in dimensions {
                let err = RuntimeError::ResourceExhausted(ResourceExhaustion::new(
                    level,
                    dimension,
                    2,
                    10,
                    Some(9),
                ));
                counters.record(err);
            }
        }
        counters.record(RuntimeError::RequestTableFull);
        counters.record(RuntimeError::SchedulerDraining);
        counters.record(RuntimeError::InvalidHandler);
        counters.record(RuntimeError::StalePid);

        assert_eq!(counters.total(), 16);
        let snap = counters.snapshot();
        assert_eq!(snap.runtime_quota, 4);
        assert_eq!(snap.tenant_quota, 4);
        assert_eq!(snap.process_quota, 4);
        assert_eq!(snap.quota_bytes, 3);
        assert_eq!(snap.quota_processes, 3);
        assert_eq!(snap.quota_messages, 3);
        assert_eq!(snap.quota_requests, 3);
        assert_eq!(snap.request_table_full, 1);
        assert_eq!(snap.draining, 1);
        // Level and dimension are orthogonal views of the same 12 quota rejections.
        assert_eq!(
            snap.runtime_quota + snap.tenant_quota + snap.process_quota,
            12
        );
        assert_eq!(
            snap.quota_bytes + snap.quota_processes + snap.quota_messages + snap.quota_requests,
            12
        );
    }
}
