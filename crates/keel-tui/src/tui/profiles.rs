//! Profile lifecycle: suggested-destination seeding, the picker
//! stamp, the switcher, new-profile creation and name validation.

use std::path::PathBuf;
use anyhow::Result;
use keel_core::detect;
use keel_core::plan;
use keel_core::profile::{self, DestinationCandidate};
use keel_core::suggest;
use crate::tui::profile_save::sync_new_profile_name;
use crate::tui::state::{Pick, State, Switch};

/// Short human description of a destination candidate (status messages).
pub(crate) fn cand_desc(c: &DestinationCandidate) -> String {
    match c {
        DestinationCandidate::Uuid { uuid } => format!("uuid {uuid}"),
        DestinationCandidate::Path { path } => format!("path {}", path.display()),
        DestinationCandidate::Device { device } => format!("device {}", device.display()),
        DestinationCandidate::Label { label } => format!("label {label}"),
    }
}

/// Stamp the picker selection into the loaded profile (#5b): the
/// chosen candidate REPLACES the candidate list (the picker is "this is my
/// backup destination") and the plan is rebuilt so the plan tab + run see
/// it. The change is **not** written to disk — Kyo (2026-12-13): picking a
/// destination should not auto-save. `profile_dirty` is set, the status bar
/// shows UNSAVED, and the user commits with `s`; the quit guard refuses to
/// discard unsaved changes silently.
pub(crate) fn picker_stamp(st: &mut State) {
    let Some(pick) = st.picker.as_ref() else { return };
    let dev = &pick.devices[pick.sel.min(pick.devices.len().saturating_sub(1))];
    let cand = match detect::candidate_for(dev, &pick.devices) {
        Some(c) => c,
        None => {
            st.msg = if dev.is_disk {
                format!(
                    "{}: partitioned, but no partition carries a fs UUID — \
                     pick a partition with a filesystem, or format the disk first",
                    dev.name
                )
            } else {
                format!(
                    "{} carries no filesystem UUID — nothing stable to stamp (pick another device)",
                    dev.name
                )
            };
            return;
        }
    };
    // Where the chosen device is mounted right now (desktop auto-mounts
    // show up here) — reported in the stamp message so the plan's mount
    // point doesn't look disconnected from reality (Kyo, 2026-12-13).
    let mounted_now = dev.mounted_at.clone();
    let Some((pp, prof)) = st.profile.as_mut() else {
        st.msg = "no profile loaded — nothing to stamp".into();
        return;
    };
    prof.destination.candidates = vec![cand.clone()];
    st.profile_dirty = true;
    st.profile_edited = true;
    st.touched.insert("destination");
    match plan::build_plan(pp, prof) {
        Ok(p) => st.plan = Some(p),
        Err(e) => {
            // Don't leave a stale plan on screen — the profile changed, so
            // the old plan no longer describes it.
            st.plan = None;
            st.plan_err = Some(format!("{e:#}"));
        }
    }
    st.picker = None;
    // NOT saved here — the stamp only touches the in-memory profile and sets
    // profile_dirty. The user commits with `s` (save_profile); the quit guard
    // protects the change until then.
    let note = mounted_now
        .map(|m| format!(" (device currently mounted at {m})"))
        .unwrap_or_default();
    st.msg = format!(
        "destination -> {}{note}  ·  UNSAVED — press s to save",
        cand_desc(&cand)
    );
}

/// Onboarding (#14): seed a starting profile from this host's detection —
/// the exact `keel suggest` code path the CLI uses, so what lands here is
/// what `keel suggest` prints. In-memory only: the profile is marked dirty
/// and the quit guard protects it; nothing touches disk until `s`. Refuses
/// to clobber an already-loaded profile (delete/reload first).
pub(crate) fn seed_suggested(st: &mut State) {
    seed_suggested_into(st, profile::default_path());
}

