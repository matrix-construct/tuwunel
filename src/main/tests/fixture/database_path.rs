use std::{fs::remove_dir_all, path::PathBuf};

/// A boot test's database directory.
///
/// Removed on drop, best effort, so a test that panics removes it too.
pub(crate) struct DatabasePath(pub(crate) PathBuf);

impl Drop for DatabasePath {
	fn drop(&mut self) { remove_dir_all(&self.0).ok(); }
}
