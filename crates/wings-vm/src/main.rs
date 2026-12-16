#[global_allocator]
static ALLOCATOR: wings_vm::WingsAllocator = wings_vm::WingsAllocator::new();

fn main() -> std::process::ExitCode {
    wings_vm::execute(None, &[]).into()
}
