# P8 — Native restore (Rust orchestration) · plan for review

Date: 2026-12-14 · Repo: keel-backup · Status: **reviewed — all four decisions
answered by Kyo (see below); ready to implement 8a**

## What already exists (recon 2026-12-14)

- `keel restore [--day D] [--out O]` (main.rs `Cmd::Restore`) resolves the day
  dir (accepts day dir / manifest.yaml / any inner path), calls
  `restore::generate()` and writes `RESTORE.sh`. The generator is the only
  restore path today: `src/restore/gen/*` (~100 KB across 6 files) emits a
  self-contained bash script for a live USB image.
- The **read model is already half-native**: `src/restore/model.rs`
  deserializes `manifest.yaml` (keel/2 + keel/3) — `MSource { name, source,
  category, kind, methods: Vec<MMethod { engine, ok, stream_rel, extra }> }`,
  fs identity, gpt info sidecar. `gen/mod.rs::collect()` validates a day into
  `GenCtx`.
- `src/restore/artifacts.rs` already knows how to unpack tar / btrfs-stream /
  squashfs artifacts into a tmp dir, and refuses borg with a clear message
  ("offsite by design").
- `src/restore/helpers.rs` has the `keel_recv_rename` bash idiom (receive →
  CoW-snapshot → delete, because btrfs-progs cannot rename).
- Tests: ~50 `#[test]`s across the restore modules (aux/gen content/script/
  tail); container-safe because they test text generation, not execution.

## Goal

Restore runs **in Rust, natively** — keel drives borg/unsquashfs/btrfs
receive/tar itself instead of (or in addition to) generating a script:

1. **Native restore as the primary path** for a day dir.
2. **`--emit-script` stays** as the escape hatch (live-USB/bare-metal clone
   flow keeps working exactly as today).
3. **btrfs send streams are RECEIVED, not mounted** — native restore
   re-creates the captured subvolumes via `btrfs receive` (+ the
   rename-after-receive idiom) into a target filesystem.
4. **borg + squashfs get mount/browse** for *selective* restore:
   `borg mount` / squashfs loop-mount (or `unsquashfs` extract) so the user
   can browse the archive and pick paths, instead of all-or-nothing.
5. **Restore TUI**: browses the day directory (list of captured sources +
   their methods + artifacts), lets the user choose **what to restore, with
   which method, and where it goes — the target may differ from the manifest**
   (e.g. restore `/home` from a tar into `/mnt/rescue/home` instead of `/`).

Non-goals for P8: full bare-metal disk re-provisioning in Rust (that stays
the RESTORE.sh job — GPT wipe/recreate, mkfs, chroot post-provisioning are
destructive and script-shaped by design), borg *repo* management (keep/compact
— extraction/mount only), Windows/other OS.

## Design decisions (proposed)

- **Day-dir model is the restore input.** `keel restore` stays day-dir
  driven (no profile needed); the TUI gets a `5` tab (or a sub-mode) that
  takes a day dir and browses it. Manifest keel/3 fields (`kind`, `category`,
  per-method `ok`) drive what is offered; keel/2 manifests fall back to
  engine names (the model already handles this).
- **Per-source target override.** Each source's restore target defaults to the
  captured path; the TUI lets you edit it (text input, prefilled). Native
  restore then places artifacts at the overridden target. Same for the
  btrfs *parent* (receive into a different top-level mount) and the borg
  mount point.
- **Method selection per source.** A source may have several methods in the
  day (e.g. tar + borg). Default = the manifest's preferred order
  (btrfs stream > squashfs > tar > borg — matching today's generator
  preference); the user can switch method in the TUI.
- **borg = mount/browse, not bulk-extract** in the interactive flow. CLI
  native restore may support `borg extract` for a chosen source. Borg repos
  stay "offsite by design" for the *script*; native interactive restore
  explicitly opts in (passphrase via env/askpass like capture).
- **btrfs receive into a target mount.** Native restore does:
  `mount <target-fs> → btrfs receive → keel_recv_rename` equivalent in Rust
  (snapshot+delete via btrfs-progs calls, same idiom as the bash helper, but
  native — no bash dependency). Streams are `.zst`-compressed →
  `zstd -d | btrfs receive -` pipeline (subprocess pipes, same as capture).
- **Squashfs**: prefer `unsquashfs -d <target>` (no mount needed, works
  root-free for reading); loop-mount only when the TUI browse mode wants an
  interactive look.
- **tar**: extract with the same excludes/ownership semantics as capture
  (numeric ids preserved; `--same-owner` when root, else plain).
- **Progress**: reuse the existing progress wiring pattern (per-source
  totals, events on the same channel as `plan::run` — `RunEvent` already
  serializes, and the TUI has `apply_event`).
- **Root**: restore writes to arbitrary targets → needs root for most
  targets; same elevation pattern as `run` (sudo child + JSON events) is
  reusable. Non-root native restore works only for targets the user owns
  (e.g. `/mnt/rescue`) — detect and warn, don't hard-fail.

## Update (2026-12-15, Kyo)

