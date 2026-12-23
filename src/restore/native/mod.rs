//! Native restore (P8): the day-dir read model, the per-source restore
//! plan, and the executor — built on the existing `restore::model` manifest
//! reader.
//!
//! `load_day` reads the manifest, resolves every method's payload against
//! the day dir, and `preferred_method` picks the default method per source
//! (generator priority order). `dryrun` renders what *would* run; `exec`
//! runs it — all five engines (tar/plain/squashfs since 8b, btrfs receive
//! + subvol rename since 8c, borg extract since 8d) are native now; the
//! restore TUI lands in 8e.

use std::path::{Path, PathBuf};
use anyhow::{Context, Result};

use super::model::{is_esp_source, MManifest, MMethod, MSource};

pub(crate) mod dryrun;
pub(crate) mod exec;
pub(crate) mod provision;
pub(crate) mod provision_boot;
pub(crate) mod provision_content;
pub(crate) mod provision_nvram;

/// Engine preference for the default method pick: the generator's order
/// (btrfs-send > squashfs > tar, see `gen::collect`) extended with borg
/// (offsite by design — needs repo + passphrase) and plain (capture-dir
/// copy, the only method for kind sources like creds) as last resorts.
pub(crate) const ENGINE_ORDER: [&str; 5] = ["btrfs-send", "squashfs", "tar", "borg", "plain"];

/// Engines whose native execution lands in a later P8 increment — the
/// dry-run marks them, the executor reports them as deferred (with this
/// pointer) instead of running or silently falling back to another engine.
/// Empty since 8d (borg was the last) — the machinery stays for future
/// engines; nothing is deferred anymore.
pub(crate) const DEFERRED_ENGINES: [(&str, &str); 0] = [];

/// Source kinds whose content is bare-metal disk layout — recreating the
/// GPT/partitions is RESTORE.sh's job and a P8 non-goal, so native restore
/// has nothing to do for them.
const BARE_METAL_KINDS: [&str; 2] = ["gpt", "efi"];

/// keel/2 legacy engine names for the same bare-metal items (keel/2
/// manifests carry no `kind:`, the engine name is the only signal).
const BARE_METAL_ENGINES: [&str; 2] = ["gpt", "efi-nvram"];

/// One restorable method within a source, with its payload resolved
/// against the day dir.
#[derive(Debug, PartialEq, Clone)]
pub(crate) struct NativeMethod {
    pub(crate) engine: String,
    pub(crate) ok: bool,
    /// Absolute payload path: the stream/pack file for packaged engines,
    /// the capture dir for plain methods. None for borg (the repo is the
    /// payload) and for methods that carry neither.
    pub(crate) payload: Option<PathBuf>,
    /// Payload — or the borg repo — exists on disk right now. A method
    /// whose payload was pruned cannot be restored.
    pub(crate) payload_present: bool,
    /// borg only: repo holding the archive.
    pub(crate) repo: Option<String>,
    /// borg only: archive name inside the repo.
    pub(crate) archive: Option<String>,
    /// borg only: the manifest's recorded snapshot path — the archive
    /// stores the FULL capture path, so its component count is the
    /// `--strip-components` value for the extract (field bug 2026-12-18).
    pub(crate) snapshot: Option<String>,
    /// Manifest error text when `ok` is false.
    pub(crate) error: Option<String>,
    /// Raw bytes the method captured (manifest `raw_bytes`) — the executor
    /// uses it as the finite progress-bar total for tar extraction.
    pub(crate) raw_bytes: Option<u64>,
}

impl NativeMethod {
    /// Can a native restore use this method right now?
    pub(crate) fn restorable(&self) -> bool {
        self.ok && self.payload_present
    }
}

