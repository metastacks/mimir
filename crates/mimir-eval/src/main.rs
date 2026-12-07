//! `mimir-eval` CLI entry point (`SPEC-12`).

use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    match mimir_eval::cli::parse_args(&argv) {
        Ok(args) => match mimir_eval::cli::execute(args).await {
            Ok(code) => code,
            Err(err) => {
                eprintln!("mimir-eval: {err:#}");
                ExitCode::FAILURE
            }
        },
        Err(err) => {
            eprintln!("mimir-eval: {err:#}");
            ExitCode::FAILURE
        }
    }
}
