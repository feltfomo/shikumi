//! the boot a process runs in, which a write the cache leaves unsynced is marked with: the one
//! input the boot reaches Shikumi through, so a test can name a file of its own rather than the
//! machine's.

use std::io;
use std::path::{Path, PathBuf};

/// where the boot's identity is read from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Boot {
    at: PathBuf,
}

impl Boot {
    /// the boot of the machine this process runs on, as Linux's random driver gives it
    /// (`Documentation/admin-guide/sysctl/kernel.rst`, `random`): a UUID made anew each boot.
    pub fn host() -> Self {
        Self::at(Path::new("/proc/sys/kernel/random/boot_id"))
    }

    /// the boot a file written as `boot_id` is names.
    pub fn at(file: &Path) -> Self {
        Self {
            at: file.to_owned(),
        }
    }

    /// the boot's identity; an error where it can't be read, or reads as nothing, where a write
    /// can't be left unsynced, since nothing could tell its boot was over.
    pub fn id(&self) -> io::Result<String> {
        let read = std::fs::read_to_string(&self.at)?;
        let id = read.trim();
        if id.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{} names no boot", self.at.display()),
            ));
        }
        Ok(id.to_owned())
    }
}
