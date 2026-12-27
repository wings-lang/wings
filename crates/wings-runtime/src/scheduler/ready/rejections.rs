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
    pub(in crate::scheduler) fn record(&self, error: &str) {
        self.total.0.fetch_add(1, Ordering::Relaxed);
        if error == crate::RuntimeError::SchedulerDraining.as_str() {
            self.draining.fetch_add(1, Ordering::Relaxed);
        } else if error == crate::RuntimeError::RequestTableFull.as_str() {
            self.request_table_full.fetch_add(1, Ordering::Relaxed);
        } else if let Some((level, dim)) = crate::RuntimeError::parse_resource_exhausted(error) {
            match level {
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
            if let Some(dim) = dim {
                match dim {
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
