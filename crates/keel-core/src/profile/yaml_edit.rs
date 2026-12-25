//! Comment-preserving YAML surgery: replace or remove one top-level node
//! in a profile file, leaving every other byte (comments, order) untouched.
//! This is what makes targeted TUI saves safe.

use serde::Serialize;

/// Replace the top-level `key:` node of a YAML document with a freshly
/// serialized value, leaving every other byte — comments, key order, blank
/// lines, empty fields — exactly as written.
///
/// This is what lets the TUI save a changed destination without eating the
/// `keel suggest` comments (Kyo, 2026-12-13: a whole-document re-serialize
/// also filled every omitted field back in as `null` / `[]`). Only the node
/// being edited loses its own inner comments — everything around it
/// survives byte-for-byte.
///
/// Returns `None` when `key:` is not found at top level (the caller then
/// falls back to whole-document serialization).
pub fn replace_top_level_node(text: &str, key: &str, value: &(impl Serialize + ?Sized)) -> Option<String> {
    let prefix = format!("{key}:");
    let lines: Vec<&str> = text.split('\n').collect();
    // The key line: column 0, exactly `key:` or `key: <inline value>`.
    let i = lines.iter().position(|l| {
        let t = l.trim_end();
        t == prefix.as_str()
            || t
                .strip_prefix(prefix.as_str())
                .map_or(false, |rest| rest.starts_with(' ') || rest.starts_with('\t'))
    })?;
    // The block: the key line plus everything belonging to its value below.
    // Indented lines (or blanks) are always part of the node. A column-0
    // line normally ends it — the next top-level key or a section comment —
    // EXCEPT a block-sequence item (`- ...`): YAML allows a sequence at the
    // key's own indentation, and serde_yaml (thus every TUI save) writes it
    // that way. Missing that case corrupted a profile on 2026-12-14: the
    // scan stopped at the old column-0 `- kind:` line, the replacement
    // landed above it, and the file grew a duplicate `sources:` list. Only
    // a bare `key:` (no inline value) can own a column-0 sequence.
    let bare_key = lines[i].trim_end() == prefix.as_str();
    let mut j = i + 1;
    while j < lines.len() {
        let l = lines[j];
        if l.trim().is_empty() || l.starts_with([' ', '\t']) {
            j += 1;
        } else if bare_key && (l.starts_with("- ") || l.trim_end() == "-") {
            j += 1;
        } else {
            break;
        }
    }
    // Blank lines at the block end are spacing between nodes, not content —
    // back j up to the first of them so they stay in `lines[j..]` and the
    // gap between sections survives byte-for-byte.
    while j > i + 1 && lines[j - 1].trim().is_empty() {
        j -= 1;
    }
    let body = serde_yaml::to_string(value).ok()?;
    let body_lines: Vec<&str> = body.lines().collect();
    let mut out = Vec::new();
    if body_lines.len() == 1 && !body_lines[0].trim().is_empty() {
        // Scalar values stay inline (`key: value`) — block style
        // (`key:\n  value`) parses identically but reads worse, and the
        // name sync (Kyo, 2026-12-14) puts a scalar replacement in front
        // of every first-time user. Multi-line renderings (maps/seqs and
        // block scalars) keep the indented block form.
        out.push(format!("{prefix} {}", body_lines[0].trim_end()));
    } else {
        out.push(prefix);
        for l in body.lines() {
            out.push(if l.is_empty() { String::new() } else { format!("  {l}") });
        }
    }
    let mut result: Vec<&str> = lines[..i].to_vec();
    result.extend(out.iter().map(|s| s.as_str()));
    result.extend_from_slice(&lines[j..]);
    Some(result.join("\n"))
}

