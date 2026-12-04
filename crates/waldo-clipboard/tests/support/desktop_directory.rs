//! Unique parent directory for a disposable clipboard test desktop.

use std::{fs, path::PathBuf};

pub struct DesktopDirectory(PathBuf);

impl DesktopDirectory {
    pub fn new() -> Self {
        Self(nix::unistd::mkdtemp(&std::env::temp_dir().join("wclip-XXXXXX")).unwrap())
    }

    pub fn desktop_path(&self) -> PathBuf {
        self.0.join("desktop")
    }
}

impl Drop for DesktopDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