/// Generate + parse + plan a suggested profile and load it into `st`,
/// targeting `pp`. Marks the profile dirty (nothing on disk until `s`) and
/// points `active_ref` at `pp`, so save, reload and the elevated run all
/// key off the SAME file (#18). The Err string is the user-facing message.
/// Shared by `o` (seed) and `n` (new named profile).
pub(crate) fn load_suggested_into(st: &mut State, pp: PathBuf) -> Result<(), String> {
    load_suggested_with(st, pp, None)
}

fn load_suggested_with(
    st: &mut State,
    pp: PathBuf,
    offline: Option<&suggest::OfflineSeed>,
) -> Result<(), String> {
    let sug = suggest::generate_with(None, offline).map_err(|e| format!("onboarding failed: {e:#}"))?;
    let prof: profile::Profile = serde_yaml::from_str(&sug.yaml)
        .map_err(|e| format!("suggested profile failed to parse: {e}"))?;
    match plan::build_plan(&pp, &prof) {
        Ok(p) => st.plan = Some(p),
        Err(e) => st.plan_err = Some(format!("{e:#}")),
    }
    st.profile = Some((pp.clone(), prof));
    st.profile_err = None;
    st.seeded = Some(sug.yaml);
    // Fresh profile: any name set in the editor belonged to the profile
    // being replaced (name-sync, Kyo 2026-12-14).
    st.name_set_in_editor = false;
    st.profile_dirty = true; // seeded — not on disk until saved
    st.active_ref = Some(pp.to_string_lossy().into_owned());
    // Onboarding stamps a destination next, so the seeded profile's save is
    // targeted from the start (the destination node is replaced, everything
    // else — comments included — survives byte-for-byte).
    st.touched.insert("destination");
    Ok(())
}

/// [`seed_suggested`] against an explicit target path — the seam tests use
/// to seed into a temp dir instead of the real `~/.config/keel/profile.yaml`.
pub(crate) fn seed_suggested_into(st: &mut State, pp: PathBuf) {
    if st.profile.is_some() {
        st.msg = "a profile is already loaded — nothing to seed (r reloads)".into();
        return;
    }
    match load_suggested_into(st, pp.clone()) {
        Err(e) => st.msg = e,
        Ok(()) => {
            // Never on disk yet — `s` will ask for a name under profiles/
            // instead of silently creating the default profile.yaml (Kyo,
            // 2026-12-14).
            st.needs_name = true;
            st.msg = "seeded a starting profile from detection (unsaved) — [d] pick a destination, [s] asks for a name and saves".into();
        }
    }
}

/// Open the destination picker: enumerate block devices root-free.
pub(crate) fn open_picker(st: &mut State) {
    let devs = detect::block_devices();
    if devs.is_empty() {
        st.msg = "no block devices visible (/sys/block unreadable — container?)".into();
        return;
    }
    st.picker = Some(Pick { devices: devs, sel: 0, scroll: 0 });
}

/// Open the profile switcher (#18): list the available profiles (default +
/// named) with the cursor on the currently loaded one. The loaded profile is
/// always included, even when it lives outside the standard config dirs (the
/// TUI launched with `--profile /path/to.yaml`).
pub(crate) fn open_switcher(st: &mut State) {
    let mut entries = profile::list_available();
    if let Some((pp, _)) = &st.profile {
        if !entries.iter().any(|e| &e.path == pp) {
            let name = pp
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| pp.display().to_string());
            entries.insert(
                0,
                profile::ProfileEntry {
                    name,
                    path: pp.clone(),
                    is_default: false,
                },
            );
        }
    }
    if entries.is_empty() {
        st.msg = "no profiles to switch to — seed one with `o` first".into();
        return;
    }
    let sel = st
        .profile
        .as_ref()
        .and_then(|(pp, _)| entries.iter().position(|e| &e.path == pp))
        .unwrap_or(0);
    st.switcher = Some(Switch {
        entries,
        sel,
        scroll: 0,
    });
}

