//! Read model for `manifest.yaml` (keel/2 + keel/3) and the gpt
//! info sidecar, plus the pure lookup helpers over them.

use std::collections::BTreeMap;
use serde::Deserialize;

#[derive(Debug, Default, Deserialize)]
pub(crate) struct MMethod {
    pub(crate) engine: String,
    #[serde(default)]
    pub(crate) ok: bool,
    #[serde(default)]
    pub(crate) stream_rel: Option<String>,
    #[serde(default)]
    pub(crate) extra: BTreeMap<String, String>,
    /// keel/3 borg: archive name inside the repo (MethodEntry top-level
    /// field — the native restore needs it for `borg extract`).
    #[serde(default)]
    pub(crate) archive: Option<String>,
    /// keel/3 borg: repo holding the archive.
    #[serde(default)]
    pub(crate) repo: Option<String>,
    /// Error text when `ok` is false (shown in the native dry-run).
    #[serde(default)]
    pub(crate) error: Option<String>,
    /// Raw (uncompressed) bytes the method captured — feeds the native
    /// restore's finite progress bar. keel/2 manifests lack it (default).
    #[serde(default)]
    pub(crate) raw_bytes: Option<u64>,
    /// keel/3 borg: the snapshot/capture path handed to `borg create`.
    /// The archive stores FULL paths (leading slash stripped — verified
    /// borg 1.4.5), so the number of leading components to strip on
    /// extract equals the number of components of this path
    /// (`/boot/efi` → 2, `/.keel-rootfs` → 1). Kyo field bug 2026-12-18:
    /// a hardcoded strip-1 nested the ESP as `efi/efi/...`.
    #[serde(default)]
    pub(crate) snapshot: Option<String>,
}

