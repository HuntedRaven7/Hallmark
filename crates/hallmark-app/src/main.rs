//! Hallmark desktop app entry point.

#![forbid(unsafe_code)]

fn main() {
    // Available in lean release packages that omit Rune's `tooling` feature so
    // installed packages can be smoke-tested without headless CLI flags.
    if std::env::args()
        .skip(1)
        .any(|arg| arg == "--version" || arg == "-V")
    {
        println!("hallmark-app {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    hallmark_app::run();
}
