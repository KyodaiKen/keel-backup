//! keel-cli — the headless binary: explicit subcommands only, no TUI.
//!
//! Thin wrapper by design (Phase 4b): all logic lives in `keel-core`.
//! This binary exists so automation installs can carry a build that
//! physically contains no ratatui/crossterm — the TUI code is in a
//! separate crate this binary never links.

use anyhow::Result;

fn main() -> Result<()> {
    let cli = keel_core::cli::parse_headless();
    // Bare invocation OR an explicit `tui`: no TUI compiled in — point at
    // the explicit subcommands instead of failing cryptically. (Same exit
    // code as the old feature-gated build: 2.)
    let Some(cmd) = cli.cmd.filter(|c| !matches!(c, keel_core::cli::Cmd::Tui)) else {
        let bin = std::env::args().next().unwrap_or_else(|| "keel-cli".to_string());
        eprintln!("{bin}: the interactive TUI is not compiled into this build.");
        eprintln!("Use an explicit subcommand instead: doctor, suggest, plan, run, restore.");
        std::process::exit(2);
    };
    keel_core::cli::dispatch(cli.profile.as_deref(), cmd)
}
