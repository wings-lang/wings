#[global_allocator]
static ALLOCATOR: wings_runtime::WingsAllocator = wings_runtime::WingsAllocator::new();

#[unsafe(no_mangle)]
unsafe extern "C" fn wings_start_linked(
    manifest: *const u8,
    manifest_len: usize,
    actors: *const wings_runtime::LinkedActor,
    actor_count: usize,
    image_bytes: u64,
    configure: unsafe extern "C" fn(*mut std::ffi::c_void),
) -> libc::c_int {
    let manifest_slice = if manifest_len == 0 {
        &[]
    } else if manifest.is_null() {
        return 1;
    } else {
        // SAFETY: Linked `build-exe` entrypoint passes a static read-only `manifest` of `manifest_len` bytes.
        unsafe { std::slice::from_raw_parts(manifest, manifest_len) }
    };
    let actor_slice = if actor_count == 0 {
        &[]
    } else if actors.is_null() {
        return 1;
    } else {
        // SAFETY: `actors` is non-null and holds `actor_count` static `LinkedActor` descriptors.
        unsafe { std::slice::from_raw_parts(actors, actor_count) }
    };
    let embedded = wings_runtime::Embedded {
        manifest: manifest_slice,
        actors: actor_slice,
        image_bytes,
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
installer!(wings_link_random, random);
installer!(wings_link_config, config);
installer!(wings_link_log, logging);
installer!(wings_link_ports, ports);
installer!(wings_link_http, http_listener);
installer!(wings_link_tcp, tcp_listener);
