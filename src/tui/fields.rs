//! Profile field editor model (#18 Inc 4b): the editable settings
//! fields and their value / apply / label logic.

use std::path::PathBuf;
use anyhow::Result;
use crate::profile;
use crate::tui::srcfields::methods_of;

// ---------------------------------------------------------------------------
// Settings field editor (#18 Inc 4b) — edit profile fields in place (`e`).
// ---------------------------------------------------------------------------

/// One editable profile setting. `node` is the top-level YAML node marked
/// `touched` on apply — saves stay targeted (Inc 4a). `optional` fields
/// accept an empty input = unset. `hint` shows in the edit line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FieldId {
    Name,
    Description,
    EnvFile,
    MountPoint,
    BackupsDir,
    MinFree,
    /// Opens the candidate builder (#5) instead of a text edit.
    Candidates,
    ZstdLevel,
    ZstdThreads,
    BorgRepo,
    BorgPassphraseFile,
    BorgCompression,
    BorgKeepDaily,
    BorgKeepWeekly,
    BorgKeepMonthly,
    RetentionKeep,
}

pub(crate) struct FieldDef {
    pub(crate) id: FieldId,
    pub(crate) label: &'static str,
    pub(crate) section: &'static str,
    pub(crate) node: &'static str,
    pub(crate) optional: bool,
    pub(crate) hint: &'static str,
}

pub(crate) const FIELDS: &[FieldDef] = &[
    FieldDef { id: FieldId::Name,               label: "name",            section: "profile",      node: "name",        optional: false, hint: "non-empty — shown in logs and the status bar" },
    FieldDef { id: FieldId::Description,        label: "description",     section: "profile",      node: "description", optional: true,  hint: "free text — empty unsets" },
    FieldDef { id: FieldId::EnvFile,            label: "env_file",        section: "profile",      node: "env_file",    optional: true,  hint: "profile-level KEY/VALUE secrets file — NOT per-method (borg reads its passphrase from it); keel loads it before any engine starts — empty unsets" },
    FieldDef { id: FieldId::MountPoint,         label: "mount_point",     section: "destination",  node: "destination", optional: false, hint: "non-empty — where the backup drive is mounted" },
    FieldDef { id: FieldId::BackupsDir,         label: "backups_dir",     section: "destination",  node: "destination", optional: false, hint: "non-empty — subdir under the mount point" },
    FieldDef { id: FieldId::MinFree,            label: "min_free",        section: "destination",  node: "destination", optional: true,  hint: "lower bound like 50G — empty unsets" },
    FieldDef { id: FieldId::Candidates,         label: "candidates",      section: "destination",  node: "destination", optional: true,  hint: "mount candidates keel tries in order — Enter opens the builder" },
    FieldDef { id: FieldId::ZstdLevel,          label: "zstd_level",      section: "engines",      node: "engines",     optional: false, hint: "number 1..=22" },
    FieldDef { id: FieldId::ZstdThreads,        label: "zstd_threads",    section: "engines",      node: "engines",     optional: true,  hint: "number ≥1 — empty = auto (all cores)" },
    FieldDef { id: FieldId::BorgRepo,           label: "repo",            section: "methods.borg", node: "methods",     optional: false, hint: "non-empty — repo dir or ssh:// URL" },
    FieldDef { id: FieldId::BorgPassphraseFile, label: "passphrase_file", section: "methods.borg", node: "methods",     optional: true,  hint: "legacy raw one-line passphrase file — empty unsets; for an env file set `env_file` in the profile section (primary source)" },
    FieldDef { id: FieldId::BorgCompression,    label: "compression",     section: "methods.borg", node: "methods",     optional: false, hint: "non-empty — borg spec, e.g. zstd,6" },
    FieldDef { id: FieldId::BorgKeepDaily,      label: "keep_daily",      section: "methods.borg", node: "methods",     optional: false, hint: "number ≥0 — 0 = off; all three 0 disables pruning" },
    FieldDef { id: FieldId::BorgKeepWeekly,     label: "keep_weekly",     section: "methods.borg", node: "methods",     optional: false, hint: "number ≥0 — 0 = off; all three 0 disables pruning" },
    FieldDef { id: FieldId::BorgKeepMonthly,    label: "keep_monthly",    section: "methods.borg", node: "methods",     optional: false, hint: "number ≥0 — 0 = off; all three 0 disables pruning" },
    FieldDef { id: FieldId::RetentionKeep,      label: "keep",            section: "retention",    node: "retention",   optional: true,  hint: "number ≥1 — day dirs kept per host — empty unsets" },
];

