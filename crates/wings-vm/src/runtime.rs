#[global_allocator]
static ALLOCATOR: wings_vm::WingsAllocator = wings_vm::WingsAllocator::new();

#[unsafe(no_mangle)]
unsafe extern "C" fn wings_start(
    manifest: *const u8,
    manifest_len: usize,
    object: *const u8,
    object_len: usize,
) -> libc::c_int {
    let embedded = wings_vm::Embedded {
        manifest: unsafe { std::slice::from_raw_parts(manifest, manifest_len) },
        object: unsafe { std::slice::from_raw_parts(object, object_len) },
    };
    wings_vm::execute(Some(embedded), &[]).into()
}
