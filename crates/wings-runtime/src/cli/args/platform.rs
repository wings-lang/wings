pub(super) const MAX_ARGUMENTS: usize = 47;
pub(super) const MAX_BYTES: usize = 16 << 10;

pub(super) struct Arguments<'argument> {
    pub(super) values: [&'argument [u8]; MAX_ARGUMENTS],
    pub(super) length: usize,
}

pub(super) fn native() -> Result<Arguments<'static>, String> {
    let (count, pointers) = platform::raw();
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
            let pointer = unsafe { pointers.add(index + 1).read() };
            if pointer.is_null() {
                return Err("CLI argument pointer unavailable".into());
            }
            let mut length = 0;
            loop {
                if length == remaining {
                    return Err("CLI arguments exceed 16 KiB".into());
                }
                if unsafe { pointer.add(length).read() } == 0 {
                    break;
                }
                length += 1;
            }
            arguments.values[index] = unsafe { std::slice::from_raw_parts(pointer.cast(), length) };
            remaining -= length + 1;
        }
        Ok(arguments)
    }
}

#[cfg(target_os = "macos")]
mod platform {
    pub fn raw() -> (libc::c_int, *const *const libc::c_char) {
        unsafe { (libc::_NSGetArgc().read(), libc::_NSGetArgv().read().cast()) }
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod platform {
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
