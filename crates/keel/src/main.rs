//! keel — the full binary: TUI front door + all CLI subcommands.
//!
//! Thin wrapper by design (Phase 4b): all logic lives in `keel-core`
//! (dispatch + engines) and `keel-tui` (the interactive UI). The only
//! thing this binary adds is the front-door routing: bare `keel` or
//! `keel tui` launches the TUI; every other subcommand dispatches
//! straight through `keel_core::cli`.

use anyhow::Result;

fn main() -> Result<()> {
    let cli = keel_core::cli::parse();
    match cli.cmd {
        None | Some(keel_core::cli::Cmd::Tui) => keel_tui::run_app(cli.profile),
        Some(cmd) => keel_core::cli::dispatch(cli.profile.as_deref(), cmd),
    }
}