/// The editable fields for this profile. The borg fields appear once borg
/// is actually in play: the block exists, or any source selects the borg
/// method (Kyo, 2026-12-14: selecting borg with no `methods.borg` block
/// used to dead-end — the fields were hidden AND the plan refused to
/// rebuild). They double as the creation flow: with both required values
/// set, the block materialises (see [`field_apply`]).
pub(crate) fn visible_fields(prof: &profile::Profile) -> Vec<&'static FieldDef> {
    let borg_used = prof
        .sources
        .iter()
        .any(|s| methods_of(s).map(|m| m.iter().any(|m| m == "borg")).unwrap_or(false));
    FIELDS
        .iter()
        .filter(|f| {
            f.section != "methods.borg" || prof.methods.borg.is_some() || borg_used
        })
        .collect()
}

/// The current value of a field as editable text (empty = unset). Borg
/// fields read the live block, else the editor's staged half-block, else
/// the YAML defaults (so the user sees what materialising would produce).
pub(crate) fn field_value(id: FieldId, prof: &profile::Profile, stage: Option<&profile::BorgMethod>) -> String {
    match id {
        FieldId::Name => prof.name.clone(),
        FieldId::Description => prof.description.clone().unwrap_or_default(),
        FieldId::EnvFile => prof
            .env_file
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
        FieldId::MountPoint => prof.destination.mount_point.display().to_string(),
        FieldId::BackupsDir => prof.destination.backups_dir.clone(),
        FieldId::MinFree => prof.destination.min_free.clone().unwrap_or_default(),
        FieldId::Candidates =>
            crate::tui::cands::cand_summary(&prof.destination.candidates),
        FieldId::ZstdLevel => prof.engines.zstd_level.to_string(),
        FieldId::ZstdThreads => prof.engines.zstd_threads.map(|t| t.to_string()).unwrap_or_default(),
        FieldId::BorgRepo => prof
            .methods
            .borg
            .as_ref()
            .or(stage)
            .map(|b| b.repo.display().to_string())
            .unwrap_or_default(),
        FieldId::BorgPassphraseFile => prof
            .methods
            .borg
            .as_ref()
            .or(stage)
            .map(|b| b.passphrase_file.display().to_string())
            .unwrap_or_default(),
        FieldId::BorgCompression => match prof.methods.borg.as_ref().or(stage) {
            Some(b) => b.compression.clone(),
            None => profile::default_borg_compression(),
        },
        FieldId::BorgKeepDaily => match prof.methods.borg.as_ref().or(stage) {
            Some(b) => b.keep_daily.to_string(),
            None => profile::default_keep_daily().to_string(),
        },
        FieldId::BorgKeepWeekly => match prof.methods.borg.as_ref().or(stage) {
            Some(b) => b.keep_weekly.to_string(),
            None => profile::default_keep_weekly().to_string(),
        },
        FieldId::BorgKeepMonthly => match prof.methods.borg.as_ref().or(stage) {
            Some(b) => b.keep_monthly.to_string(),
            None => profile::default_keep_monthly().to_string(),
        },
        FieldId::RetentionKeep => prof.retention.keep.map(|k| k.to_string()).unwrap_or_default(),
    }
}

