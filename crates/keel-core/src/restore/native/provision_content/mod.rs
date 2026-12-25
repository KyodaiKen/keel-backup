//! Bare-metal stage (d) — content re-targeting: fill the provisioned
//! layout (stages a–c) with the backup day's content.
//!
//! `--disk` runs provisioning and stops (stages a+b+c). `--content` then
//! places every source on the provisioned partitions WITHOUT touching the
//! disk again:
//!
//!   1. re-run the captured subvolume layout (stage (c), idempotent —
//!      `--content` alone must work on a disk that was provisioned by an
//!      earlier `--disk` run),
//!   2. mount every captured partition at a `/mnt/keel-c.*` point — btrfs
//!      partitions mount with `subvolid=5` (the FS TOP: the subvolume
//!      layout lives there and `btrfs receive` lands there),
//!   3. run the SAME engine pipeline as the in-system `--target-dir`
//!      restore (`exec::prepare` → announce → run), with every source's
//!      captured path rewritten to its fresh-mount target (the captured
//!      path IS the default target — `dryrun::target_of` — so the rewrite
//!      is exactly the re-point, no exec internals touched),
//!   4. MountGuard teardown on any exit (Q③); the startup sweep is the
//!      SIGKILL backstop.
//!
//! Target placement per source (mirrors the RESTORE.sh generator's
//! `IntoRoot`/`IntoRootPackaged` blocks):
//!   - captured `/`: btrfs-send receives into the FS top and renames to
//!     the captured subvol (the default subvol is re-pointed at the
//!     received `@` afterwards — OIDs shift, so it is re-resolved from
//!     `btrfs subvolume list`, never trusted from stage (c)). A NAMED
//!     root subvol with a PACKAGED engine (tar/squashfs/borg) unpacks
//!     INTO `<top>/<sv>` — RESTORE.sh-generator parity, field round 4
//!     (2026-12-17): a flat top-level packaged root leaves the stage-(c)
//!     default subvol `@` EMPTY and the first boot drops into an
//!     emergency shell (`subvol=@` resolves to nothing). A root WITHOUT
//!     a subvol (non-btrfs, or a top-level btrfs root) lands at the
//!     partition's FS top;
//!   - btrfs-send subvol source → target = the FS-top mount too: the
//!     receive lands there under a generated name and `run_btrfs` renames
//!     it ONTO `<top>/<subvol>` (the RESTORE.sh `keel_recv_rename` idiom).
//!     Receiving INTO `<top>/<subvol>` would nest the subvol one level too
//!     deep — `probe_target` recreates the deleted placeholder as a plain
//!     directory, so the received subvol would land inside it;
//!   - packaged (squashfs/tar/borg) subvol source → target =
//!     `<top>/<subvol>` (the stage-(c) layout dir; extract INTO it);
//!   - captured `/boot/efi` (ESP) → the vfat partition mount, no xattrs
//!     (the step's `esp` flag).
//!
//! Off-disk sources (keel/2 without a role match; nested subvolumes the
//! capture could not give an fs identity) are MANUAL items — RESTORE.sh
//! parity: warn loudly, drop them from the pipeline, restore everything
//! that does place. They must leave the day entirely: their captured paths
//! are LIVE-system paths and `exec::prepare` probes (creates!) every step
//! target.
//!
//! The btrfs-send collision (stage (c) pre-creates every captured
//! subvolume; `run_btrfs` renames the received subvolume ONTO the target
//! name, which fails against the existing placeholder): the pre-created
//! placeholder is DELETED before the btrfs-send step runs (option A, Kyo
//! 2026-12-19) — for the root source that is `<top>/@`, for a subvol
//! source its own layout dir. Deepest-first (nested placeholders before
//! ancestors). The delete is guarded by `layout_check`: a placeholder must
//! be pure stage-(c) layout (empty, or holding only the nested-subvol tree
//! the layout stage created — Kyo field report 2026-12-20); anything else
//! aborts the run instead of being silently destroyed.
//!
//! Stages (e) ESP + chroot post, (f) NVRAM replay and (g) the TUI disk
//! picker land on top of this module.


//! REFACTOR phase 1 (2026-12-25): the monolithic provision_content.rs moved
//! into submodules — [`placement`] (where content lands + retargeting),
//! [`layout`] (subvolume-layout prep + redefault fixups), [`content`]
//! (run_content orchestration + partition mounts). Pure code movement —
//! behavior unchanged.

pub(crate) mod placement;
pub(crate) mod layout;
pub(crate) mod content;

// Re-exports keep the pre-split `provision_content::X` paths working for the
// items with external consumers (provision_boot.rs, cli.rs). `layout` has none.
pub(crate) use placement::{filter_baremetal_selection, place_source, placement_table, Placement};
pub(crate) use content::run_content;