/// One captured source with its native-restore options.
#[derive(Debug, Clone)]
pub(crate) struct NativeSource {
    pub(crate) name: String,
    /// The captured path from the manifest (`/home`, `creds`, …) — the
    /// default restore target.
    pub(crate) captured: String,
    pub(crate) category: String,
    /// keel/3 kind (`tree`, `creds`, …); "" for keel/2 manifests.
    pub(crate) kind: String,
    /// btrfs subvolume relative to the FS top (btrfs-send rename target).
    pub(crate) subvol: Option<String>,
    pub(crate) methods: Vec<NativeMethod>,
    /// Bare-metal item (gpt/efi): RESTORE.sh territory, nothing native.
    pub(crate) bare_metal: bool,
    /// True for the ESP source (captured `/boot/efi`): vfat cannot hold
    /// xattrs (the policy's genfscon synthesizes dosfs_t), so its tar
    /// extract keeps the defaults. Computed at LOAD time from the captured
    /// path — stage (d) rewrites `captured` into mount paths, so an
    /// on-the-fly comparison would lose the flag (field bug class:
    /// --xattrs-include='*' on vfat spams a per-file ENOTSUP warning).
    pub(crate) esp: bool,
}

impl NativeSource {
    /// The method a native restore would use by default: the first
    /// ok + present engine in `ENGINE_ORDER`; falls back to the first
    /// ok + present method in manifest order (unknown engines).
    pub(crate) fn preferred_method(&self) -> Option<&NativeMethod> {
        for e in ENGINE_ORDER {
            if let Some(m) = self.methods.iter().find(|m| m.engine == e && m.restorable()) {
                return Some(m);
            }
        }
        self.methods.iter().find(|m| m.restorable())
    }

    /// Native restore has work to do here (not bare-metal, and at least
    /// one restorable method).
    pub(crate) fn restorable(&self) -> bool {
        !self.bare_metal && self.preferred_method().is_some()
    }
}

/// One backup day, read for native restore.
#[derive(Debug, Clone)]
pub(crate) struct NativeDay {
    pub(crate) day_dir: PathBuf,
    pub(crate) host: String,
    pub(crate) completed_utc: String,
    pub(crate) complete: bool,
    pub(crate) sources: Vec<NativeSource>,
}

/// Read + resolve one backup day for native restore. No profile needed —
/// the manifest is the input, same as the script generator.
pub(crate) fn load_day(day_dir: &Path) -> Result<NativeDay> {
    let manifest_path = day_dir.join("manifest.yaml");
    let text = std::fs::read_to_string(&manifest_path)
        .with_context(|| format!("reading {}", manifest_path.display()))?;
    let mut m: MManifest = serde_yaml::from_str(&text)
        .context("parsing manifest.yaml (not a keel day dir?)")?;
    // clean_repo: old manifests may carry a trailing-slash repo path (the
    // 2026-12-18 field-test bug) — normalize so borg never sees `repo/`.
    for s in &mut m.entries {
        for meth in &mut s.methods {
            if let Some(r) = &meth.repo {
                let c = crate::manifest::clean_repo(r);
                meth.repo = Some(c);
            }
        }
    }
    let sources = m.entries.iter().map(|s| load_source(day_dir, s)).collect();
    Ok(NativeDay {
        day_dir: day_dir.to_path_buf(),
        host: m.host,
        completed_utc: m.completed_utc,
        complete: m.complete,
        sources,
    })
}

fn load_source(day_dir: &Path, s: &MSource) -> NativeSource {
    // keel/3: the kind says it. keel/2: no kind — every method engine is
    // a bare-metal engine name (gpt / efi-nvram) and nothing else.
    let bare_metal = BARE_METAL_KINDS.contains(&s.kind.as_str())
        || (s.kind.is_empty()
            && !s.methods.is_empty()
            && s.methods.iter().all(|m| BARE_METAL_ENGINES.contains(&m.engine.as_str())));
    let methods = s.methods.iter().map(|m| load_method(day_dir, m)).collect();
    NativeSource {
        name: s.name.clone(),
        captured: s.source.clone(),
        category: s.category.clone(),
        kind: s.kind.clone(),
        subvol: s.subvol.clone(),
        methods,
        bare_metal,
        // is_esp_source (not a bare /boot/efi string match): an offline
        // capture with an unresolved ESP identity (placeholder `source: /`,
        // field 2026-12-23) must still get the vfat-safe extract.
        esp: is_esp_source(s),
    }
}

