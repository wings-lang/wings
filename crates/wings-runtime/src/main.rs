#[global_allocator]
static ALLOCATOR: wings_runtime::WingsAllocator = wings_runtime::WingsAllocator::new();

fn main() -> std::process::ExitCode {
    wings_runtime::execute(None, &[]).into()
}