/// Load the profile the switcher points at (#18). Refuses while the current
/// profile has unsaved changes — those edits belong to the profile you're
/// leaving, so save (`s`) or discard (`r`) first (same philosophy as the
/// elevate/quit guards). Switching is just "set active_ref + reload": the
/// reloaded profile becomes the save target, and the elevated run passes this
/// profile to the sudo'd child.
pub(crate) fn switch_to_profile(st: &mut State) {
    let Some(sw) = st.switcher.as_ref() else { return };
    if st.profile_dirty {
        st.msg = "save (s) or discard (r) before switching — unsaved changes belong to the current profile".into();
        return;
    }
    let entry = &sw.entries[sw.sel.min(sw.entries.len().saturating_sub(1))];
    let new_ref = entry.path.to_string_lossy().into_owned();
    let name = entry.name.clone();
    let path = entry.path.clone();
    st.switcher = None;
    st.active_ref = Some(new_ref);
    st.reload();
    st.msg = format!("switched to profile `{name}` -> {}", path.display());
}

/// Validate a typed profile name (#18): trim, then require a non-empty
/// single path component — ASCII letters, digits, `-` `_` `.` only, and no
/// `..` anywhere (a name must never escape the profiles/ dir). Returns the
/// trimmed name.
pub(crate) fn valid_profile_name(name: &str) -> Result<String, String> {
    let t = name.trim();
    if t.is_empty() {
        return Err("profile name must not be empty".into());
    }
    if t == "." || t.contains("..") {
        return Err("profile name must not be `.` or contain `..`".into());
    }
    if !t
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(
            "profile name: ASCII letters, digits and - _ . only — no spaces, paths or unicode".into(),
        );
    }
    Ok(t.to_string())
}