/// Resolve a captured borg repo path against the day's ACTUAL location.
///
/// The manifest stores the ABSOLUTE repo path from backup time (e.g.
/// `/mnt/backup/borg-test`). On a live image the backup disk is mounted
/// somewhere else (e.g. `/run/media/liveuser/<disk>`), so that absolute
/// path no longer exists — yet the repo is still a direct child of the
/// backup root, and the day dir lives under that same root. So: when the
/// captured path is gone, walk up from the day dir and take the nearest
/// ancestor that holds a directory with the repo's basename. This mirrors
/// the restore script's `keel_borg_find_repo` (basename under a mountpoint)
/// but anchored to the exact disk the day was found on — no global mount
/// scan needed. If the captured path still exists (the normal case) or no
/// ancestor matches, the captured path is returned unchanged.
fn resolve_repo_path(day_dir: &Path, repo: &str) -> String {
    let cap = Path::new(repo);
    if cap.exists() {
        return repo.to_string();
    }
    let Some(base) = cap.file_name().map(|f| f.to_string_lossy().to_string()) else {
        return repo.to_string();
    };
    if base.is_empty() || base == "." || base == ".." {
        return repo.to_string();
    }
    let start = day_dir.canonicalize().unwrap_or_else(|_| day_dir.to_path_buf());
    let mut cur = start.parent();
    while let Some(a) = cur {
        let cand = a.join(&base);
        if cand.is_dir() {
            return cand.to_string_lossy().to_string();
        }
        cur = a.parent();
    }
    repo.to_string()
}

