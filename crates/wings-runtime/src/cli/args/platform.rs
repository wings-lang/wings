pub(super) const MAX_ARGUMENTS: usize = 47;
pub(super) const MAX_BYTES: usize = 16 << 10;

pub(super) fn parse_socket_addr(raw: &[u8], error: &str) -> Result<std::net::SocketAddr, String> {
    std::str::from_utf8(raw)
        .ok()
        .and_then(|value| value.parse::<std::net::SocketAddr>().ok())
        .ok_or_else(|| error.into())
}

pub(super) fn parse_non_empty_utf8(raw: &[u8], flag: &str) -> Result<String, String> {
    let text = std::str::from_utf8(raw).map_err(|_| format!("{flag} requires valid UTF-8"))?;
    if text.is_empty() {
        return Err(format!("{flag} must not be empty"));
    }
    Ok(text.to_owned())
}

pub(super) fn env_admin_token() -> Option<String> {
    std::env::var("WINGS_ADMIN_TOKEN")
        .ok()
        .filter(|v| !v.is_empty())
}

pub(super) fn parse_bounded(
    raw: &[u8],
    range: std::ops::RangeInclusive<usize>,
    name: &str,
) -> Result<usize, String> {
    std::str::from_utf8(raw)
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| range.contains(value))
        .ok_or_else(|| format!("{name} must be within {}..={}", range.start(), range.end()))
}

pub(super) struct Arguments<'argument> {
    pub(super) values: [&'argument [u8]; MAX_ARGUMENTS],
    pub(super) length: usize,
}

pub(super) fn native() -> Result<Arguments<'static>, String> {
    let (count, pointers) = os::raw();
    // SAFETY: `os::raw()` returns process-lifetime `(argc, argv)` from OS startup.
    unsafe { Arguments::from_raw(count, pointers) }
}

impl<'argument> Arguments<'argument> {
    pub(super) unsafe fn from_raw(
        count: libc::c_int,
        pointers: *const *const libc::c_char,
    ) -> Result<Self, String> {
        if count < 1 || count as usize > MAX_ARGUMENTS + 1 {
            return Err("invalid CLI argument count".into());
        }
        if pointers.is_null() {
            return Err("CLI argument pointers unavailable".into());
        }
        let mut arguments = Self {
            values: [&[]; MAX_ARGUMENTS],
            length: count as usize - 1,
        };
        let mut remaining = MAX_BYTES;
        for index in 0..arguments.length {
            // SAFETY: Caller guarantees `pointers` is valid for `count` entries (`index + 1 < count`).
            let pointer = unsafe { pointers.add(index + 1).read() };
            if pointer.is_null() {
                return Err("CLI argument pointer unavailable".into());
            }
            let mut length = 0;
            loop {
                if length == remaining {
                    return Err("CLI arguments exceed 16 KiB".into());
                }
                // SAFETY: Caller guarantees `pointer` is a NUL-terminated C string; we stop at NUL or `remaining`.
                if unsafe { pointer.add(length).read() } == 0 {
                    break;
                }
                length += 1;
            }
            // SAFETY: `pointer` points to `length` valid initialized bytes living for `'argument`.
            arguments.values[index] = unsafe { std::slice::from_raw_parts(pointer.cast(), length) };
            remaining -= length + 1;
        }
        Ok(arguments)
    }
}

#[cfg(target_os = "macos")]
mod os {
    pub fn raw() -> (libc::c_int, *const *const libc::c_char) {
        // SAFETY: macOS crt/dyld guarantees `_NSGetArgc()` and `_NSGetArgv()` return valid pointers.
        unsafe { (libc::_NSGetArgc().read(), libc::_NSGetArgv().read().cast()) }
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod os {
    use std::ptr;
    use std::sync::atomic::{AtomicI32, AtomicPtr, Ordering};

    static COUNT: AtomicI32 = AtomicI32::new(0);
    static POINTERS: AtomicPtr<*const libc::c_char> = AtomicPtr::new(ptr::null_mut());

    #[used]
    #[unsafe(link_section = ".init_array.00100")]
    static ARGUMENTS: extern "C" fn(
        libc::c_int,
        *const *const libc::c_char,
        *const *const libc::c_char,
    ) = capture;

    extern "C" fn capture(
        count: libc::c_int,
        pointers: *const *const libc::c_char,
        _environment: *const *const libc::c_char,
    ) {
        POINTERS.store(pointers.cast_mut(), Ordering::Relaxed);
        COUNT.store(count, Ordering::Relaxed);
    }

    pub fn raw() -> (libc::c_int, *const *const libc::c_char) {
        (
            COUNT.load(Ordering::Relaxed),
            POINTERS.load(Ordering::Relaxed).cast_const(),
        )
    }
}

#[cfg(not(any(target_os = "macos", all(target_os = "linux", target_env = "gnu"))))]
compile_error!("bounded CLI startup arguments require macOS or Linux glibc");