/// Remove the top-level `key:` node (key line + indented block) from a YAML
/// document, leaving every other byte — comments, key order, blank lines —
/// exactly as written.
///
/// The "unset" half of the TUI's targeted edits (#18 Inc 4b): when the
/// in-memory profile omits a node the file still has (a cleared `Option`, an
/// emptied `sources` list — both `skip_serializing_if`), saving has to drop
/// the node, not leave the stale value behind. Same block scan as
/// [`replace_top_level_node`]; trailing blank lines stay as section spacing.
///
/// Returns `None` when `key:` is not found at top level.
pub fn remove_top_level_node(text: &str, key: &str) -> Option<String> {
    let prefix = format!("{key}:");
    let lines: Vec<&str> = text.split('\n').collect();
    let i = lines.iter().position(|l| {
        let t = l.trim_end();
        t == prefix.as_str()
            || t
                .strip_prefix(prefix.as_str())
                .map_or(false, |rest| rest.starts_with(' ') || rest.starts_with('\t'))
    })?;
    // Same column-0-sequence rule as replace_top_level_node: a bare `key:`
    // owns unindented `- ` items (serde_yaml writes sequences that way).
    let bare_key = lines[i].trim_end() == prefix.as_str();
    let mut j = i + 1;
    while j < lines.len() {
        let l = lines[j];
        if l.trim().is_empty() || l.starts_with([' ', '\t']) {
            j += 1;
        } else if bare_key && (l.starts_with("- ") || l.trim_end() == "-") {
            j += 1;
        } else {
            break;
        }
    }
    // Same back-up as replace: blank lines at the block end are spacing
    // between nodes and stay in `lines[j..]`.
    while j > i + 1 && lines[j - 1].trim().is_empty() {
        j -= 1;
    }
    let mut result: Vec<&str> = lines[..i].to_vec();
    result.extend_from_slice(&lines[j..]);
    Some(result.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::schema::{Destination, DestinationCandidate, Profile};

    /// Kyo's profile came from `keel suggest` — full of comments. Replacing
    /// the destination node must leave every other byte untouched, and the
    /// result must still parse.
    #[test]
    fn replace_top_level_node_keeps_everything_else_byte_identical() {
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
        let mut prof: Profile = serde_yaml::from_str(orig).unwrap();
        prof.destination.candidates =
            vec![DestinationCandidate::Uuid { uuid: "NEW-UUID".into() }];
        let out = replace_top_level_node(orig, "destination", &prof.destination).unwrap();
        // Everything outside the node survives byte-for-byte…
        assert!(out.contains("# keel profile — generated by `keel suggest` on TEST"));
        assert!(out.contains("# Secrets go into the env_file"));
        assert!(out.contains("name: TEST"));
        assert!(out.contains("# where backups go"));
        assert!(out.contains("# the stuff we back up"));
        assert!(out.contains("sources: []"));
        assert!(out.contains("keep: 4"));
        // …the blank-line gap between sections included…
        assert!(out.contains("mount_point: /mnt/backup\n\n# the stuff we back up")
            || out.contains("backups_dir: backups\n\n# the stuff we back up"),
            "section gap lost:\n{out}");
        // …the old UUID is gone, the new one in…
        assert!(!out.contains("OLD-UUID"));
        assert!(out.contains("uuid: NEW-UUID"));
        // …and the replaced node's own inner comment went with it.
        assert!(!out.contains("inner note that goes WITH"));
        // The result still parses and carries the change.
        let re: Profile = serde_yaml::from_str(&out).unwrap();
        assert_eq!(re.name, "TEST");
        assert_eq!(re.description.as_deref(), Some("daily system backup"));
        assert_eq!(re.retention.keep, Some(4));
        assert_eq!(
            re.destination.candidates,
            vec![DestinationCandidate::Uuid { uuid: "NEW-UUID".into() }]
        );
    }

    #[test]
    fn replace_top_level_node_edge_cases() {
        let dest = Destination {
            candidates: vec![DestinationCandidate::Uuid { uuid: "NEW".into() }],
            mount_point: "/mnt/b".into(),
            backups_dir: "backups".into(),
            min_free: None,
        };
        // Missing key → None (caller falls back to full serialization).
        assert!(replace_top_level_node("name: x\n", "destination", &dest).is_none());
        // A same-prefix-but-different key must not match.
        assert!(replace_top_level_node("destination_extra: 1\n", "destination", &dest).is_none());
        // Flow-style node → block form; node at EOF, no trailing newline.
        let orig = "name: x\ndestination: {candidates: [], mount_point: /mnt/b, backups_dir: backups}";
        let out = replace_top_level_node(orig, "destination", &dest).unwrap();
        assert!(out.starts_with("name: x\ndestination:\n"), "{out}");
        assert!(out.contains("  mount_point: /mnt/b"), "{out}");
        assert!(out.contains("  candidates:\n  - kind: uuid\n    uuid: NEW"), "{out}");
        // No `min_free: null` — empty optionals are skipped now.
        assert!(!out.contains("min_free"), "{out}");
        let re: Profile = serde_yaml::from_str(&out).unwrap();
        assert_eq!(re.destination.mount_point, std::path::Path::new("/mnt/b"));
        // Indented look-alikes deeper in the doc are not top-level keys.
        let orig = "name: x\nsources:\n  - path: /\n    destination: wrong\n";
        assert!(replace_top_level_node(orig, "destination", &dest).is_none());
    }

    /// Scalar replacements stay inline (`key: value`) while maps keep the
    /// indented block form — the name sync (Kyo, 2026-12-14) makes the
    /// scalar case the first thing a new user sees.
    #[test]
    fn replace_top_level_node_keeps_scalars_inline() {
        let orig = "name: OLD\ndescription: x\n";
        let out = replace_top_level_node(orig, "name", "NEW").unwrap();
        assert!(out.starts_with("name: NEW\n"), "scalar must stay inline: {out}");
        // A value needing quotes stays a valid single-line scalar
        // (quote style is serde_yaml's business — assert shape, not style).
        let out2 = replace_top_level_node(orig, "name", "a: b").unwrap();
        let name_line = out2.lines().next().unwrap();
        assert!(
            name_line.starts_with("name: ") && name_line.len() > "name: ".len(),
            "quoted scalar must stay inline: {out2}"
        );
        // Parse as a generic doc (Profile requires `destination`; this test
        // only concerns the scalar line shape).
        let re: serde_yaml::Value = serde_yaml::from_str(&out2).unwrap();
        assert_eq!(re["name"].as_str(), Some("a: b"), "round-trip lost the value: {out2}");
        // Maps keep the indented block form.
        let dest = Destination {
            candidates: vec![],
            mount_point: "/mnt/b".into(),
            backups_dir: "backups".into(),
            min_free: None,
        };
        let orig3 = "name: x\ndestination:\n  mount_point: /old\n  backups_dir: old\n";
        let out3 = replace_top_level_node(orig3, "destination", &dest).unwrap();
        assert!(out3.contains("destination:\n  mount_point: /mnt/b"), "map must stay block: {out3}");
        assert!(!out3.contains("/old"), "old destination must be gone: {out3}");
    }

    /// The 2026-12-14 corruption: serde_yaml writes block sequences at
    /// column 0 (the key's own indentation), so every file the TUI
    /// re-serialized carries `sources:` followed by UNINDENTED `- ` items.
    /// The block scan used to stop at the first column-0 line — the
    /// replacement landed above the old copy instead of replacing it, and
    /// the document grew a duplicate `sources:` list (unparseable).
    #[test]
    fn replace_top_level_node_owns_column0_sequences() {
        let orig = "name: T\ndestination:\n  mount_point: /mnt/backup\nsources:\n- kind: tree\n  path: /\n  name: a\n- kind: tree\n  path: /etc\n  name: b\nengines:\n  zstd_level: 6\n";
        let new_prof: Profile = serde_yaml::from_str(
            "name: T\ndestination:\n  mount_point: /mnt/backup\nsources:\n  - path: /\n    name: a\n  - path: /etc\n    name: b\n    active: false\nengines:\n  zstd_level: 6\n",
        )
        .unwrap();
        let out = replace_top_level_node(orig, "sources", &new_prof.sources).unwrap();
        // No duplicate: the old column-0 copy is gone, exactly the new list.
        assert!(
            !out.lines().any(|l| l.starts_with("- ")), 
            "no column-0 sequence items may remain:\n{out}"
        );
        assert_eq!(out.matches("- kind: tree").count(), 2, "exactly one list:\n{out}");
        let re: Profile = serde_yaml::from_str(&out)
            .unwrap_or_else(|e| panic!("must parse, got:\n{out}\n{e}"));
        assert_eq!(re.sources.len(), 2);
        assert!(re.sources[0].active());
        assert!(!re.sources[1].active(), "the flag must survive the replace");
        // Neighbors untouched.
        assert!(out.contains("name: T"));
        assert!(out.contains("zstd_level: 6"));
    }

    /// Same scan bug on the removal side: a column-0 sequence used to
    /// survive `remove_top_level_node` as stale content.
    #[test]
    fn remove_top_level_node_drops_column0_sequences() {
        let text = "name: T\nsources:\n- kind: tree\n  path: /\n  name: a\n- kind: tree\n  path: /etc\n  name: b\nengines:\n  zstd_level: 6\n";
        let out = remove_top_level_node(text, "sources").unwrap();
        assert!(!out.contains("path:"), "the stale sequence must not survive:\n{out}");
        assert!(!out.contains("name: a") && !out.contains("name: b"));
        assert!(out.contains("name: T") && out.contains("zstd_level: 6"));
    }

    /// A cleared Option / emptied list means the node must go
    /// (#18 Inc 4b): remove_top_level_node drops the key line + indented
    /// block, keeps everything else byte-for-byte (section spacing
    /// included), and the result still parses.
    #[test]
    fn remove_top_level_node_drops_only_the_block() {
        let text = "name: TEST\ndescription: hello\n\n# section note\ndestination:\n  mount_point: /mnt/backup\n";
        let out = remove_top_level_node(text, "description").unwrap();
        assert_eq!(
            out,
            "name: TEST\n\n# section note\ndestination:\n  mount_point: /mnt/backup\n",
            "only the node (and its own indented lines) may go"
        );
        // Missing key → None; same-prefix-different-key must not match.
        assert!(remove_top_level_node(text, "retention").is_none());
        assert!(remove_top_level_node("destination_extra: 1\n", "destination").is_none());
        // Node at EOF, no trailing newline → everything before survives.
        assert_eq!(remove_top_level_node("name: x\nonly:\n  a: 1\n", "only").unwrap(), "name: x\n");
        // Last node → empty doc.
        assert_eq!(remove_top_level_node("only:\n  a: 1\n", "only").unwrap(), "");
        // Indented look-alikes deeper in the doc are not top-level keys.
        let orig = "name: x\nsources:\n  - path: /\n    description: wrong\n";
        assert!(remove_top_level_node(orig, "description").is_none());
    }
}