fn load_method(day_dir: &Path, m: &MMethod) -> NativeMethod {
    // Payload resolution: the stream/pack file when the method has one,
    // the borg repo when it's a borg method, else the capture dir from
    // the method extras (plain methods).
    let (payload, repo) = if let Some(rel) = &m.stream_rel {
        (Some(day_dir.join(rel)), None)
    } else if m.engine == "borg" {
        // Kyo 2026-12-21 (live-USB field test): the manifest stores the
        // ABSOLUTE repo path from backup time (`/mnt/backup/borg-test`).
        // On a live image the backup disk is mounted elsewhere
        // (`/run/media/liveuser/<disk>`), so that path is gone and every
        // borg method would read as "payload missing (pruned?)". Resolve
        // it against the day's ACTUAL location instead (see the helper).
        match &m.repo {
            Some(r) => (None, Some(resolve_repo_path(day_dir, r))),
            None => (None, None),
        }
    } else if let Some(rel) = m.extra.get("capture_rel") {
        (Some(day_dir.join(rel)), None)
    } else {
        (None, None)
    };
    let payload_present = match (&payload, &repo) {
        (Some(p), _) => p.exists(),
        (None, Some(r)) => Path::new(r).exists(),
        (None, None) => false,
    };
    NativeMethod {
        engine: m.engine.clone(),
        ok: m.ok,
        payload,
        payload_present,
        repo,
        archive: m.archive.clone(),
        snapshot: m.snapshot.clone(),
        error: m.error.clone(),
        raw_bytes: m.raw_bytes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Minimal keel/3-shaped manifest; the native model only needs the
    /// manifest (no gpt sidecar — that's the script generator's world).
    fn write_day(tag: &str, manifest: &str, files: &[&str]) -> PathBuf {
        let day = std::env::temp_dir().join(format!("keel-native-test-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&day);
        std::fs::create_dir_all(&day).unwrap();
        std::fs::write(day.join("manifest.yaml"), manifest).unwrap();
        for f in files {
            let p = day.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, b"x").unwrap();
        }
        day
    }

    const K3_MANIFEST: &str = "\
host: testbox
completed_utc: 2026-12-14T22:00:00Z
complete: true
entries:
- name: root
  source: /
  category: os
  kind: tree
  subvol: root
  methods:
  - engine: tar
    ok: true
    stream_rel: os/rootfs.tar.zst
    snapshot: /
  - engine: btrfs-send
    ok: true
    stream_rel: os/rootfs.zst
    snapshot: /
  - engine: borg
    ok: false
    error: repo unreachable
    snapshot: /
- name: home
  source: /home
  category: home
  kind: tree
  methods:
  - engine: tar
    ok: true
    stream_rel: home/home.tar.zst
    snapshot: /home
- name: creds
  source: creds
  category: extra
  kind: creds
  methods:
  - engine: plain
    ok: true
    stream_rel: null
    extra:
      capture_rel: extra/creds
    snapshot: creds
- name: gpt
  source: /dev/nvme0n1
  category: os
  kind: gpt
  methods:
  - engine: plain
    ok: true
    stream_rel: null
    extra:
      capture_rel: boot/gpt-test
";

    #[test]
    fn load_day_reads_keel3_manifest() {
        let day = write_day(
            "k3",
            K3_MANIFEST,
            &["os/rootfs.tar.zst", "os/rootfs.zst", "home/home.tar.zst", "extra/creds/shadow", "boot/gpt-test/gpt.txt"],
        );
        let d = load_day(&day).unwrap();
        assert_eq!(d.host, "testbox");
        assert!(d.complete);
        assert_eq!(d.sources.len(), 4);

        let root = &d.sources[0];
        assert_eq!(root.name, "root");
        assert_eq!(root.captured, "/");
        assert_eq!(root.subvol.as_deref(), Some("root"));
        assert!(!root.bare_metal);
        assert_eq!(root.methods.len(), 3);
        // payload resolved against the day dir + presence checked
        let tar = &root.methods[0];
        assert_eq!(tar.engine, "tar");
        assert_eq!(tar.payload.as_deref(), Some(day.join("os/rootfs.tar.zst").as_path()));
        assert!(tar.payload_present);
        let borg = &root.methods[2];
        assert!(!borg.ok);
        assert_eq!(borg.error.as_deref(), Some("repo unreachable"));

        // plain method: payload = capture dir
        let creds = &d.sources[2];
        let plain = &creds.methods[0];
        assert_eq!(plain.engine, "plain");
        assert_eq!(plain.payload.as_deref(), Some(day.join("extra/creds").as_path()));
        assert!(plain.payload_present);

        // gpt kind = bare metal
        assert!(d.sources[3].bare_metal);
        std::fs::remove_dir_all(&day).ok();
    }

    /// Kyo 2026-12-21 (live-USB field test): the manifest's borg repo is
    /// an ABSOLUTE backup-time path (`/mnt/backup/borg-test`); on a live
    /// image the disk is mounted elsewhere. The repo must resolve against
    /// the day's actual location (nearest ancestor holding `<basename>`),
    /// not read as "payload missing".
    #[test]
    fn borg_repo_resolves_against_the_days_actual_location() {
        let root = std::env::temp_dir().join(format!("keel-nativeresolve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        // <root>/borg-test  = the repo (direct child of the backup root)
        // <root>/backups/<date>/<host>/ = the day dir (under the same root)
        let repo = root.join("borg-test");
        std::fs::create_dir_all(&repo).unwrap();
        let day = root.join("backups/2026-12-20/lab-pc");
        std::fs::create_dir_all(&day).unwrap();
        std::fs::write(
            day.join("manifest.yaml"),
            "host: lab-pc\ncompleted_utc: 2026-12-20T22:00:00Z\ncomplete: true\nentries:\n- name: home\n  source: /home\n  category: home\n  kind: tree\n  methods:\n  - engine: borg\n    ok: true\n    archive: home-2026-12-20\n    repo: /mnt/backup/borg-test\n    snapshot: /home\n",
        ).unwrap();

        let d = load_day(&day).unwrap();
        let m = &d.sources[0].methods[0];
        // The captured /mnt/backup/borg-test does not exist here; the repo
        // resolves to <root>/borg-test instead → payload present.
        let expected = repo.canonicalize().unwrap().to_string_lossy().into_owned();
        assert_eq!(m.repo.as_deref(), Some(expected.as_str()), "got {:?}", m.repo);
        assert!(m.payload_present, "resolved repo must count as present");
        assert!(m.restorable());

        // Captured path exists → used unchanged (no resolution needed).
        assert_eq!(resolve_repo_path(&day, &repo.to_string_lossy()), repo.to_string_lossy());
        // Nothing anywhere matches → captured path returned, not present.
        assert_eq!(resolve_repo_path(&day, "/nonexistent/zzz-nope"), "/nonexistent/zzz-nope");

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn preferred_method_follows_engine_order() {
        let day = write_day(
            "prio",
            K3_MANIFEST,
            &["os/rootfs.tar.zst", "os/rootfs.zst", "home/home.tar.zst", "extra/creds/shadow", "boot/gpt-test/gpt.txt"],
        );
        let d = load_day(&day).unwrap();
        // root has tar + btrfs-send both ok: btrfs-send wins despite being
        // second in the manifest (generator priority order).
        let root = d.sources[0].preferred_method().unwrap();
        assert_eq!(root.engine, "btrfs-send");
        // home only has tar
        assert_eq!(d.sources[1].preferred_method().unwrap().engine, "tar");
        // creds only has plain
        assert_eq!(d.sources[2].preferred_method().unwrap().engine, "plain");
        std::fs::remove_dir_all(&day).ok();
    }

    #[test]
    fn preferred_skips_failed_and_missing_payloads() {
        let day = write_day("miss", K3_MANIFEST, &["home/home.tar.zst"]);
        // os/rootfs.* files absent: btrfs-send + tar both missing payload;
        // borg failed anyway → root has no restorable method.
        let d = load_day(&day).unwrap();
        assert!(d.sources[0].preferred_method().is_none());
        assert!(!d.sources[0].restorable());
        // home untouched → still restorable via tar
        assert!(d.sources[1].restorable());
        std::fs::remove_dir_all(&day).ok();
    }

    #[test]
    fn borg_method_picks_up_repo_and_archive() {
        let repo = std::env::temp_dir().join(format!("keel-native-borgrepo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo);
        std::fs::create_dir_all(&repo).unwrap();
        let manifest = format!(
            "\
host: testbox
completed_utc: 2026-12-14T22:00:00Z
complete: true
entries:
- name: home
  source: /home
  category: home
  kind: tree
  methods:
  - engine: borg
    ok: true
    stream_rel: null
    archive: home-2026-12-14
    repo: {repo}
    snapshot: /home
",
            repo = repo.display()
        );
        let day = write_day("borg", &manifest, &[]);
        let d = load_day(&day).unwrap();
        let m = &d.sources[0].methods[0];
        assert_eq!(m.engine, "borg");
        assert!(m.restorable(), "repo exists → borg restorable");
        assert_eq!(m.archive.as_deref(), Some("home-2026-12-14"));
        // preferred: borg is the only method → picked
        assert_eq!(d.sources[0].preferred_method().unwrap().engine, "borg");
        std::fs::remove_dir_all(&day).ok();
        std::fs::remove_dir_all(&repo).ok();
    }

    #[test]
    fn keel2_legacy_manifest_loads_with_engine_names() {
        // keel/2: no `kind:` anywhere; engines are the legacy names.
        let manifest = "\
host: oldbox
completed_utc: 2026-06-01T10:00:00Z
complete: true
entries:
- name: rootfs
  source: /
  category: os
  methods:
  - engine: tar
    ok: true
    stream_rel: rootfs.tar.zst
- name: nvram
  source: efi
  category: os
  methods:
  - engine: efi-nvram
    ok: true
    stream_rel: efi-nvram.txt
- name: gpt-old
  source: /dev/sda
  category: os
  methods:
  - engine: gpt
    ok: true
    stream_rel: gpt.txt
";
        let day = write_day("k2", manifest, &["rootfs.tar.zst", "efi-nvram.txt", "gpt.txt"]);
        let d = load_day(&day).unwrap();
        assert_eq!(d.host, "oldbox");
        // tree-ish source without kind: restorable via tar
        assert!(!d.sources[0].bare_metal);
        assert!(d.sources[0].restorable());
        // legacy bare-metal engine names → bare_metal even without kind
        assert!(d.sources[1].bare_metal);
        assert!(d.sources[2].bare_metal);
        std::fs::remove_dir_all(&day).ok();
    }

    #[test]
    fn load_day_rejects_non_day_dir() {
        let dir = std::env::temp_dir().join(format!("keel-native-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(load_day(&dir).is_err(), "no manifest.yaml → error");
        std::fs::remove_dir_all(&dir).ok();
    }
}