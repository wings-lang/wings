#[global_allocator]
static ALLOCATOR: wings_runtime::WingsAllocator = wings_runtime::WingsAllocator::new();

fn main() -> std::process::ExitCode {
    if std::env::args_os().skip(1).eq(["--version"]) {
        println!("wings-runtime {}", env!("CARGO_PKG_VERSION"));
        return std::process::ExitCode::SUCCESS;
    }
    wings_runtime::execute(None, &[]).into()
}
