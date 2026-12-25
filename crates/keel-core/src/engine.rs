//! Backup-method engines: how each source kind is actually captured.
//!
//! Every streaming method counts real raw bytes through the pipe and polls the
//! output file for the compressed size (no `pv` needed). Shared helpers live in
//! `proc` (subprocess plumbing), `time` (naming/timestamps) and `format` (display).

mod capture;
pub mod cleanup;
mod format;
mod pgdump;
mod podman;
pub(crate) mod proc;
mod send;
mod squashfs;
mod stream;
mod systemd;
mod tar;
mod time;

pub use capture::*;
pub use format::*;
pub(crate) use pgdump::*;
pub(crate) use podman::*;
pub use send::*;
pub(crate) use squashfs::*;
pub(crate) use stream::*;
pub use systemd::*;
pub(crate) use tar::*;
pub use time::*;