Restore-entry detection ("keel notices it stands in/near a backup and offers
restore") moved out of P8 into **P9** (README later-phases #22): the keel
executable sits — or is automatically placed by `run` — in the **backup root**
(the dir holding the day dirs), and keel scans it for backup days to list and
offer. The 8a cwd fallback and the 8e day-dir input stay as they are; P9 adds
the discovery layer on top.

## Increments (smallest steps, one commit each, tests after every step)

### Inc 8a — native day-dir model + CLI skeleton

- New `src/restore/native/` module: load day dir → `NativeDay { sources:
  Vec<NativeSource { name, kind, category, methods: Vec<NativeMethod> }> }`
  built from the existing `restore::model` (reuse, don't duplicate).
- New CLI: `keel restore --native [--day D] [--target-dir DIR] [--source N]
  [--method M] [--yes]` (dry-run prints the plan; `--yes` executes).
  Without `--native`, behavior is byte-identical to today (script
  generation); `--emit-script` added as an explicit alias (see "Default
  mode" above).
- Dry-run output: per source — method, artifact, captured path, default
  target, engine command that *would* run. No execution yet.
- Tests: model load from synthetic day dirs (keel/2 + keel/3 fixtures),
  dry-run text, target-override plumbing.

### Inc 8b — native restore: tar + plain + squashfs (extract)

- `unsquashfs -d <target>` + `tar -x -C <target>` + plain copy, executed via
  `std::process::Command` with the existing progress/event wiring.
- Ownership: `--same-owner` when euid=0; otherwise warn + extract as-is.
- Tests: synthetic day dirs with real tar/squashfs artifacts, extract into
  temp targets, content compare. (Container has tar+zstd+… — squashfs
  artifacts can be *generated* in tests? No: mksquashfs missing in container
  → tests use tar + plain; squashfs path gets a host smoke.)

### Inc 8c — native restore: btrfs receive

- Decompress `.zst` stream → `btrfs receive <mount>` → rename to captured
  subvolume name (native port of `keel_recv_rename`: CoW snapshot + delete,
  diffing `btrfs subvolume list` before/after).
- Target = user-chosen btrfs mount (default: the manifest's captured mount
  point if it exists and is btrfs).
- Tests: synthetic streams in unit tests are hard (need real btrfs) → host
  smoke on FELINE (root fs IS btrfs): create subvol, send, receive to temp
  dir, verify content + name. Unit tests cover the pipeline construction +
  error paths with fake commands.

### Inc 8d — borg: extract + mount/browse

- `borg extract <repo>::<archive> --paths … -C <target>` for CLI restore of
  a chosen source. Passphrase: `BORG_PASSPHRASE` / askpass primary, masked
  keyboard prompt as fallback (Kyo's call, Q1).
- `borg mount <repo>::<archive> <mnt>` for the TUI browse flow (unmount on
  quit; refuse if mount point busy).
- Tests: `live-borg.sh` exists in tests/ — extend for extract round-trip;
  mount test host-only (needs fuse + root).

### Inc 8e — restore TUI (browse day dir, select, override targets)

- New 5th TUI tab "restore" (Kyo confirmed): input = day dir (path prompt
  or last-used). Renders the day's sources as a tree:
  source → methods (✔ ok / ✘ failed) → artifact size; cursor selects; space
  toggles inclusion; `t` edits the target path (text input, prefilled from
  manifest); `m` switches method when several exist; Enter starts the
  restore (elevation via the existing sudo-child pattern when targets need
  root).
- Live progress reuses `apply_event` + the progress tab patterns.
- Tests: row-model + selection-state unit tests (flat-row pattern from
  plantab.rs); host smoke with a real day dir.

### Inc 8f — cleanup + docs

- README: restore section rewritten (native primary, `--emit-script`
  escape hatch, TUI flow); `keel restore --help` updated.
- Remove dead code if any generator path became redundant (keep the
  generator — it's the bare-metal deliverable).
- Final: full test suite green, musl build still static, host smokes on
  FELINE (btrfs receive + borg extract round-trips).

## Decisions (Kyo, 2026-12-14 — all four answered)

1. **borg passphrase**: env/askpass primary, **keyboard fallback** — when
   neither `BORG_PASSPHRASE` nor askpass is set, prompt interactively with
   masked input (crossterm read-key, no echo). Applies to 8d CLI + TUI.
2. **Restore TUI = 5th tab** ("restore"), confirmed. Additionally: the TUI
   now opens on the **plan tab** by default (done early, `378c771`).
3. **keel/2 manifests: supported** (degraded method info — engine-name
   fallback the model already implements); keel/3 is the rich path.
4. **Elevation: sudo-child pattern** reused from `run` (already built, tested,
   and JSON-event wired).

## "Default mode" (script-style restore) — clarified (Kyo asked 2026-12-14)

The script path stays the DEFAULT and is never gated behind a flag:

- `keel restore [--day D]` — **unchanged**: generates RESTORE.sh, exactly
  today's behavior. This is the bare-metal/live-USB deliverable.
- `keel restore --emit-script` — explicit alias for the above (symmetry,
  self-documenting `--help`; added in 8a).
- `keel restore --native [--day D] [--yes]` — native execution. With
  `--yes` and no `--source`/`--method`/target overrides, it restores
  **everything with defaults** (preferred method order, captured paths as
  targets) — the native equivalent of "run the script" without any picking.
- The 5th TUI tab is the *selective* path (browse, override, pick); the CLI
  `--native --yes` is the one-shot path. Both consume the same 8a model.

## Effort estimate

8a small (model + CLI + dry-run, ~1 day), 8b small-medium, 8c medium (btrfs
pipeline + host smoke), 8d medium (borg), 8e medium-large (TUI), 8f small.
Total ≈ 3-4 focused sessions, one commit per increment, tests green after
each — same rhythm as P6.
