//! systemd state capture: unit list -> YAML artifact.

use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};
use serde::Serialize;

use super::time::ts_utc;

/// One row of `systemctl list-unit-files`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct UnitFile {
    pub name: String,
    #[serde(rename = "type")]
    pub(crate) ty: String,
    pub state: String,
}

#[derive(Debug, Serialize)]
struct SystemdStateDoc {
    format: String,
    captured_utc: String,
    units: Vec<UnitFile>,
}

/// `systemctl list-unit-files` → YAML artifact (unit, type, state) for
/// bare-metal restore: on the fresh system, `systemctl enable` the enabled
/// units and `systemctl mask` the masked ones. Returns the file size.
pub fn systemd_state(out: &Path) -> Result<u64> {
    let o = Command::new("systemctl")
        .args(["list-unit-files", "--no-legend", "--no-pager"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .context("failed to spawn systemctl list-unit-files")?;
    if !o.status.success() {
        bail!(
            "`systemctl list-unit-files` failed ({}): {}",
            o.status.code().map(|c| c.to_string()).unwrap_or_default(),
            String::from_utf8_lossy(&o.stderr).trim()
        );
    }
    let mut units = Vec::new();
    for line in String::from_utf8_lossy(&o.stdout).lines() {
        let mut it = line.split_whitespace();
        let (Some(name), Some(ty), Some(state)) = (it.next(), it.next(), it.next()) else {
            continue;
        };
        units.push(UnitFile {
            name: name.into(),
            ty: ty.into(),
            state: state.into(),
        });
    }
    if units.is_empty() {
        bail!("systemctl list-unit-files returned no units — cannot capture systemd state");
    }
    let doc = SystemdStateDoc {
        format: "keel/systemd-state/1".into(),
        captured_utc: ts_utc(),
        units,
    };
    let text = serde_yaml::to_string(&doc).context("serializing systemd state")?;
    std::fs::write(out, text.as_bytes())
        .with_context(|| format!("writing systemd state to {}", out.display()))?;
    let size = std::fs::metadata(out).map(|m| m.len()).unwrap_or(0);
    Ok(size)
}
