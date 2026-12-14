mod cli;
mod driver;

fn main() -> std::process::ExitCode {
    driver::execute(None).into()
}
