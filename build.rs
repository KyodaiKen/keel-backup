//! Cargo build script: warn when a build selects NEITHER binary target.
//!
//! `keel` needs the `tui` feature (default on), `keel-cli` needs the `cli`
//! feature. `cargo build --no-default-features` alone would silently build
//! nothing — this makes that mistake loud.

fn main() {
    let tui = std::env::var("CARGO_FEATURE_TUI").is_ok();
    let cli = std::env::var("CARGO_FEATURE_CLI").is_ok();
    if !tui && !cli {
        println!(
            "cargo:warning=no binary selected — build with default features (keel) \
             or --no-default-features --features cli (keel-cli)"
        );
    }
}
