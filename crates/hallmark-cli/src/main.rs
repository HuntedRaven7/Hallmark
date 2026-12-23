//! The `hallmark` CLI entry point.

#![forbid(unsafe_code)]

mod cli;
mod client;

#[tokio::main]
async fn main() {
    if let Err(err) = cli::run(std::env::args().skip(1).collect()).await {
        eprintln!("hallmark: {err}");
        std::process::exit(1);
    }
}
