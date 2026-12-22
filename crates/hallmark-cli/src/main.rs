//! The `hallmark` CLI entry point.

#![forbid(unsafe_code)]

fn main() {
    println!("{} {}", hallmark_core::NAME, env!("CARGO_PKG_VERSION"));
}
