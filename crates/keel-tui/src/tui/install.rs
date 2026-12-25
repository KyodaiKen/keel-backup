//! Inc ⑤ (2026-12-21): install / uninstall / repair — the root menu's
//! system-integration entries (concept lines 158–167).
//!
//! Split of responsibilities (the rule from the design survey):
//!   * everything that must stay USER-owned (the `.desktop` entry under
//!     `~/.local/share/applications`, the profile/log purge) happens
//!     IN-PROCESS;
//!   * everything that needs root (copying the binary to
//!     `/usr/local/bin`) goes through `sudo` with `stdin(Stdio::null())`
//!     — the `sudo -v` auth already happened via the Elevate path
//!     (run_app), so a credential prompt can never appear under raw mode.
//!
//! Install and Repair are the SAME idempotent operation (re-copy the
//! binary, re-generate the .desktop); only the confirm dialog differs.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::tui::dialogs::{self, DialogState};
use crate::tui::menu::{desktop_path, BIN_PATH};
use crate::tui::state::State;

/// What the menu's confirm dialog armed — run_loop picks this up after
/// `sudo -v` succeeded and performs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InstallOp {
    /// Copy the binary to /usr/local/bin + write the .desktop entry.
    /// Idempotent: safe when keel is already installed (repair/re-copy).
    Install,
    /// Remove the binary + the .desktop entry; `purge` additionally
    /// removes profiles/settings (`~/.config/keel`) and all logs.
    Uninstall { purge: bool },
}

// ---------------------------------------------------------------------------
// Confirm dialogs (open OVER the menu — render.rs draws the dialog on top)
// ---------------------------------------------------------------------------

/// Install / Repair confirm (the menu entry decided which wording).
pub(crate) fn confirm_install(st: &mut State, repair: bool) {
    let (title, body) = if repair {
        (
            "Repair keel installation",
            vec![
                "Re-copies the keel binary to /usr/local/bin and re-generates the app-drawer entry — whatever is missing gets created, whatever exists gets refreshed.".to_string(),
            ],
        )
    } else {
        (
            "Install keel",
            vec![
                format!("Copies the keel binary to {BIN_PATH} and creates the app-drawer entry (~/.local/share/applications)."),
                "Asks for root (sudo) — the terminal is handed over for the password prompt, then keel continues on its own.".to_string(),
            ],
        )
    };
    let cmd = if repair { "repair:go" } else { "install:go" };
    dialogs::open(
        st,
        DialogState::confirm(
            &title,
            &body,
            &[
                (if repair { "Repair (asks for root)" } else { "Install (asks for root)" }, cmd),
                ("Cancel", "close"),
            ],
        ),
    );
}

/// Uninstall confirm — the concept's "also remove profiles?" checkbox is
/// TWO explicit choice buttons instead: the dialog engine has no checkbox
/// mechanism, and for a destructive choice explicit beats implicit.
pub(crate) fn confirm_uninstall(st: &mut State) {
    dialogs::open(
        st,
        DialogState::confirm(
            "Uninstall keel",
            &[
                format!("Removes {BIN_PATH} and the app-drawer entry."),
                "Asks for root (sudo) — the terminal is handed over for the password prompt.".to_string(),
                "Your profiles and logs stay unless you choose to remove them too.".to_string(),
            ],
            &[
                ("Uninstall — keep profiles & logs", "uninstall:keep"),
                ("Uninstall — also remove profiles, settings & logs", "uninstall:purge"),
                ("Cancel", "close"),
            ],
        ),
    );
}

// ---------------------------------------------------------------------------
// The operation itself (runs in-process, after `sudo -v` succeeded)
// ---------------------------------------------------------------------------

/// Perform `op`; returns the status message for the status bar. Every
/// step reports its own failure — a partial install (binary copied,
/// .desktop write failed) must say exactly which piece failed.
pub(crate) fn perform(op: &InstallOp) -> String {
    match op {
        InstallOp::Install => perform_install(),
        InstallOp::Uninstall { purge } => perform_uninstall(*purge),
    }
}

fn perform_install() -> String {
    // 1. The binary: copy unless we ARE the target already (running the
    //    installed copy = repair-in-place, nothing to copy).
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => return format!("install failed: cannot determine own path — {e}"),
    };
    if exe != Path::new(BIN_PATH) {
        // `install -D -m 755` = copy + chmod + create leading dirs in one
        // coreutils step. stdin null: sudo must never prompt here (the
        // Elevate path already ran `sudo -v`).
        let st = Command::new("sudo")
            .args(["install", "-D", "-m", "755"])
            .arg(&exe)
            .arg(BIN_PATH)
            .stdin(Stdio::null())
            .status();
        match st {
            Ok(s) if s.success() => {}
            Ok(s) => return format!("install failed: install exited with {}", s.code().unwrap_or(-1)),
            Err(e) => return format!("install failed: could not run sudo install — {e}"),
        }
    }

    // 2. The .desktop entry — USER-owned, written in-process (never from
    //    the root child; the file must belong to the desktop user).
    let Some(desk) = desktop_path() else {
        return "installed binary, but no $HOME — could not write the app-drawer entry".into();
    };
    let contents = desktop_contents();
    if let Err(e) = fs::write(&desk, contents) {
        return format!("binary is in place, but writing {} failed — {e}", desk.display());
    }

    // 3. Drawer refresh — best effort; most DEs watch the directory and
    //    pick the change up without it.
    refresh_desktop_db();

    if exe == Path::new(BIN_PATH) {
        "repaired: app-drawer entry refreshed (binary already in place)".into()
    } else {
        format!("installed: {} -> {BIN_PATH} + app-drawer entry", exe.display())
    }
}

