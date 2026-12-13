use std::{fs::remove_dir_all, path::PathBuf};

pub(super) struct DatabasePath(pub(super) PathBuf);

impl Drop for DatabasePath {
	fn drop(&mut self) { remove_dir_all(&self.0).ok(); }
}
