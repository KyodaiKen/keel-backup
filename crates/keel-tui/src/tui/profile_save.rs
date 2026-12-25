//! Profile saving: the targeted, comment-preserving write to disk,
//! the save-ask flow for brand-new profiles and the name sync.

use std::path::PathBuf;
use keel_core::profile;
use crate::tui::state::{NamePrompt, NamePurpose, State};

/// Write the in-memory profile back to its file. Targeted edit: exactly the
/// top-level nodes in `st.touched` are replaced in the file as written, so
/// the `keel suggest` comments and every untouched field survive byte-for-byte
/// (Kyo, 2026-12-13). Node values come from the in-memory profile as YAML
/// values, so future editing phases need no save-side code — they just mark
/// their nodes. For a freshly seeded onboarding profile (#14) that isn't on
/// disk yet, the verbatim suggested YAML is the base — same comment
/// preservation. Whole-document re-serialization is the fallback when a
/// touched node could not be targeted (missing from the original) — there
/// the header says comments are lost. A node the in-memory profile omits (a
/// cleared Option) is removed from the file. Called by `s` only (a picker
/// stamp never auto-saves — Kyo, 2026-12-13); no-ops when nothing is dirty.
///
/// Save-ask (Kyo, 2026-12-14): a profile that has never been on disk
/// (`needs_name`, set by seeding from detection) is named before it is
/// written — the prompt opens and [`save_profile_named`] retargets it under
/// `profiles/<name>.yaml`. The default `profile.yaml` is only ever created
/// by the CLI (`keel suggest > ~/.config/keel/profile.yaml`).
pub(crate) fn save_profile(st: &mut State) {
    let Some((pp, _)) = st.profile.clone() else {
        st.msg = "no profile loaded".into();
        return;
    };
    if !st.profile_dirty {
        st.msg = "nothing to save — profile unchanged".into();
        return;
    }
    // A profile that has never been on disk (seeded from detection) needs a
    // name first — `s` opens the prompt instead of silently creating whatever
    // path the session started with (Kyo, 2026-12-14). The `n` flow named
    // its profile up front (needs_name=false) and saves straight through.
    if !pp.exists() && st.needs_name {
        st.name_prompt = Some(NamePrompt {
            title: "name this new profile".into(),
            chars: Vec::new(),
            cursor: 0,
            purpose: NamePurpose::SaveAs,
        });
        st.msg = "completely new profile — type a name, Enter saves it under profiles/, Esc cancels".into();
        return;
    }
    write_profile_to_disk(st);
}

/// The write half of [`save_profile`]: guards re-checked, then the targeted
/// node replacement over the file as written (or the seeded suggestion).
pub(crate) fn write_profile_to_disk(st: &mut State) {
    let Some((pp, prof)) = st.profile.clone() else {
        st.msg = "no profile loaded".into();
        return;
    };
    if !st.profile_dirty {
        st.msg = "nothing to save — profile unchanged".into();
        return;
    }
    // Base text for the targeted edit: the file on disk, else the seeded
    // suggestion (onboarding — not on disk yet).
    let original = std::fs::read_to_string(&pp).ok().or_else(|| st.seeded.clone());
    // Targeted node edits preserve the original file's comments: replace
    // every touched node, in sorted order (deterministic). A node the
    // in-memory profile omits (a cleared Option / emptied list —
    // skip_serializing_if) but the file still has is REMOVED: leaving the
    // stale value would silently undo the edit. A touched node missing from
    // the file cannot be targeted — if ANY is, `targeted` stays None and the
    // whole-document fallback kicks in (an edit must never be silently lost).
    let mut targeted = None;
    if let Some(orig) = original.as_deref() {
        if let Ok(prof_val) = serde_yaml::to_value(&prof) {
            let mut cur = orig.to_string();
            let mut replaced_any = false;
            let mut missing_any = false;
            for node in &st.touched {
                if let Some(v) = prof_val.get(*node) {
                    match profile::replace_top_level_node(&cur, node, v) {
                        Some(after) => {
                            cur = after;
                            replaced_any = true;
                        }
                        None => missing_any = true,
                    }
                } else if let Some(after) = profile::remove_top_level_node(&cur, node) {
                    cur = after;
                    replaced_any = true;
                }
                // else: node absent from both — nothing to do.
            }
            if replaced_any && !missing_any {
                targeted = Some(cur);
            }
        }
    }
    let text = match targeted {
        Some(t) => t,
        None => {
            let Ok(yaml) = serde_yaml::to_string(&prof) else {
                st.msg = "save failed: profile does not serialize".into();
                return;
            };
            format!(
                "# keel profile — re-serialized from the TUI (not every edited top-level node\n\
                 # could be targeted in the original file, so comments could not be preserved)\n{yaml}"
            )
        }
    };
    // Save-time round-trip validation (Kyo's TUI trap, 2026-12-18): the
    // in-memory Profile carries no validation — only DESERIALIZATION does.
    // An edited in-memory state (e.g. granularity fields on a non-btrfs
    // methods list) would serialize to a file that refuses to load, bricking
    // the TUI (no editor without a loaded profile). Parse the final text with
    // the real loader BEFORE writing: a profile that would not load back is
    // refused — the file stays as it was and the changes stay dirty.
    if let Err(e) = serde_yaml::from_str::<profile::Profile>(&text) {
        st.msg = format!(
            "save refused — this profile would not load back: {e}\n\
             (nothing was written; fix the offending field, then [s] again)"
        );
        return;
    }
    // Onboarding saves to ~/.config/keel/profile.yaml, which may not exist
    // yet — create the parent dir.
    if let Some(parent) = pp.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    match std::fs::write(&pp, text) {
        Ok(()) => {
            st.profile_dirty = false;
            st.profile_edited = false;
            st.touched.clear();
            st.msg = format!("profile saved -> {}", pp.display());
        }
        Err(e) => st.msg = format!("save failed: {e}"),
    }
}

