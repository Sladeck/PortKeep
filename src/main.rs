use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    match portkeep::parse(std::env::args().skip(1)) {
        Ok(args) => portkeep::run(args).await,
        Err(code) => code,
    }
}
