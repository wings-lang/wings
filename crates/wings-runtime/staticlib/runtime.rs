#[global_allocator]
static ALLOCATOR: wings_runtime::WingsAllocator = wings_runtime::WingsAllocator::new();

#[unsafe(no_mangle)]
unsafe extern "C" fn wings_start_linked(
    manifest: *const u8,
    manifest_len: usize,
    object: *const u8,
    object_len: usize,
    configure: unsafe extern "C" fn(*mut std::ffi::c_void),
) -> libc::c_int {
    // SAFETY: Linked `build-exe` entrypoint passes static embedded `manifest` and `object` byte buffers.
    let (manifest_slice, object_slice) = unsafe {
        (
            std::slice::from_raw_parts(manifest, manifest_len),
            std::slice::from_raw_parts(object, object_len),
        )
    };
    let embedded = wings_runtime::Embedded {
        manifest: manifest_slice,
        object: object_slice,
    };
    let mut drivers = wings_runtime::Drivers::default();
    // SAFETY: `configure` is a generated non-unwinding C callback expecting `*mut Drivers`.
    unsafe { configure(std::ptr::from_mut(&mut drivers).cast()) };
    wings_runtime::execute_linked(Some(embedded), &[], drivers).into()
}

macro_rules! installer {
    ($symbol:ident, $method:ident) => {
        #[unsafe(no_mangle)]
        unsafe extern "C" fn $symbol(drivers: *mut wings_runtime::Drivers) {
            // SAFETY: Invoked by `configure` with the valid `&mut Drivers` pointer from `wings_start_linked`.
            unsafe { (*drivers).$method() };
        }
    };
}

installer!(wings_link_outbound, outbound);
installer!(wings_link_inbound, inbound);
installer!(wings_link_store, storage);
installer!(wings_link_clock, time);
installer!(wings_link_log, logging);
installer!(wings_link_ports, ports);
installer!(wings_link_http, http_listener);
installer!(wings_link_tcp, tcp_listener);
