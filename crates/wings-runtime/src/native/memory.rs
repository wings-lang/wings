use crate::ResourceAccount;
use crate::allocator::{NativeAllocatorStats, global_allocator_stats};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NativeProcessMemory {
    pub resident_bytes: u64,
    pub footprint_bytes: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NativeMemoryLedger {
    pub runtime_ledger_bytes: u64,
    pub allocator: NativeAllocatorStats,
    pub os_process: Option<NativeProcessMemory>,
}

pub fn native_memory_ledger(runtime: &ResourceAccount) -> NativeMemoryLedger {
    NativeMemoryLedger {
        runtime_ledger_bytes: runtime.used().bytes,
        allocator: global_allocator_stats(),
        os_process: sample_process_memory(),
    }
}

#[cfg(target_os = "macos")]
pub fn sample_process_memory() -> Option<NativeProcessMemory> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage_info_v0>::zeroed();
    let rc = unsafe {
        libc::proc_pid_rusage(
            libc::getpid(),
            libc::RUSAGE_INFO_V0,
            usage.as_mut_ptr().cast::<libc::rusage_info_t>(),
        )
    };
    if rc != 0 {
        return None;
    }
    let usage = unsafe { usage.assume_init() };
    Some(NativeProcessMemory {
        resident_bytes: usage.ri_resident_size,
        footprint_bytes: usage.ri_phys_footprint,
    })
}

#[cfg(target_os = "linux")]
pub fn sample_process_memory() -> Option<NativeProcessMemory> {
    let page_size = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).ok()?;
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let rss_pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    let resident_bytes = rss_pages.checked_mul(page_size)?;

    let footprint_bytes = std::fs::read_to_string("/proc/self/smaps_rollup")
        .ok()
        .and_then(|rollup| {
            for line in rollup.lines() {
                if let Some(rest) = line.strip_prefix("Pss:") {
                    let kib: u64 = rest.split_whitespace().next()?.parse().ok()?;
                    return kib.checked_mul(1024);
                }
            }
            None
        })
        .unwrap_or(resident_bytes);

    Some(NativeProcessMemory {
        resident_bytes,
        footprint_bytes,
    })
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn sample_process_memory() -> Option<NativeProcessMemory> {
    None
}

#[cfg(unix)]
pub(crate) fn reclaim_pages(ptr: *mut u8, len: usize) -> bool {
    if ptr.is_null() || len == 0 {
        return false;
    }
    let page_size = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap_or(0);
    if !page_size.is_power_of_two() {
        return false;
    }
    let start = ptr as usize;
    let Some(end) = start.checked_add(len) else {
        return false;
    };
    let aligned_start = (start.saturating_add(page_size - 1)) & !(page_size - 1);
    let aligned_end = end & !(page_size - 1);
    if aligned_end <= aligned_start {
        return false;
    }
    let aligned_len = aligned_end - aligned_start;
    let addr = aligned_start as *mut libc::c_void;
    #[cfg(target_os = "linux")]
    {
        unsafe { libc::madvise(addr, aligned_len, libc::MADV_DONTNEED) == 0 }
    }
    #[cfg(target_os = "macos")]
    {
        // Prefer `MADV_FREE_REUSABLE` so XNU immediately deducts reclaimed
        // pages from `ri_phys_footprint`. Fall back to `MADV_FREE` if the
        // underlying VM map entry rejects reusable marking.
        if unsafe { libc::madvise(addr, aligned_len, libc::MADV_FREE_REUSABLE) } == 0 {
            return true;
        }
        unsafe { libc::madvise(addr, aligned_len, libc::MADV_FREE) == 0 }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        unsafe { libc::madvise(addr, aligned_len, libc::MADV_FREE) == 0 }
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn reuse_pages(ptr: *mut u8, len: usize) -> bool {
    if ptr.is_null() || len == 0 {
        return false;
    }
    let page_size = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap_or(0);
    if !page_size.is_power_of_two() {
        return false;
    }
    let start = ptr as usize;
    let Some(end) = start.checked_add(len) else {
        return false;
    };
    let aligned_start = (start.saturating_add(page_size - 1)) & !(page_size - 1);
    let aligned_end = end & !(page_size - 1);
    if aligned_end <= aligned_start {
        return false;
    }
    let aligned_len = aligned_end - aligned_start;
    let addr = aligned_start as *mut libc::c_void;
    unsafe { libc::madvise(addr, aligned_len, libc::MADV_FREE_REUSE) == 0 }
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn reuse_pages(_ptr: *mut u8, _len: usize) -> bool {
    false
}

#[cfg(not(unix))]
pub(crate) fn reclaim_pages(_ptr: *mut u8, _len: usize) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Resources;

    #[test]
    fn sample_process_memory_reports_positive_kernel_footprint() {
        let runtime = ResourceAccount::runtime_accounted(Resources {
            bytes: 1 << 20,
            processes: 1,
            messages: 1,
            requests: 1,
        })
        .unwrap();
        let ledger = native_memory_ledger(&runtime);
        assert!(ledger.runtime_ledger_bytes > 0);
        let os = ledger.os_process.expect("supported platform memory query");
        assert!(os.resident_bytes > 0);
        assert!(os.footprint_bytes > 0);
    }

    #[cfg(unix)]
    #[test]
    fn reclaim_pages_releases_anonymous_mapping_cleanly() {
        let page_size = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap();
        let len = page_size * 4;
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        assert_ne!(ptr, libc::MAP_FAILED);
        unsafe {
            std::ptr::write_bytes(ptr.cast::<u8>(), 0xA5, len);
        }
        assert!(reclaim_pages(ptr.cast::<u8>(), len));
        #[cfg(target_os = "macos")]
        assert!(reuse_pages(ptr.cast::<u8>(), len));
        // Sub-page range is a safe no-op returning false.
        assert!(!reclaim_pages(ptr.cast::<u8>(), page_size / 2));
        #[cfg(target_os = "macos")]
        assert!(!reuse_pages(ptr.cast::<u8>(), page_size / 2));
        unsafe {
            libc::munmap(ptr, len);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn reclaim_pages_reduces_macos_physical_footprint() {
        let len = 4 << 20;
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        assert_ne!(ptr, libc::MAP_FAILED);
        unsafe {
            std::ptr::write_bytes(ptr.cast::<u8>(), 0x5A, len);
        }
        let peak = sample_process_memory()
            .expect("macos rusage")
            .footprint_bytes;
        assert!(reclaim_pages(ptr.cast::<u8>(), len));
        let reclaimed = sample_process_memory()
            .expect("macos rusage")
            .footprint_bytes;
        assert!(
            reclaimed + (2 << 20) <= peak,
            "expected footprint drop after MADV_FREE_REUSABLE: peak={peak}, reclaimed={reclaimed}"
        );
        assert!(reuse_pages(ptr.cast::<u8>(), len));
        unsafe {
            libc::munmap(ptr, len);
        }
    }
}