/// Save the current never-on-disk profile under a typed name (the save-ask
/// flow, Kyo 2026-12-14): retarget it to `profiles/<name>.yaml`, point
/// `active_ref` at the new file, clear the ask, and write. A taken target is
/// refused — the prompt stays open so the user can pick another name; the
/// profile is not retargeted and nothing is written.
pub(crate) fn save_profile_named(st: &mut State, target: PathBuf) {
    if st.profile.is_none() {
        st.msg = "no profile loaded".into();
        return;
    }
    if target.exists() {
        st.msg = format!("`{}` already exists — pick another name", target.display());
        return;
    }
    st.profile.as_mut().unwrap().0 = target.clone();
    st.active_ref = Some(target.to_string_lossy().into_owned());
    st.needs_name = false;
    st.name_prompt = None;
    // A brand-new profile's internal name follows the file name — unless the
    // settings editor set one explicitly (Kyo, 2026-12-14).
    if let Some(stem) = target.file_stem().map(|s| s.to_string_lossy().into_owned()) {
        sync_new_profile_name(st, &stem);
    }
    write_profile_to_disk(st);
}

/// Give a brand-new profile the name `name` — unless the user set the name
/// explicitly in the settings editor (Kyo, 2026-12-14: sync only when no
/// name was set in the editor). The `name` node is marked touched so the
/// targeted save actually writes the synced name into the file (the seeded
/// suggestion carries the detection hostname otherwise).
pub(crate) fn sync_new_profile_name(st: &mut State, name: &str) {
    if st.name_set_in_editor {
        return;
    }
    if let Some((_, prof)) = st.profile.as_mut() {
        prof.name = name.to_string();
    }
    st.touched.insert("name");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::field_editor::{apply_field_edit, open_field_editor};
    use crate::tui::fields::{FieldId, visible_fields};
    use crate::tui::profiles::{create_profile_named, picker_stamp, seed_suggested_into};
    use crate::tui::plantab::toggle_active_source;
    use crate::tui::state::{NamePrompt, NamePurpose, Pick, State};
    use keel_core::detect;
    use keel_core::profile::DestinationCandidate;

    /// If the profile file cannot be written (read-only fs, permissions),
    /// the stamped change must stay in memory, dirty must be set, and the
    /// message must say the save failed — the quit guard then protects it.
    /// (Stamp itself never touches disk; the failure surfaces on `s`.)
    #[test]
    fn stamp_then_failed_save_keeps_change_dirty() {
        let dir = std::env::temp_dir().join(format!("keel-tui-ro-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pp = dir.join("profile.yaml");
        std::fs::write(
            &pp,
            r#"
name: ro-test
destination:
  candidates:
    - kind: uuid
      uuid: OLD-DEST-UUID
  mount_point: /mnt/backup
sources:
  - path: /home
    name: home
"#,
        )
        .unwrap();

        let mut st = State::new(Some(pp.display().to_string()));
        assert!(st.profile.is_some(), "profile must load");
        st.picker = Some(Pick {
            devices: vec![detect::BlockDev {
                name: "sde1".into(),
                disk: "sde".into(),
                size: 0,
                model: None,
                removable: false,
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

        // The stamp itself is in-memory only: dirty set, nothing on disk.
        assert!(st.profile_dirty, "stamp must leave the profile dirty");
        let prof = st.profile.as_ref().unwrap().1.clone();
        assert_eq!(
            prof.destination.candidates,
            vec![DestinationCandidate::Uuid { uuid: "NEW-DEST-UUID".into() }]
        );

        // Make the save fail: replace the file with a directory — write()
        // to a dir path is EISDIR even for root (file perms are not, since
        // the test container runs as root). Then `s` tries to commit.
        std::fs::remove_file(&pp).unwrap();
        std::fs::create_dir(&pp).unwrap();
        save_profile(&mut st);

        // In-memory change survives; dirty stays set; msg reports the failure.
        let prof = st.profile.as_ref().unwrap().1.clone();
        assert_eq!(
            prof.destination.candidates,
            vec![DestinationCandidate::Uuid { uuid: "NEW-DEST-UUID".into() }]
        );
        assert!(st.profile_dirty, "failed save must keep the profile dirty");
        assert!(st.msg.contains("save failed"), "msg must report the save failure, got: {}", st.msg);

        std::fs::remove_dir(&pp).ok();
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Kyo's profile came from `keel suggest` — full of comments. A TUI save
    /// must replace ONLY the destination node: every comment and other
    /// field survives byte-for-byte, and no "saved from the TUI" header
    /// gets prepended.
    #[test]
    fn save_preserves_suggest_comments_outside_destination() {
        let dir = std::env::temp_dir().join(format!("keel-tui-cmt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pp = dir.join("profile.yaml");
        let orig = r#"# keel profile — generated by `keel suggest` on TEST (2026-12-13).
# Secrets go into the env_file, NEVER into this file.

name: TEST
description: daily system backup

# where backups go
destination:
  # inner note that goes WITH the replaced node
  candidates:
  - kind: uuid
    uuid: OLD-UUID
  mount_point: /mnt/backup

# the stuff we back up
sources: []
retention:
  keep: 4
"#;
        std::fs::write(&pp, orig).unwrap();

        let mut st = State::new(Some(pp.display().to_string()));
        assert!(st.profile.is_some(), "profile must load");
        st.picker = Some(Pick {
            devices: vec![detect::BlockDev {
                name: "sde1".into(),
                disk: "sde".into(),
                size: 0,
                model: None,
                removable: false,
                is_disk: false,
                fs_uuid: Some("NEW-UUID".into()),
                fs_label: None,
                mounted_at: None,
                dm_holder: false,
            }],
            sel: 0,
            scroll: 0,
        });
        picker_stamp(&mut st);
        // Stamp is in-memory only; `s` is what writes the file.
        save_profile(&mut st);

        let text = std::fs::read_to_string(&pp).unwrap();
        // Comments and other fields survive byte-for-byte…
        assert!(text.contains("# keel profile — generated by `keel suggest` on TEST"));
        assert!(text.contains("# Secrets go into the env_file"));
        assert!(text.contains("name: TEST"));
        assert!(text.contains("# where backups go"));
        assert!(text.contains("# the stuff we back up"));
        assert!(text.contains("sources: []"));
        assert!(text.contains("keep: 4"));
        // …the old UUID is replaced by the new one…
        assert!(!text.contains("OLD-UUID"));
        assert!(text.contains("uuid: NEW-UUID"));
        // …the replaced node's own inner comment goes with it…
        assert!(!text.contains("inner note that goes WITH"));
        // …and no re-serialization header is prepended.
        assert!(!text.contains("saved from the TUI"));
        // The file still parses and carries the change.
        let re: profile::Profile = serde_yaml::from_str(&text).unwrap();
        assert_eq!(re.name, "TEST");
        assert_eq!(re.retention.keep, Some(4));
        assert_eq!(
            re.destination.candidates,
            vec![DestinationCandidate::Uuid { uuid: "NEW-UUID".into() }]
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Onboarding (#14) end-to-end: no profile → seed from detection →
    /// stamp a destination → `s` asks for a name (save-ask, Kyo 2026-12-14)
    /// → the named save writes it. The saved file must carry the suggested
    /// YAML's comments (targeted edit on the seeded text, not a lossy
    /// re-serialize) and the new destination. The named target lives in a
    /// nested temp dir that does NOT exist yet, so the parent-dir creation
    /// is exercised; the original seed target is never written.
    #[test]
    fn onboarding_seed_stamp_save_preserves_suggest_comments() {
        let dir = std::env::temp_dir().join(format!("keel-tui-onboard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // Target lives in a not-yet-created subdir — save must mkdir -p it.
        let pp = dir.join("nested").join("keel").join("profile.yaml");

        // Start from a State with no profile (a missing explicit ref loads
        // nothing; onboarding seeds from here).
        let mut st = State::new(Some(pp.display().to_string()));
        assert!(st.profile.is_none(), "must start with no profile");

        seed_suggested_into(&mut st, pp.clone());
        assert!(st.profile.is_some(), "seed must load a profile: {:?}", st.profile_err);
        assert!(st.seeded.is_some(), "seed must remember the verbatim suggested YAML");
        assert!(st.profile_dirty, "a seeded profile is unsaved until `s`");
        assert!(st.msg.contains("seeded"), "msg must say seeded, got: {}", st.msg);
        // Nothing on disk yet — the seed is in memory only.
        assert!(!pp.exists(), "seeding must NOT write to disk");

        // Stamp a destination (the #5b picker path) — in memory only.
        st.profile
            .as_mut()
            .unwrap()
            .1
            .destination
            .candidates = vec![DestinationCandidate::Uuid { uuid: "ONBOARD-UUID".into() }];
        assert!(!pp.exists(), "stamping must NOT write to disk");

        // `s` on a never-on-disk profile asks for a name first (Kyo,
        // 2026-12-14) — nothing is written until the name is given.
        assert!(st.needs_name, "a seeded profile has never been on disk");
        save_profile(&mut st);
        assert!(st.name_prompt.is_some(), "saving a brand-new profile must ask for a name");
        assert_eq!(st.name_prompt.as_ref().unwrap().purpose, NamePurpose::SaveAs);
        assert!(!pp.exists(), "the ask must NOT write to the original target");
        assert!(st.profile_dirty, "the ask must not clear dirty");

        // Name it — the nested target keeps the mkdir -p coverage.
        let named = dir.join("profiles").join("nested").join("onboard.yaml");
        save_profile_named(&mut st, named.clone());
        assert!(st.name_prompt.is_none(), "a successful save closes the prompt");
        assert!(!st.needs_name, "a named save clears the ask");
        assert!(!st.profile_dirty, "save clears dirty");
        assert!(!pp.exists(), "the unnamed original target must never be written");
        assert!(named.is_file(), "save must create the file (and parent dirs)");
        let text = std::fs::read_to_string(&named).unwrap();
        let reloaded: profile::Profile = serde_yaml::from_str(&text).unwrap();
        assert_eq!(
            reloaded.destination.candidates,
            vec![DestinationCandidate::Uuid { uuid: "ONBOARD-UUID".into() }],
            "save must persist the stamped candidate, got:\n{text}"
        );
        // The suggest comments survived (targeted edit on the seeded text).
        assert!(
            text.contains("generated by `keel suggest`"),
            "suggest comments must survive the save, got:\n{text}"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Save-ask (#18, Kyo 2026-12-14): a profile that has never been on disk
    /// (seeded from detection) must be named before `s` writes it — the ask
    /// opens, nothing is written, a taken name is refused (prompt stays
    /// open, no retarget), and the chosen name retargets + writes under
    /// profiles/. A later `s` on the now-clean profile never re-asks.
    #[test]
    fn save_new_profile_asks_name_and_refuses_taken() {
        let dir = std::env::temp_dir().join(format!("keel-tui-saveas-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pp = dir.join("missing.yaml");

        let mut st = State::new(Some(pp.display().to_string()));
        assert!(st.profile.is_none(), "must start with no profile");
        seed_suggested_into(&mut st, pp.clone());
        assert!(st.needs_name, "a seeded profile has never been on disk — it needs a name");

        // `s` opens the ask instead of writing.
        save_profile(&mut st);
        assert!(st.name_prompt.is_some(), "s must ask for a name");
        assert_eq!(st.name_prompt.as_ref().unwrap().purpose, NamePurpose::SaveAs);
        assert!(!pp.exists(), "the ask must not write the original target");
        assert!(st.profile_dirty, "the ask must not clear dirty");

        // A taken name is refused — the prompt stays open for a retry.
        let taken = dir.join("profiles").join("taken.yaml");
        std::fs::create_dir_all(taken.parent().unwrap()).unwrap();
        std::fs::write(&taken, "name: taken\n").unwrap();
        save_profile_named(&mut st, taken.clone());
        assert!(st.name_prompt.is_some(), "a refused save keeps the prompt open");
        assert!(st.msg.contains("already exists"), "got: {}", st.msg);
        assert_eq!(st.profile.as_ref().unwrap().0, pp, "a refused save must not retarget");

        // A free name retargets, writes, and clears the ask.
        let free = dir.join("profiles").join("fresh").join("ok.yaml");
        save_profile_named(&mut st, free.clone());
        assert!(st.name_prompt.is_none(), "success closes the prompt");
        assert!(!st.needs_name, "a named save clears needs_name");
        assert!(!st.profile_dirty, "save clears dirty");
        assert!(free.is_file(), "the named target must be written");
        assert!(!pp.exists(), "the original target must never be written");
        assert_eq!(st.profile.as_ref().unwrap().0, free, "the profile must follow the new target");
        assert_eq!(
            st.active_ref,
            Some(free.to_string_lossy().into_owned()),
            "active_ref must follow the new target"
        );

        // Name sync (Kyo, 2026-12-14): the file name (without extension)
        // becomes the profile's internal name — the seeded detection name
        // is replaced on the save-ask path.
        let saved: profile::Profile =
            serde_yaml::from_str(&std::fs::read_to_string(&free).unwrap()).unwrap();
        assert_eq!(saved.name, "ok", "the save-ask name must sync into the profile");

        // A later `s` on the now-clean profile is a no-op, not a re-ask.
        save_profile(&mut st);
        assert!(st.name_prompt.is_none(), "a clean profile must never re-ask");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Name sync (Kyo, 2026-12-14): a brand-new profile's internal `name`
    /// follows the file name (without extension) — unless the settings editor
    /// set a name explicitly. The `n` flow syncs up front; the save-ask path
    /// syncs at save time (covered in the ask test); an editor-set name
    /// outranks both; reload() clears the flag.
    #[test]
    fn new_profile_name_syncs_to_file_unless_set_in_editor() {
        let dir = std::env::temp_dir().join(format!("keel-tui-namesync-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // --- The `n` flow: the typed name becomes the profile's name -------
        let mut st = State::new(Some(dir.join("missing.yaml").display().to_string()));
        assert!(st.profile.is_none());
        let target = dir.join("profiles").join("syncme.yaml");
        st.name_prompt = Some(NamePrompt {
            title: "new profile".into(),
            chars: "syncme".chars().collect(),
            cursor: 6,
            purpose: NamePurpose::NewProfile,
        });
        create_profile_named(&mut st, "syncme", target.clone());
        assert_eq!(
            st.profile.as_ref().unwrap().1.name,
            "syncme",
            "the typed name must sync immediately"
        );
        assert!(
            st.touched.contains("name"),
            "the sync must mark the name node for the targeted save"
        );
        save_profile(&mut st);
        let text = std::fs::read_to_string(&target).unwrap();
        let re: profile::Profile = serde_yaml::from_str(&text).unwrap();
        assert_eq!(re.name, "syncme", "the file must carry the synced name, got:\n{text}");

        // --- The editor outranks the sync ----------------------------------
        let pp2 = dir.join("missing2.yaml");
        let mut st2 = State::new(Some(pp2.display().to_string()));
        seed_suggested_into(&mut st2, pp2.clone());
        assert!(st2.needs_name);
        open_field_editor(&mut st2);
        let fields = visible_fields(&st2.profile.as_ref().unwrap().1);
        let nidx = fields.iter().position(|f| f.id == FieldId::Name).unwrap();
        st2.field_editor.as_mut().unwrap().sel = nidx;
        st2.field_editor.as_mut().unwrap().editing = Some(FieldId::Name);
        st2.field_editor.as_mut().unwrap().chars = "My Custom Name".chars().collect();
        st2.field_editor.as_mut().unwrap().cursor = "My Custom Name".chars().count();
        apply_field_edit(&mut st2);
        assert!(st2.name_set_in_editor, "applying the name field must set the flag");
        let target2 = dir.join("profiles").join("other.yaml");
        save_profile_named(&mut st2, target2.clone());
        let text2 = std::fs::read_to_string(&target2).unwrap();
        let re2: profile::Profile = serde_yaml::from_str(&text2).unwrap();
        assert_eq!(
            re2.name, "My Custom Name",
            "an editor-set name must survive the save-ask sync, got:\n{text2}"
        );

        // --- reload() clears the flag (the name belonged to the old profile)
        st2.reload();
        assert!(!st2.name_set_in_editor, "reload must clear the editor-set name flag");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Inc 4a: targeted saves rewrite EXACTLY the touched nodes. A
    /// sources-only edit (source active-toggle) must leave the destination
    /// node — including its inner comments and formatting — byte-identical;
    /// the old always-replace-destination behavior normalized (and ate) it
    /// on every save. The rewritten node loses its own inner comments by
    /// design.
    #[test]
    fn save_rewrites_only_touched_nodes() {
        let dir = std::env::temp_dir().join(format!("keel-tui-touched-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pp = dir.join("profile.yaml");
        let orig = r#"# keel profile — generated by `keel suggest` on TEST.

name: TEST
destination:
  # destination inner note — must survive a sources-only save
  candidates:
  - kind: uuid
    uuid: DEST-UUID
  mount_point: /mnt/backup
sources:
  # sources inner note — goes with the rewritten node
  - path: /
    name: rootfs
  - path: /etc
    name: etc
retention:
  keep: 4
"#;
        std::fs::write(&pp, orig).unwrap();

        let mut st = State::new(Some(pp.display().to_string()));
        assert!(st.profile.is_some(), "profile must load: {:?}", st.profile_err);
        assert_eq!(st.plan.as_ref().unwrap().items.len(), 2);

        // Toggle the second source (/etc) off → only `sources` is touched.
        toggle_active_source(&mut st, 1);
        assert!(st.touched.contains("sources"), "toggle must mark sources");
        assert!(!st.touched.contains("destination"), "a source toggle must not mark destination");

        save_profile(&mut st);
        assert!(st.touched.is_empty(), "a successful save clears the touched set");

        let text = std::fs::read_to_string(&pp).unwrap();
        // The rewritten node loses its own inner comment…
        assert!(
            !text.contains("sources inner note"),
            "the rewritten node's comment goes with it, got:\n{text}"
        );
        // …but the UNTOUCHED destination keeps its comment + exact formatting…
        assert!(
            text.contains("destination inner note"),
            "untouched node's comment must survive, got:\n{text}"
        );
        assert!(text.contains("uuid: DEST-UUID"));
        assert!(text.contains("mount_point: /mnt/backup"));
        // …and so does everything else around the nodes.
        assert!(text.contains("# keel profile — generated by `keel suggest` on TEST."));
        assert!(text.contains("keep: 4"));
        // The source STAYS (checkbox, not removal) — only the flag lands.
        assert!(text.contains("/etc"), "the toggled source must stay, got:\n{text}");
        assert!(text.contains("active: false"), "the flag must be persisted, got:\n{text}");
        let re: profile::Profile = serde_yaml::from_str(&text).unwrap();
        assert_eq!(re.sources.len(), 2, "both sources on disk");
        assert!(!re.sources[1].active(), "the second source is inactive on disk");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Kyo's TUI trap (2026-12-18): the in-memory Profile carries no
    /// validation — only DESERIALIZATION does — so an edited state the
    /// validator would refuse (btrfs-only granularity fields on a non-btrfs
    /// methods list) must NEVER reach disk: the round-trip check refuses the
    /// save, the file stays byte-identical, the changes stay dirty, and the
    /// message names the problem. Once the state is fixed, the save goes
    /// through and the file loads back.
    #[test]
    fn save_refuses_profile_that_would_not_load_back() {
        let dir = std::env::temp_dir().join(format!("keel-tui-trap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pp = dir.join("profile.yaml");
        std::fs::write(
            &pp,
            r#"name: trap
destination:
  mount_point: /mnt/backup
sources:
- path: /
  name: rootfs
  methods: [btrfs]
  subvolumes: [root]
"#,
        )
        .unwrap();

        let mut st = State::new(Some(pp.display().to_string()));
        assert!(st.profile.is_some(), "profile must load: {:?}", st.profile_err);
        // Corrupt the in-memory state exactly like the pre-fix editor could:
        // methods → [borg] (no btrfs) while `subvolumes: [root]` survives.
        // (Direct field mutation — the deserializer would refuse to BUILD
        // this state; that is precisely the hole the editor fell through.)
        if let profile::SourceSpec::Tree { methods, .. } = &mut st.profile.as_mut().unwrap().1.sources[0] {
            *methods = Some(vec!["borg".to_string()]);
        } else {
            panic!("the fixture source must be a tree");
        }
        st.touched.insert("sources");
        st.profile_dirty = true;
        let before = std::fs::read_to_string(&pp).unwrap();

        save_profile(&mut st);
        assert_eq!(
            std::fs::read_to_string(&pp).unwrap(),
            before,
            "a profile that would not load back must never be written"
        );
        assert!(st.profile_dirty, "a refused save must keep the changes dirty");
        assert!(st.msg.contains("save refused"), "got: {}", st.msg);
        assert!(st.msg.contains("btrfs"), "the reason must name the problem: {}", st.msg);

        // Fix the state the way the Methods guard now does — the save goes
        // through and the file loads back through the real validator.
        st.profile.as_mut().unwrap().1.sources[0] =
            serde_yaml::from_str("path: /\nname: rootfs\nmethods: [borg]\n").unwrap();
        save_profile(&mut st);
        assert!(!st.profile_dirty, "the fixed state must save cleanly, got: {}", st.msg);
        let text = std::fs::read_to_string(&pp).unwrap();
        let re: profile::Profile =
            serde_yaml::from_str(&text).unwrap_or_else(|e| panic!("saved file must load: {e}\n{text}"));
        assert_eq!(re.sources.len(), 1);

        std::fs::remove_dir_all(&dir).ok();
    }

    /// The full 2026-12-14 repro: a profile the TUI saved earlier carries
    /// serde_yaml-style COLUMN-0 sequences (what a whole-document
    /// re-serialization writes). Toggling a checkbox and saving used to
    /// DUPLICATE the whole `sources:` list — the old copy survived the
    /// targeted replace because the block scan stopped at its first
    /// column-0 line — and the file stopped parsing.
    #[test]
    fn save_over_column0_sources_does_not_duplicate() {
        let dir = std::env::temp_dir().join(format!("keel-tui-col0-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pp = dir.join("profile.yaml");
        // Column-0 style, exactly like a previous fallback save wrote it.
        std::fs::write(
            &pp,
            "name: col0\n# kept note\ndestination:\n  mount_point: /mnt/backup\nsources:\n- kind: tree\n  path: /\n  name: root\n- kind: tree\n  path: /etc\n  name: etc\nretention:\n  keep: 4\n",
        )
        .unwrap();

        let mut st = State::new(Some(pp.display().to_string()));
        assert!(st.profile.is_some(), "profile must load: {:?}", st.profile_err);
        assert_eq!(st.plan.as_ref().unwrap().items.len(), 2);

        // Toggle the second source off, then save.
        toggle_active_source(&mut st, 1);
        save_profile(&mut st);

        let text = std::fs::read_to_string(&pp).unwrap();
        let re: profile::Profile = serde_yaml::from_str(&text)
            .unwrap_or_else(|e| panic!("saved file must parse, got:\n{text}\n{e}"));
        assert_eq!(re.sources.len(), 2, "the sources list must not duplicate, got:\n{text}");
        assert!(re.sources[0].active());
        assert!(!re.sources[1].active(), "the toggle must be persisted");
        // Neighbors survive byte-for-byte; no column-0 sequence items remain.
        assert!(text.contains("# kept note"));
        assert!(text.contains("keep: 4"));
        assert!(
            !text.lines().any(|l| l.starts_with("- ")), 
            "no column-0 sequence items may remain, got:\n{text}"
        );

        std::fs::remove_dir_all(&dir).ok();
    }
}