/// Leading path components a borg archive stores for one capture: the
/// snapshot path's components (empty segments ignored; a bare `/` or an
/// empty string falls back to 1). keel/2 (kind `""`) → 0 = unknown
/// archive shape, extract as-is. keel/3 without a recorded snapshot
/// falls back to 1 (the pre-field-fix behavior — snapshots were always
/// single-component until multi-level capture paths existed).
pub(crate) fn borg_strip_components(kind: &str, snapshot: Option<&str>) -> usize {
    if kind.is_empty() {
        return 0;
    }
    match snapshot {
        Some(p) => {
            let n = p.split('/').filter(|c| !c.is_empty()).count();
            if n == 0 { 1 } else { n }
        }
        None => 1,
    }
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct MFsMember {
    pub(crate) device: String,
}

/// The manifest's stable filesystem identity (keel/3 `fs:` block).
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct MFsIdentity {
    pub(crate) fstype: String,
    pub(crate) uuid: String,
    #[serde(default)]
    pub(crate) label: Option<String>,
    #[serde(default)]
    pub(crate) members: Vec<MFsMember>,
    #[serde(default)]
    pub(crate) data_raid: Option<String>,
    #[serde(default)]
    pub(crate) meta_raid: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct MSource {
    pub(crate) name: String,
    pub(crate) source: String,
    pub(crate) category: String,
    /// keel/3: source kind (`gpt`, `efi`, `creds`, `tree`, …). keel/2
    /// manifests lack it (default "") — the legacy lookup then falls back to
    /// the engine name in the method entries.
    #[serde(default)]
    pub(crate) kind: String,
    /// keel/3: stable filesystem identity of the source. keel/2 manifests
    /// lack it (default None).
    #[serde(default)]
    pub(crate) fs: Option<MFsIdentity>,
    /// keel/3: subvolume the source lives in, relative to the FS top
    /// (`root`, `home`, …); None = top-level or non-btrfs. keel/2 lacks it.
    #[serde(default)]
    pub(crate) subvol: Option<String>,
    pub(crate) methods: Vec<MMethod>,
}

/// Pure: is this manifest entry the EFI system partition? The live path
/// (`source:`) is the PRIMARY signal — the ESP mounted at a `/boot…` path
/// (`/boot/efi`, or `/boot` itself). But an offline capture whose fstab
/// identity could not be resolved may carry a placeholder source (field
/// 2026-12-23: the ESP entry said `source: /`, so the restore side never
/// placed the payload and the machine stayed unbootable). Deterministic
/// fallback signals: category `boot` + the seed's name `esp`, or a vfat
/// filesystem identity — the ESP IS the vfat partition of a UEFI disk.
pub(crate) fn is_esp_source(s: &MSource) -> bool {
    if s.source.trim_end_matches('/') == "/boot/efi" {
        return true;
    }
    if s.category != "boot" {
        return false;
    }
    s.name == "esp" || s.fs.as_ref().is_some_and(|f| f.fstype.eq_ignore_ascii_case("vfat"))
}

#[derive(Debug, Deserialize)]
pub(crate) struct MManifest {
    pub(crate) host: String,
    pub(crate) completed_utc: String,
    #[serde(default)]
    pub(crate) complete: bool,
    pub(crate) entries: Vec<MSource>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct InfoPart {
    pub(crate) num: u32,
    #[serde(default)]
    pub(crate) uuid: Option<String>,
    #[serde(default)]
    pub(crate) fstype: String,
    #[serde(default)]
    pub(crate) role: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct PartitionInfo {
    pub(crate) disk: String,
    #[serde(default)]
    pub(crate) size_bytes: Option<u64>,
    pub(crate) partitions: Vec<InfoPart>,
}

/// First successful method with artifacts for `engine` (keel/2 manifests,
/// where gpt/efi/creds were engine names; in keel/3 the engines are the
/// packagers — use `find_kind` for the source kind).
pub(crate) fn find_method<'a>(entries: &'a [MSource], engine: &str) -> Option<(&'a MSource, &'a MMethod)> {
    for s in entries {
        for m in &s.methods {
            if m.ok && m.engine == engine && m.stream_rel.is_some() {
                return Some((s, m));
            }
        }
    }
    None
}

/// First source entry of `kind` with at least one successful method (keel/3).
pub(crate) fn find_kind<'a>(entries: &'a [MSource], kind: &str) -> Option<&'a MSource> {
    entries
        .iter()
        .find(|s| s.kind == kind && s.methods.iter().any(|m| m.ok))
}

/// Capture dir (day-dir relative) recorded on any successful method's extras.
pub(crate) fn capture_rel_of(s: &MSource) -> Option<String> {
    s.methods
        .iter()
        .find(|m| m.ok)
        .and_then(|m| m.extra.get("capture_rel").cloned())
}

/// (engine, artifact-rel) of the first successful packaged method.
pub(crate) fn first_ok_artifact(s: &MSource) -> Option<(String, String)> {
    s.methods
        .iter()
        .find(|m| m.ok && m.stream_rel.is_some())
        .map(|m| (m.engine.clone(), m.stream_rel.clone().unwrap()))
}

/// (engine, artifact-rel) of the first successful method whose engine is in
/// `engines` — checked in *priority order*, so `[squashfs, tar]` in the
/// manifest still yields tar when both succeeded.
pub(crate) fn pick_artifact(s: &MSource, engines: &[&str]) -> Option<(String, String)> {
    for e in engines {
        if let Some(m) = s
            .methods
            .iter()
            .find(|m| m.ok && m.stream_rel.is_some() && m.engine == *e)
        {
            return Some((m.engine.clone(), m.stream_rel.clone().unwrap()));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn esp_src(source: &str, category: &str, name: &str, fstype: Option<&str>) -> MSource {
        MSource {
            name: name.into(),
            source: source.into(),
            category: category.into(),
            kind: "tree".into(),
            fs: fstype.map(|f| MFsIdentity {
                fstype: f.into(),
                uuid: "u".into(),
                label: None,
                members: vec![],
                data_raid: None,
                meta_raid: None,
            }),
            subvol: None,
            methods: vec![],
        }
    }

    /// Field 2026-12-23: ESP placement must not hinge on the live path
    /// alone — an unresolved offline identity (placeholder `/`) still has
    /// to be recognized as the ESP.
    #[test]
    fn is_esp_source_covers_resolved_and_unresolved_shapes() {
        // Resolved: /boot/efi (conventional) — always the ESP.
        assert!(is_esp_source(&esp_src("/boot/efi", "boot", "efi", Some("vfat"))));
        assert!(is_esp_source(&esp_src("/boot/efi/", "boot", "efi", None)));
        // Resolved: the ESP mounted at /boot itself (lab-pc shape).
        assert!(is_esp_source(&esp_src("/boot", "boot", "boot", Some("vfat"))));
        // Unresolved placeholder `/`: category boot + seed name esp.
        assert!(is_esp_source(&esp_src("/", "boot", "esp", None)));
        // Unresolved placeholder `/`: vfat filesystem identity alone.
        assert!(is_esp_source(&esp_src("/", "boot", "renamed", Some("vfat"))));
        // NOT the ESP: os root, extra trees, a /boot dir without fs id,
        // a non-vfat /boot partition.
        assert!(!is_esp_source(&esp_src("/", "os", "rootfs", Some("btrfs"))));
        assert!(!is_esp_source(&esp_src("/home", "home", "home", None)));
        assert!(!is_esp_source(&esp_src("/boot", "extra", "bootdir", None)));
        assert!(!is_esp_source(&esp_src("/boot", "boot", "boot", Some("ext4"))));
        // category gate: an `esp`-named entry OUTSIDE category boot is not
        // the ESP (a user data dir named esp must never get ESP treatment).
        assert!(!is_esp_source(&esp_src("/srv/esp", "extra", "esp", None)));
    }

    #[test]
    fn find_method_picks_first_ok_with_artifact() {
        let m = MSource {
            name: "x".into(),
            source: "/".into(),
            category: "os".into(),
            kind: "tree".into(),
            fs: None,
            subvol: None,
            methods: vec![
                MMethod { engine: "tar".into(), ok: false, stream_rel: None, ..Default::default() },
                MMethod { engine: "btrfs-send".into(), ok: true, stream_rel: Some("os/rootfs.zst".into()), ..Default::default() },
            ],
        };
        let entries = vec![m];
        assert!(find_method(&entries, "tar").is_none());
        let (_, m2) = find_method(&entries, "btrfs-send").unwrap();
        assert_eq!(m2.stream_rel.as_deref(), Some("os/rootfs.zst"));
    }

    #[test]
    fn first_ok_artifact_skips_plain() {
        // `plain` methods have no artifact — restore must use the capture
        // dir (or refuse cleanly), never look for a stream.
        let s = MSource {
            name: "creds".into(),
            source: "creds".into(),
            category: "extra".into(),
            kind: "creds".into(),
            fs: None,
            subvol: None,
            methods: vec![MMethod {
                engine: "plain".into(),
                ok: true,
                stream_rel: None,
                extra: std::collections::BTreeMap::from([("capture_rel".into(), "extra/creds".into())]),
                ..Default::default()
            }],
        };
        assert!(first_ok_artifact(&s).is_none(), "plain has no artifact");
        assert_eq!(capture_rel_of(&s).as_deref(), Some("extra/creds"));
    }

    // ---- plan_aux (step 7): aux-source placement -------------------------
}