/// Create a new named profile (#18): seed a detection profile under `name`
/// and make it the session's profile. Refuses to clobber an existing file,
/// and refuses while the current profile is dirty (unsaved edits belong to
/// the profile you're leaving — save `s` / discard `r` first, same
/// philosophy as the switch/elevate/quit guards). The name prompt stays
/// open on every refusal so the user can fix the name; on success it
/// closes, `active_ref` points at the new file, and nothing touches disk
/// until `s`.
pub(crate) fn create_profile_named(st: &mut State, name: &str, target: PathBuf) {
    if target.exists() {
        st.msg = format!(
            "`{}` already exists — pick another name, or switch to it with p",
            target.display()
        );
        return;
    }
    if st.profile_dirty {
        st.msg = "save (s) or discard (r) before creating a new profile — unsaved changes belong to the current one".into();
        return;
    }
    match load_suggested_into(st, target.clone()) {
        Err(e) => st.msg = e,
        Ok(()) => {
            st.name_prompt = None;
            // The name was given up front — `s` saves straight through,
            // no second ask (Kyo, 2026-12-14).
            st.needs_name = false;
            // The typed name IS the profile's name (sync rule of Kyo
            // 2026-12-14; the dirty-guard above makes an editor-set name
            // impossible here, the helper checks anyway).
            sync_new_profile_name(st, &name);
            st.msg = format!(
                "new profile `{name}` seeded from detection (unsaved) — [s] saves to {}",
                target.display()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::profile_save::save_profile;
    use crate::tui::state::{NamePrompt, NamePurpose, Pick, State, Switch};

    /// Headless repro of the #5b flow Kyo reported broken: stamp a picked
    /// device, check the plan reflects it, verify NOTHING hit disk yet
    /// (Kyo, 2026-12-13: picking must not auto-save), then `s` commits it.
    #[test]
    fn picker_stamp_updates_plan_and_marks_dirty_without_saving() {
        let dir = std::env::temp_dir().join(format!("keel-tui-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pp = dir.join("profile.yaml");
        std::fs::write(
            &pp,
            r#"
name: tui-repro
destination:
  candidates:
    - kind: uuid
      uuid: OLD-DEST-UUID
  mount_point: /mnt/backup
sources:
  - path: /
    name: rootfs
"#,
        )
        .unwrap();

        let mut st = State::new(Some(pp.display().to_string()));
        assert!(st.profile.is_some(), "profile must load: {:?}", st.profile_err);
        assert!(st.plan.is_some(), "plan must build: {:?}", st.plan_err);
        assert!(st.plan.as_ref().unwrap().destination.contains("OLD-DEST-UUID"));

        // Inject a picker with one fake partition carrying a new fs UUID.
        st.picker = Some(Pick {
            devices: vec![detect::BlockDev {
                name: "sde1".into(),
                disk: "sde".into(),
                size: 1 << 40,
                model: None,
                removable: true,
                is_disk: false,
                fs_uuid: Some("NEW-DEST-UUID".into()),
                fs_label: None,
                mounted_at: None,
                dm_holder: false,
            }],
            sel: 0,
            scroll: 0,
        });

        picker_stamp(&mut st);

        // 1) the in-memory profile must carry the new candidate
        let prof = st.profile.as_ref().unwrap().1.clone();
        assert_eq!(
            prof.destination.candidates,
            vec![DestinationCandidate::Uuid { uuid: "NEW-DEST-UUID".into() }],
            "stamp must replace destination.candidates"
        );
        assert!(st.picker.is_none(), "stamp closes the picker");

        // 2) the plan must reflect the new destination
        let plan = st.plan.as_ref().expect("plan must still build after stamp");
        assert!(
            plan.destination.contains("NEW-DEST-UUID"),
            "plan destination must show the new candidate, got: {}",
            plan.destination
        );
        assert!(!plan.destination.contains("OLD-DEST-UUID"));

        // 3) the stamp must NOT have touched disk — file still has the old
        //    candidate, dirty is set, and the message says so.
        assert!(st.profile_dirty, "stamp must leave the profile dirty until `s`");
        let text = std::fs::read_to_string(&pp).unwrap();
        let reloaded: profile::Profile = serde_yaml::from_str(&text).unwrap();
        assert_eq!(
            reloaded.destination.candidates,
            vec![DestinationCandidate::Uuid { uuid: "OLD-DEST-UUID".into() }],
            "stamp must not auto-save; file must still carry the old candidate, got:\n{text}"
        );
        assert!(st.msg.contains("UNSAVED"), "stamp msg must say it is unsaved, got: {}", st.msg);
        assert!(st.msg.contains("press s to save"), "stamp msg must point at `s`, got: {}", st.msg);

        // 4) `s` commits the change to disk
        save_profile(&mut st);
        assert!(!st.profile_dirty, "successful save clears the dirty flag");
        let text = std::fs::read_to_string(&pp).unwrap();
        let reloaded: profile::Profile = serde_yaml::from_str(&text).unwrap();
        assert_eq!(
            reloaded.destination.candidates,
            vec![DestinationCandidate::Uuid { uuid: "NEW-DEST-UUID".into() }],
            "save must persist the stamped candidate, got:\n{text}"
        );

        // 5) an explicit `s` afterwards is a harmless no-op
        save_profile(&mut st);
        assert!(st.msg.contains("nothing to save"), "save with nothing dirty no-ops, got: {}", st.msg);

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Seeding must never clobber an already-loaded profile — it refuses and
    /// says so, leaving the loaded profile untouched.
    #[test]
    fn seed_suggested_refuses_to_clobber_loaded_profile() {
        let dir = std::env::temp_dir().join(format!("keel-tui-onboard-clobber-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pp = dir.join("profile.yaml");
        std::fs::write(
            &pp,
            "name: keepme\ndestination:\n  mount_point: /mnt/backup\nsources:\n  - path: /\n",
        )
        .unwrap();

        let mut st = State::new(Some(pp.display().to_string()));
        assert!(st.profile.is_some(), "profile must load");
        let name_before = st.profile.as_ref().unwrap().1.name.clone();

        seed_suggested_into(&mut st, pp.clone());
        assert_eq!(
            st.profile.as_ref().unwrap().1.name, name_before,
            "seed must not replace an already-loaded profile"
        );
        assert!(st.seeded.is_none(), "a refused seed must not set the seeded text");
        assert!(
            st.msg.contains("already loaded"),
            "msg must explain the refusal, got: {}", st.msg
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Profile switcher (#18): enumerate the profiles under a config dir, and
    /// switching loads a different file — the loaded profile, `active_ref`
    /// and the save target all follow the switch. Uses `list_available_in`
    /// (an explicit dir) so it never depends on the real `$HOME`.
    #[test]
    fn switcher_lists_profiles_and_switches_active_one() {
        let dir = std::env::temp_dir().join(format!("keel-tui-switch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let keel_dir = dir.join(".config").join("keel");
        std::fs::create_dir_all(keel_dir.join("profiles")).unwrap();

        let prof_yaml = |name: &str| {
            format!(
                "name: {name}\ndestination:\n  candidates:\n    - kind: uuid\n      uuid: UUID-{name}\n  mount_point: /mnt/backup\nsources:\n  - path: /\n    name: rootfs\n"
            )
        };
        std::fs::write(keel_dir.join("profile.yaml"), prof_yaml("default")).unwrap();
        std::fs::write(keel_dir.join("profiles/alpha.yaml"), prof_yaml("alpha")).unwrap();
        std::fs::write(keel_dir.join("profiles/beta.yaml"), prof_yaml("beta")).unwrap();

        // 1) Enumeration: default first, then named profiles sorted by name.
        let entries = profile::list_available_in(&keel_dir);
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["default", "alpha", "beta"]);
        assert!(entries[0].is_default);
        assert!(!entries[1].is_default && !entries[2].is_default);

        // 2) Load alpha, then switch to beta.
        let alpha = keel_dir.join("profiles/alpha.yaml");
        let beta = keel_dir.join("profiles/beta.yaml");
        let mut st = State::new(Some(alpha.display().to_string()));
        assert!(st.profile.is_some(), "alpha must load: {:?}", st.profile_err);
        assert_eq!(st.profile.as_ref().unwrap().0, alpha);

        st.switcher = Some(Switch {
            entries: profile::list_available_in(&keel_dir),
            sel: 2, // beta
            scroll: 0,
        });
        switch_to_profile(&mut st);

        assert!(st.switcher.is_none(), "switch closes the switcher");
        assert_eq!(st.profile.as_ref().unwrap().0, beta, "switch must load beta's file");
        assert_eq!(
            st.active_ref,
            Some(beta.to_string_lossy().into_owned()),
            "active_ref must follow the switch"
        );
        assert!(!st.profile_dirty, "a clean switch leaves nothing dirty");
        assert!(st.plan.is_some(), "plan must rebuild for beta: {:?}", st.plan_err);

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Name validation for the new-profile prompt (#18): trim, single path
    /// component, ASCII alphanumerics + `-` `_` `.` only, no `..`.
    #[test]
    fn valid_profile_name_rules() {
        assert_eq!(valid_profile_name("work").unwrap(), "work");
        assert_eq!(valid_profile_name("  laptop-01  ").unwrap(), "laptop-01", "must trim");
        assert_eq!(valid_profile_name("a_b.c-1").unwrap(), "a_b.c-1");
        assert_eq!(valid_profile_name("9").unwrap(), "9");
        assert!(valid_profile_name("").is_err(), "empty must fail");
        assert!(valid_profile_name("   ").is_err(), "whitespace-only must fail");
        assert!(valid_profile_name(".").is_err(), "a lone dot must fail");
        assert!(valid_profile_name("..").is_err(), "dotdot must fail");
        assert!(valid_profile_name("a..b").is_err(), "dotdot anywhere must fail");
        assert!(valid_profile_name("a/b").is_err(), "path separators must fail");
        assert!(valid_profile_name("a\\b").is_err(), "backslash must fail");
        assert!(valid_profile_name("wörk").is_err(), "non-ASCII must fail");
        assert!(valid_profile_name("with space").is_err(), "spaces must fail");
    }

    /// New named profile (#18) end-to-end: type a name → seed from detection
    /// under the given target → `active_ref` + save target follow, dirty
    /// until `s`, prompt closed, nothing on disk. Refusals (existing file,
    /// dirty profile) keep the prompt open. Explicit temp target — no
    /// `$HOME` dependence.
    #[test]
    fn create_profile_named_seeds_and_switches() {
        let dir = std::env::temp_dir().join(format!("keel-tui-newprof-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("profiles").join("work.yaml");

        // Clean start, no profile loaded (a missing ref loads nothing).
        let mut st = State::new(Some(dir.join("missing.yaml").display().to_string()));
        assert!(st.profile.is_none(), "must start with no profile");

        // Happy path: seed under `work`; the prompt closes on success.
        st.name_prompt = Some(NamePrompt {
            title: "new profile".into(),
            chars: "work".chars().collect(),
            cursor: 4,
            purpose: NamePurpose::NewProfile,
        });
        create_profile_named(&mut st, "work", target.clone());

        assert!(st.name_prompt.is_none(), "success must close the prompt");
        assert_eq!(st.profile.as_ref().unwrap().0, target, "profile must target the new file");
        assert_eq!(
            st.active_ref,
            Some(target.to_string_lossy().into_owned()),
            "active_ref must follow the new profile"
        );
        assert!(st.profile_dirty, "seeded profile is unsaved until s");
        assert!(!target.exists(), "creation must NOT write to disk");
        assert!(st.msg.contains("seeded"), "msg must say seeded, got: {}", st.msg);
        assert!(st.seeded.is_some(), "the seeded YAML must be remembered for the save");
        assert!(!st.needs_name, "the n flow named it up front — `s` must not re-ask");

        // `s` commits it (save_profile mkdir -p's the profiles/ dir).
        save_profile(&mut st);
        assert!(target.is_file(), "s must create the file (and parent dirs)");
        assert!(!st.profile_dirty, "save clears dirty");

        // Refusal 1: the name is taken — prompt stays open.
        st.name_prompt = Some(NamePrompt {
            title: "new profile".into(),
            chars: vec![],
            cursor: 0,
            purpose: NamePurpose::NewProfile,
        });
        create_profile_named(&mut st, "work", target.clone());
        assert!(st.name_prompt.is_some(), "refusal must keep the prompt open");
        assert!(st.msg.contains("already exists"), "got: {}", st.msg);

        // Refusal 2: dirty profile — prompt stays open, nothing written.
        st.profile_dirty = true;
        let other = dir.join("profiles").join("other.yaml");
        create_profile_named(&mut st, "other", other.clone());
        assert!(st.name_prompt.is_some(), "dirty refusal must keep the prompt open");
        assert!(st.msg.contains("save (s) or discard"), "got: {}", st.msg);
        assert!(!other.exists(), "a refused create must not write");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Kyo 2026-12-19 (bug `4f8ff0ef:2`): the quit guard must NOT nag about
    /// a SEEDED profile — a restore-only user presses `q` and keel exits
    /// immediately. Contract: seed → dirty but NOT user-edited; reload
    /// clears both. (The edit side is covered by the apply_field_edit test
    /// in field_editor.rs; save clears both in profile_save.rs.)
    #[test]
    fn seeded_profile_is_dirty_but_not_user_edited() {
        let dir =
            std::env::temp_dir().join(format!("keel-tui-seedflag-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("profile.yaml");

        // Clean start, no profile loaded (a missing ref loads nothing).
        let mut st = State::new(Some(dir.join("missing.yaml").display().to_string()));
        assert!(st.profile.is_none(), "must start with no profile");
        seed_suggested_into(&mut st, target.clone());

        assert!(st.profile.is_some(), "seed must load a profile");
        assert!(st.profile_dirty, "seeded profile is not on disk — dirty");
        assert!(
            !st.profile_edited,
            "seeding alone must NOT count as a user edit (the quit guard stays silent)"
        );

        // `r` reloads discard the seed — both flags clear.
        st.reload();
        assert!(
            !st.profile_dirty && !st.profile_edited,
            "reload clears dirty AND edited"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
