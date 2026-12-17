//! the boot a process runs in, which a cache or a kept session's record vouches for. it's the one
//! input the boot reaches Shikumi through, so a test can name a file of its own rather than the
//! machine's.

use std::io;
use std::path::{Path, PathBuf};

/// where the boot's identity is read from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Boot {
    from: Named,
}

/// what names the boot.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Named {
    /// a file holding the boot's identity, written as Linux writes `boot_id`.
    File(PathBuf),
    /// the time the system says it booted, read where no file names the boot.
    BootTime,
    /// no boot, for a reader no binary gave its host's, which reads nothing of any machine.
    Unknown,
}

impl Boot {
    /// the boot of the machine this process runs on. Linux's random driver names it with a UUID
    /// made anew each boot (`Documentation/admin-guide/sysctl/kernel.rst`, `random`). macOS names
    /// it by the time it booted, which `kern.boottime` gives.
    pub fn host() -> Self {
        if cfg!(target_os = "linux") {
            Self::at(Path::new("/proc/sys/kernel/random/boot_id"))
        } else {
            Self {
                from: Named::BootTime,
            }
        }
    }

    /// the boot `file`, written as `boot_id` is, names.
    pub fn at(file: &Path) -> Self {
        Self {
            from: Named::File(file.to_owned()),
        }
    }

    /// no boot, whose identity is never known, so nothing vouches by its stats under it.
    pub fn unknown() -> Self {
        Self {
            from: Named::Unknown,
        }
    }

    /// the boot's identity. it's an error where it can't be read, or reads as nothing, since then
    /// nothing could tell its boot was over, so nothing written in it vouches by its stats.
    pub fn id(&self) -> io::Result<String> {
        match &self.from {
            Named::File(at) => {
                let read = std::fs::read_to_string(at)?;
                let id = read.trim();
                if id.is_empty() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("{} names no boot", at.display()),
                    ));
                }
                Ok(id.to_owned())
            }
            Named::BootTime => boot_time(),
            Named::Unknown => Err(io::Error::new(io::ErrorKind::NotFound, "no boot was given")),
        }
    }
}

/// the time macOS says it booted.
#[cfg(target_os = "macos")]
fn boot_time() -> io::Result<String> {
    let mut time = std::mem::MaybeUninit::<libc::timeval>::zeroed();
    let mut size = std::mem::size_of::<libc::timeval>();
    // SAFETY: the name is NUL-terminated, and the buffer is a timeval of the size given, which
    // `kern.boottime` writes whole.
    let read = unsafe {
        libc::sysctlbyname(
            c"kern.boottime".as_ptr(),
            time.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if read != 0 {
        return Err(io::Error::last_os_error());
    }
    if size != std::mem::size_of::<libc::timeval>() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("kern.boottime gave {size} bytes, not a timeval"),
        ));
    }
    // SAFETY: the buffer was zeroed and sysctl filled it, so it holds a timeval.
    let time = unsafe { time.assume_init() };
    Ok(format!("{}.{:06}", time.tv_sec, time.tv_usec))
}

/// other systems name no boot, so nothing written in an earlier run vouches by its stats.
#[cfg(not(target_os = "macos"))]
fn boot_time() -> io::Result<String> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "this system names no boot",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    // a planted file names the boot its text gives, trimmed as Linux's has a newline. an empty one
    // or a missing one names none.
    #[test]
    fn a_file_names_the_boot_its_text_gives() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("boot_id");
        std::fs::write(&file, "abc\n").unwrap();
        assert_eq!(Boot::at(&file).id().unwrap(), "abc");
        std::fs::write(&file, "\n").unwrap();
        assert!(Boot::at(&file).id().is_err());
        assert!(Boot::at(&dir.path().join("missing")).id().is_err());
    }
}
