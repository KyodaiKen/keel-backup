//! SentStream: the shared handle every streaming capture method returns.

use std::path::PathBuf;

/// Result of one sent subvolume.
#[derive(Debug, Clone)]
pub(crate) struct SentStream {
    pub snapshot: PathBuf,
    /// Raw bytes emitted by `btrfs send`.
    pub raw_bytes: u64,
    /// Compressed file size on disk.
    pub size_bytes: u64,
}
