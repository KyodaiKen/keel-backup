//! `keel restore` — generate a self-contained `RESTORE.sh` for one backup day.
//!
//! The generated script is the deliverable that actually gets run: on a live
//! USB image, with no keel and no internet. It wipes the chosen disk,
//! recreates the captured GPT layout (original partition GUIDs via `sfdisk`),
//! rebuilds the filesystems with their original labels and UUIDs, restores
//! the captured content (btrfs stream / squashfs / tar), puts back the
//! credentials snapshot, replays the EFI NVRAM boot entries, and does the
//! chroot post-provisioning (initramfs + boot config — distro-aware; SELinux relabel).
//!
//! Everything the script needs is read from the day dir at *generation* time
//! and inlined (the sfdisk layout as a heredoc, the partition table as
//! literal `mkfs_one` calls), so the result is one portable bash file that
//! only needs stock live-image tools (plus the optional `tools-portable`
//! bundle, per the standing offline requirement).

mod artifacts;
mod aux;
pub(crate) mod cli;
pub(crate) mod discover;
mod gen;
mod helpers;
mod model;
pub(crate) mod native;
pub(crate) mod scan;

pub use gen::generate;
pub(crate) use native::load_day;