fn perform_uninstall(purge: bool) -> String {
    // 1. The binary — root's job.
    let rm = Command::new("sudo")
        .args(["rm", "-f", BIN_PATH])
        .stdin(Stdio::null())
        .status();
    match rm {
        Ok(s) if s.success() => {}
        Ok(s) => return format!("uninstall failed: removing {BIN_PATH} exited with {}", s.code().unwrap_or(-1)),
        Err(e) => return format!("uninstall failed: could not run sudo rm — {e}"),
    }

    // 2. The .desktop entry — user-owned, in-process.
    let mut notes = vec![format!("removed {BIN_PATH}")];
    if let Some(desk) = desktop_path() {
        match fs::remove_file(&desk) {
            Ok(()) => notes.push("removed the app-drawer entry".into()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => notes.push(format!("WARNING: could not remove {}: {e}", desk.display())),
        }
    }
    refresh_desktop_db();

    // 3. Purge — profiles/settings + every log location keel ever wrote.
    if purge {
        if let Some(home) = home_dir() {
            let cfg = home.join(".config").join("keel");
            match fs::remove_dir_all(&cfg) {
                Ok(()) => notes.push("removed profiles & settings (~/.config/keel)".into()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => notes.push(format!("WARNING: could not remove {}: {e}", cfg.display())),
            }
        }
        // Logs: /var/log/keel (root) + the XDG state fallback (user).
        let v = Command::new("sudo")
            .args(["rm", "-rf", "/var/log/keel"])
            .stdin(Stdio::null())
            .status();
        match v {
            Ok(s) if s.success() => notes.push("removed /var/log/keel".into()),
            Ok(_) => notes.push("WARNING: /var/log/keel was not removed".into()),
            Err(e) => notes.push(format!("WARNING: could not remove /var/log/keel — {e}")),
        }
        if let Some(home) = home_dir() {
            let state_logs = match std::env::var("XDG_STATE_HOME") {
                Ok(x) if !x.is_empty() => PathBuf::from(x).join("keel").join("logs"),
                _ => home.join(".local").join("state").join("keel").join("logs"),
            };
            match fs::remove_dir_all(&state_logs) {
                Ok(()) => notes.push("removed local logs".into()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => notes.push(format!("WARNING: could not remove {}: {e}", state_logs.display())),
            }
        }
    }

    notes.join(" · ")
}

/// The .desktop entry content (concept: no Icon line — keel ships no icon
/// yet; Terminal=true because the TUI needs a terminal).
fn desktop_contents() -> String {
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Keel Backup\n\
         Comment=Profile-driven system backups\n\
         Exec={BIN_PATH} tui\n\
         Terminal=true\n\
         Categories=System;Filesystem;\n"
    )
}

/// `update-desktop-database` on the user's applications dir — best
/// effort; the binary may not exist on minimal systems and most DEs
/// watch the dir anyway.
fn refresh_desktop_db() {
    let Some(desk) = desktop_path() else { return };
    let Some(dir) = desk.parent() else { return };
    let _ = Command::new("update-desktop-database")
        .arg(dir)
        .stdin(Stdio::null())
        .status();
}

fn home_dir() -> Option<PathBuf> {
    std::env::var("HOME")
        .ok()
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_contents_is_a_valid_entry() {
        let c = desktop_contents();
        assert!(c.starts_with("[Desktop Entry]\n"));
        assert!(c.contains("Type=Application\n"));
        assert!(c.contains(&format!("Exec={BIN_PATH} tui\n")));
        assert!(c.contains("Terminal=true\n"));
        assert!(c.contains("Categories=System;Filesystem;\n"));
        // No Icon line yet (concept: keel ships no icon).
        assert!(!c.contains("Icon="));
    }

    #[test]
    fn install_op_is_idempotent_by_construction() {
        // Install == Repair: one variant, no state to diverge. The menu
        // decides the wording; the op is identical.
        let a = InstallOp::Install;
        let b = InstallOp::Install;
        assert_eq!(a, b);
    }

    #[test]
    fn uninstall_purge_flag_carries_the_choice() {
        assert!(!matches!(InstallOp::Uninstall { purge: false }, InstallOp::Uninstall { purge: true }));
        assert!(matches!(InstallOp::Uninstall { purge: true }, InstallOp::Uninstall { purge: true }));
    }

    #[test]
    fn confirm_dialogs_open_with_the_right_vocabulary() {
        let mut st = State::new(None);
        confirm_install(&mut st, false);
        let d = st.dialog.as_ref().expect("dialog open");
        assert_eq!(d.title, "Install keel");
        let cmds: Vec<&str> = d.choices.iter().map(|c| c.cmd.as_str()).collect();
        assert_eq!(cmds, vec!["install:go", "close"]);

        confirm_install(&mut st, true);
        let d = st.dialog.as_ref().expect("dialog open");
        assert_eq!(d.title, "Repair keel installation");
        assert_eq!(d.choices[0].cmd, "repair:go");

        confirm_uninstall(&mut st);
        let d = st.dialog.as_ref().expect("dialog open");
        assert_eq!(d.title, "Uninstall keel");
        let cmds: Vec<&str> = d.choices.iter().map(|c| c.cmd.as_str()).collect();
        assert_eq!(cmds, vec!["uninstall:keep", "uninstall:purge", "close"]);
        // Three choices = the keep/purge split is visible, not hidden.
        assert_eq!(d.choices.len(), 3);
    }
}