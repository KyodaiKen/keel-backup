//! keel-tui — the interactive TUI (ratatui/crossterm).
//!
//! A separate crate from [`keel_core`] so the headless `keel-cli` binary
//! physically cannot compile TUI code or dependencies in. The entry point
//! the `keel` binary calls is [`run_app`].

mod tui;

pub use tui::run_app;
