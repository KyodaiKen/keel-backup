//! podman image capture: optional commit specs, then `podman save` to a stream.

use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};

use super::proc::as_user;

pub(crate) struct PodmanSaveConfig<'a> {
    pub images: &'a [String],
    /// Commit a live container to `tag` first, then save that tag too.
    pub commit: Option<&'a PodmanCommitSpec>,
    /// OS user to run podman as (via `runuser`).
    pub run_as: Option<&'a str>,
    pub out: &'a Path,
}

/// Container image spec for [`podman_save`].
pub(crate) struct PodmanCommitSpec {
    pub container: String,
    pub tag: String,
}

/// Optional `podman commit <container> <tag>` (consistent CoW state of a
/// live container — the legacy script's quadlet pattern), then
/// `podman save -o <out> <images…>`. Always `-o` (saving to stdout is
/// unreliable: progress text can leak into the tar). Returns the file size.
pub(crate) fn podman_save(cfg: &PodmanSaveConfig) -> Result<u64> {
    let mut to_save: Vec<String> = cfg.images.to_vec();
    if let Some(c) = cfg.commit {
        if !to_save.iter().any(|i| i == &c.tag) {
            to_save.push(c.tag.clone());
        }
        let (bin, pre) = as_user("podman", cfg.run_as);
        let o = Command::new(&bin)
            .args(&pre)
            .args(["commit", &c.container, &c.tag])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .with_context(|| format!("failed to spawn podman commit {}", c.container))?;
        if !o.status.success() {
            bail!(
                "`podman commit {} {}` failed ({}): {}",
                c.container,
                c.tag,
                o.status.code().map(|c| c.to_string()).unwrap_or_default(),
                String::from_utf8_lossy(&o.stderr).trim()
            );
        }
    }
    if to_save.is_empty() {
        bail!("podman_save: nothing to save (no images and no commit)");
    }
    let (bin, pre) = as_user("podman", cfg.run_as);
    let mut cmd = Command::new(&bin);
    cmd.args(&pre).arg("save").arg("-o").arg(cfg.out);
    for i in &to_save {
        cmd.arg(i);
    }
    let o = cmd
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .with_context(|| "failed to spawn podman save")?;
    if !o.status.success() {
        let _ = std::fs::remove_file(cfg.out);
        bail!(
            "`podman save {}` failed ({}): {}",
            to_save.join(", "),
            o.status.code().map(|c| c.to_string()).unwrap_or_default(),
            String::from_utf8_lossy(&o.stderr).trim()
        );
    }
    let size = std::fs::metadata(cfg.out).map(|m| m.len()).unwrap_or(0);
    if size == 0 {
        let _ = std::fs::remove_file(cfg.out);
        bail!(
            "podman save wrote no data to {} (image missing in that user's store, or the user cannot create files in the destination dir)",
            cfg.out.display()
        );
    }
    Ok(size)
}
