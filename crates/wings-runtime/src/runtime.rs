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
    let embedded = wings_runtime::Embedded {
        manifest: unsafe { std::slice::from_raw_parts(manifest, manifest_len) },
        object: unsafe { std::slice::from_raw_parts(object, object_len) },
    };
    let mut drivers = wings_runtime::Drivers::default();
    unsafe { configure(std::ptr::from_mut(&mut drivers).cast()) };
    wings_runtime::execute_linked(Some(embedded), &[], drivers).into()
}

macro_rules! installer {
    ($symbol:ident, $method:ident) => {
        #[unsafe(no_mangle)]
        unsafe extern "C" fn $symbol(drivers: *mut wings_runtime::Drivers) {
            unsafe { (*drivers).$method() };
        }
    };
}

installer!(wings_link_outbound, outbound);
installer!(wings_link_inbound, inbound);
installer!(wings_link_journal, storage);
installer!(wings_link_clock, time);
installer!(wings_link_log, logging);
installer!(wings_link_ports, ports);
installer!(wings_link_http, http_listener);
installer!(wings_link_tcp, tcp_listener);
