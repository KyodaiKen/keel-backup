//! Tool preflight (B2/Q, Kyo 2026-12-22): check the binaries the plan's
//! methods need BEFORE a run starts. The normal live ISOs ship no
//! `borg` / `mksquashfs`, so a run would only discover that mid-flight —
//! the per-method runtime gates (plan/methods.rs `push_bin_fail`) fail
//! those methods individually, but the user learns about it after a long
//! run. The gate surfaces the verdict up front: every tool the plan uses
//! gets a `[Supported]` / `[NOT supported]` line (Kyo's wording, m:3740)
//! plus the detected package manager's install command.
//!
//! Two checks per tool:
//! * `which()` — is the binary on PATH at all;
//! * a SMOKE test for the engines that can be silently broken — the
//!   12-22 offline field test saw `mksquashfs` abort with
//!   `free(): invalid pointer` on an 8.4 GiB rootfs (an internal crash of
//!   that live ISO's binary, not a keel bug; the source survived on its
//!   tar method). A tiny temp image catches the missing/broken class;
//!   `borg --version` catches a broken borg. A size-dependent crash like
//!   the 12-22 one is NOT predictable from a small image — the honest
//!   answer to B2 is that the crash is external and the per-method gate
//!   already made it non-fatal.
//!
//! "Start anyway" overrides the gate (the dialog's choice sets
//! `preflight_ok` + stashes the confirm's `y`, so the mouse-up arm feeds
//! it through the existing start path); the per-method runtime gates stay
//! as the last line of defence.

use keel_core::plan::{MethodKind, Plan};
use crate::tui::dialogs::{self, DialogState};
use crate::tui::state::State;

/// The gate's verdict. `Ready` = every tool the plan needs is present and
/// healthy (and `st.preflight_ok` is now set). `Dialog` = something is
/// missing/broken — the dialog is open and owns the screen.
pub(crate) enum Gate {
    Ready,
    Dialog,
}

/// The tools a plan's methods need, deduplicated and in first-use order.
/// `Plain` sources need no packaging binary. Pure — unit-testable.
pub(crate) fn tools_for_plan(plan: &Plan) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = Vec::new();
    for it in &plan.items {
        for m in &it.methods {
            let tools: &[&str] = match m.kind {
                MethodKind::Btrfs => &["btrfs", "zstd"],
                MethodKind::Tar => &["tar", "zstd"],
                MethodKind::Squashfs => &["mksquashfs"],
                MethodKind::Borg => &["borg"],
                MethodKind::Plain => &[],
            };
            for t in tools {
                if !out.contains(t) {
                    out.push(t);
                }
            }
        }
    }
    out
}

/// The package that provides a tool (the common name across Fedora /
/// Debian / Arch). Pure — unit-testable.
pub(crate) fn pkg_for(tool: &str) -> &str {
    match tool {
        "mksquashfs" | "unsquashfs" => "squashfs-tools",
        "borg" => "borgbackup",
        "btrfs" => "btrfs-progs",
        "zstd" => "zstd",
        "tar" => "tar",
        other => other,
    }
}

/// The detected package manager's name, or None when no known manager is
/// on PATH. Pure-ish (which() is I/O but cheap and side-effect free).
pub(crate) fn detect_mgr() -> Option<&'static str> {
    for mgr in ["dnf", "apt", "pacman", "zypper"] {
        if keel_core::detect::which(mgr).is_some() {
            return Some(mgr);
        }
    }
    None
}

/// The install command for the detected manager. Pure — unit-testable.
pub(crate) fn install_cmd(mgr: Option<&str>, pkgs: &[String]) -> String {
    let pkgs = pkgs.join(" ");
    match mgr {
        Some("dnf") => format!("sudo dnf install {pkgs}"),
        Some("apt") => format!("sudo apt install {pkgs}"),
        Some("pacman") => format!("sudo pacman -S {pkgs}"),
        Some("zypper") => format!("sudo zypper install {pkgs}"),
        _ => format!("install {pkgs} with your package manager"),
    }
}

/// Smoke test: build a tiny squashfs image with the real binary. `None` =
/// healthy; `Some(msg)` = broken (the message goes into the dialog). A
/// fresh temp dir + one file keeps it under ~100 ms.
pub(crate) fn smoke_mksquashfs() -> Option<String> {
    let dir = std::env::temp_dir().join(format!("keel-pf-sq-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    if std::fs::create_dir_all(&dir).is_err() {
        return Some("temp dir could not be created".to_string());
    }
    let _ = std::fs::write(dir.join("f"), b"keel preflight");
    let out = dir.join("o.squashfs");
    let res = std::process::Command::new("mksquashfs")
        .arg(&dir)
        .arg(&out)
        .arg("-quiet")
        .arg("-comp")
        .arg("zstd")
        .output();
    let verdict = match res {
        Ok(o) if o.status.success() => {
            let len = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
            if len > 0 {
                None
            } else {
                Some("produced an empty image".to_string())
            }
        }
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
            Some(format!(
                "exited {}{}",
                o.status,
                if err.is_empty() {
                    String::new()
                } else {
                    format!(" — {err}")
                }
            ))
        }
        Err(e) => Some(e.to_string()),
    };
    let _ = std::fs::remove_dir_all(&dir);
    verdict
}

/// Smoke test: `borg --version` exits 0 on a healthy binary.
pub(crate) fn smoke_borg() -> Option<String> {
    match std::process::Command::new("borg").arg("--version").output() {
        Ok(o) if o.status.success() => None,
        Ok(o) => Some(format!("`borg --version` exited {}", o.status)),
        Err(e) => Some(e.to_string()),
    }
}