/// Validate + apply typed text to the in-memory profile. The Err string is
/// the user-facing message (the input stays open on refusal). Empty input
/// unsets the optional fields; everything else is strict.
///
/// Borg fields with no live block edit `stage` instead (a half-configured
/// placeholder); the block materialises in the profile once repo and
/// passphrase_file are both non-empty. Returns whether the PROFILE changed
/// (staging-only borg edits do not — the caller skips dirty/touched/plan).
pub(crate) fn field_apply(
    id: FieldId,
    prof: &mut profile::Profile,
    raw: &str,
    stage: &mut Option<profile::BorgMethod>,
) -> Result<bool, String> {
    let t = raw.trim();
    // Borg fields: edit the live block, or stage it while the block is
    // absent. `completes` = the field is one of the two required paths;
    // after a successful stage-edit of one, a fully-populated stage
    // materialises into the profile.
    let borg = matches!(
        id,
        FieldId::BorgRepo
            | FieldId::BorgPassphraseFile
            | FieldId::BorgCompression
            | FieldId::BorgKeepDaily
            | FieldId::BorgKeepWeekly
            | FieldId::BorgKeepMonthly
    );
    let completes = matches!(id, FieldId::BorgRepo | FieldId::BorgPassphraseFile);
    let had_block = prof.methods.borg.is_some();
    match id {
        FieldId::Name => {
            if t.is_empty() {
                return Err("name must not be empty".into());
            }
            prof.name = t.to_string();
        }
        FieldId::Description => {
            prof.description = if t.is_empty() { None } else { Some(t.to_string()) };
        }
        FieldId::EnvFile => {
            prof.env_file = if t.is_empty() { None } else { Some(PathBuf::from(t)) };
        }
        FieldId::MountPoint => {
            if t.is_empty() {
                return Err("mount_point must not be empty".into());
            }
            prof.destination.mount_point = PathBuf::from(t);
        }
        FieldId::BackupsDir => {
            if t.is_empty() {
                return Err("backups_dir must not be empty".into());
            }
            prof.destination.backups_dir = t.to_string();
        }
        FieldId::MinFree => {
            // Stored raw ("50G", "10%", …) — the run checks it, not the editor.
            prof.destination.min_free = if t.is_empty() { None } else { Some(t.to_string()) };
        }
        FieldId::Candidates => {
            // Never reached: Enter on this row opens the builder instead of
            // a text edit (see run.rs). The builder applies via
            // cands::apply_cand_builder.
            return Ok(false);
        }
        FieldId::ZstdLevel => {
            let v: u8 = t
                .parse()
                .map_err(|_| format!("zstd_level must be a number 1..=22 (got {t:?})"))?;
            if !(1..=22).contains(&v) {
                return Err(format!("zstd_level must be 1..=22 (got {v})"));
            }
            prof.engines.zstd_level = v;
        }
        FieldId::ZstdThreads => {
            if t.is_empty() {
                prof.engines.zstd_threads = None;
            } else {
                let v: usize = t.parse().map_err(|_| {
                    format!("zstd_threads must be a number ≥1 or empty for auto (got {t:?})")
                })?;
                if v < 1 {
                    return Err(format!("zstd_threads must be ≥1 or empty for auto (got {v})"));
                }
                prof.engines.zstd_threads = Some(v);
            }
        }
        FieldId::BorgRepo | FieldId::BorgPassphraseFile | FieldId::BorgCompression => {
            // repo + compression refuse empty (compression's YAML default
            // only applies when the key is absent). passphrase_file ACCEPTS
            // empty = unset (Kyo 2026-12-17 #4: the env_file migration needs
            // a way to CLEAR a legacy passphrase_file — env-supplied
            // BORG_PASSPHRASE is the primary source, the file is the legacy
            // fallback / bootstrap storage).
            if t.is_empty() && id != FieldId::BorgPassphraseFile {
                return Err(format!("borg {} must not be empty", field_label(id)));
            }
            if had_block {
                let b = prof.methods.borg.as_mut().unwrap();
                match id {
                    FieldId::BorgRepo => b.repo = PathBuf::from(t),
                    FieldId::BorgPassphraseFile => b.passphrase_file = PathBuf::from(t),
                    FieldId::BorgCompression => b.compression = t.to_string(),
                    _ => unreachable!(),
                }
            } else {
                let b = stage.get_or_insert_with(profile::BorgMethod::placeholder);
                match id {
                    FieldId::BorgRepo => b.repo = PathBuf::from(t),
                    FieldId::BorgPassphraseFile => b.passphrase_file = PathBuf::from(t),
                    FieldId::BorgCompression => b.compression = t.to_string(),
                    _ => unreachable!(),
                }
            }
        }
        FieldId::BorgKeepDaily | FieldId::BorgKeepWeekly | FieldId::BorgKeepMonthly => {
            let v: u32 = t
                .parse()
                .map_err(|_| format!("{} must be a number ≥0 (got {t:?})", field_label(id)))?;
            if had_block {
                let b = prof.methods.borg.as_mut().unwrap();
                match id {
                    FieldId::BorgKeepDaily => b.keep_daily = v,
                    FieldId::BorgKeepWeekly => b.keep_weekly = v,
                    _ => b.keep_monthly = v,
                }
            } else {
                let b = stage.get_or_insert_with(profile::BorgMethod::placeholder);
                match id {
                    FieldId::BorgKeepDaily => b.keep_daily = v,
                    FieldId::BorgKeepWeekly => b.keep_weekly = v,
                    _ => b.keep_monthly = v,
                }
            }
        }
        FieldId::RetentionKeep => {
            if t.is_empty() {
                prof.retention.keep = None;
            } else {
                let v: u32 = t.parse().map_err(|_| {
                    format!("retention.keep must be a number ≥1 or empty to unset (got {t:?})")
                })?;
                if v < 1 {
                    return Err(format!("retention.keep must be ≥1 or empty to unset (got {v})"));
                }
                prof.retention.keep = Some(v);
            }
        }
    }
    // Materialise a fully-populated stage into the profile. The passphrase
    // half is satisfied by EITHER a passphrase_file OR the profile env_file
    // (env-first is the primary design — Kyo 2026-12-15; the editor must not
    // dead-end an env_file-only setup — #4).
    if borg && completes && !had_block {
        let pass_ok = stage
            .as_ref()
            .map(|s| !s.passphrase_file.as_os_str().is_empty())
            .unwrap_or(false)
            || prof.env_file.is_some();
        if let Some(s) = stage.as_ref() {
            if !s.repo.as_os_str().is_empty() && pass_ok {
                prof.methods.borg = Some(stage.take().unwrap());
            }
        }
    }
    Ok(!borg || prof.methods.borg.is_some())
}

pub(crate) fn field_label(id: FieldId) -> &'static str {
    FIELDS.iter().find(|f| f.id == id).map(|f| f.label).unwrap_or("field")
}