/// Run the gate for the loaded plan. All tools healthy → set
/// `preflight_ok` and return `Ready`. Anything missing/broken → open the
/// generic dialog (per-tool verdicts + the install hint + "Start anyway")
/// and return `Dialog`. A missing plan skips the gate (the run surfaces
/// its own error).
pub(crate) fn gate(st: &mut State) -> Gate {
    let Some(plan) = st.plan.as_ref() else {
        st.preflight_ok = true;
        return Gate::Ready;
    };
    let tools = tools_for_plan(plan);

    // One verdict per tool: (tool, pkg, path, problem).
    let mut bad_pkgs: Vec<String> = Vec::new();
    let mut rows: Vec<(String, &'static str, Option<String>, Option<String>)> = Vec::new();
    for t in &tools {
        let path = keel_core::detect::which(t);
        let problem = if path.is_none() {
            Some("not on PATH".to_string())
        } else {
            match *t {
                "mksquashfs" => smoke_mksquashfs(),
                "borg" => smoke_borg(),
                _ => None,
            }
        };
        if problem.is_some() {
            let pkg = pkg_for(t).to_string();
            if !bad_pkgs.contains(&pkg) {
                bad_pkgs.push(pkg);
            }
        }
        rows.push((t.to_string(), pkg_for(t), path, problem));
    }

    if bad_pkgs.is_empty() {
        st.preflight_ok = true;
        return Gate::Ready;
    }

    // ---- build the dialog body ------------------------------------------
    let mut body: Vec<String> = vec!["Tool check before the run — what the plan's methods need:".to_string()];
    for (name, _pkg, path, problem) in &rows {
        let verdict = match problem {
            None => format!("[Supported]{}", path.as_ref().map(|p| format!("  {p}")).unwrap_or_default()),
            Some(p) => format!("[NOT supported] — {p}"),
        };
        body.push(format!("  {name:<12} {verdict}"));
    }
    body.push(String::new());
    body.push("Install the missing tools:".to_string());
    body.push(format!("  {}", install_cmd(detect_mgr(), &bad_pkgs)));
    body.push(String::new());
    body.push("A missing tool fails only its own method — the run can still start.".to_string());

    dialogs::open(
        st,
        DialogState::confirm(
            "Tool check",
            &body,
            &[("Start anyway", "pf:go"), ("Cancel", "close")],
        ),
    );
    Gate::Dialog
}

#[cfg(test)]
mod tests {
    use super::*;
    use keel_core::plan::{Method, PlanItem};
    use std::path::PathBuf;

    fn item(methods: Vec<MethodKind>) -> PlanItem {
        PlanItem {
            idx: 0,
            name: "x".into(),
            source: "/".into(),
            tree: Some(PathBuf::from("/")),
            excludes: vec![],
            spec: keel_core::profile::SourceSpec::Tree {
                active: true,
                path: PathBuf::from("/"),
                category: "os".into(),
                name: None,
                methods: None,
                excludes: vec![],
                subvolumes: keel_core::profile::SubvolumeSelection::All,
                per: Vec::new(),
            },
            category: "os".into(),
            methods: methods
                .into_iter()
                .map(|k| Method {
                    kind: k,
                    artifact: "a".into(),
                })
                .collect(),
            manifest_source: None,
            manifest_subvol: None,
        }
    }

    fn plan(items: Vec<PlanItem>) -> Plan {
        Plan {
            profile_path: PathBuf::from("/p.yaml"),
            profile_name: "p".into(),
            destination: "d".into(),
            day_dir: PathBuf::from("/d"),
            items,
            skipped: vec![],
        }
    }

    #[test]
    fn tools_for_plan_collects_and_dedups() {
        // btrfs -> btrfs+zstd; tar -> tar+zstd (zstd deduped); squashfs;
        // borg; plain -> nothing.
        let p = plan(vec![
            item(vec![MethodKind::Btrfs]),
            item(vec![MethodKind::Tar]),
            item(vec![MethodKind::Squashfs]),
            item(vec![MethodKind::Borg]),
            item(vec![MethodKind::Plain]),
        ]);
        assert_eq!(
            tools_for_plan(&p),
            vec!["btrfs", "zstd", "tar", "mksquashfs", "borg"]
        );
    }

    #[test]
    fn tools_for_plan_empty_is_empty() {
        assert!(tools_for_plan(&plan(vec![])).is_empty());
        assert!(tools_for_plan(&plan(vec![item(vec![MethodKind::Plain])])).is_empty());
    }

    #[test]
    fn pkg_for_maps_engines() {
        assert_eq!(pkg_for("mksquashfs"), "squashfs-tools");
        assert_eq!(pkg_for("unsquashfs"), "squashfs-tools");
        assert_eq!(pkg_for("borg"), "borgbackup");
        assert_eq!(pkg_for("btrfs"), "btrfs-progs");
        assert_eq!(pkg_for("zstd"), "zstd");
        assert_eq!(pkg_for("tar"), "tar");
        // unknown tools pass through
        assert_eq!(pkg_for("weird"), "weird");
    }

    #[test]
    fn install_cmd_per_manager() {
        let pkgs = vec!["squashfs-tools".to_string(), "borgbackup".to_string()];
        assert_eq!(
            install_cmd(Some("dnf"), &pkgs),
            "sudo dnf install squashfs-tools borgbackup"
        );
        assert_eq!(
            install_cmd(Some("apt"), &pkgs),
            "sudo apt install squashfs-tools borgbackup"
        );
        assert_eq!(
            install_cmd(Some("pacman"), &pkgs),
            "sudo pacman -S squashfs-tools borgbackup"
        );
        assert_eq!(
            install_cmd(Some("zypper"), &pkgs),
            "sudo zypper install squashfs-tools borgbackup"
        );
        assert_eq!(
            install_cmd(None, &pkgs),
            "install squashfs-tools borgbackup with your package manager"
        );
    }
}
