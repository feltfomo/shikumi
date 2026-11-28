//! a memory filesystem of the bench's own, for a row that has to start a build with less free
//! there than the reserve: a holder process in a user and mount namespace of its own, a memory
//! filesystem of the row's size mounted over /dev/shm there, which every command of the row joins
//! before it execs. the machine's /dev/shm, and every other user of it, never sees the row.

use std::fs::File;
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use shikumi_state::memory::{MOUNT, RESERVE, Room};

/// the holder, found on the PATH: `cat` with its stdin a pipe the bench holds runs until the
/// bench closes it.
const HOLDER: &str = "cat";

/// a memory filesystem of its own, held open until it's dropped.
#[derive(Debug)]
pub struct Private {
    holder: Child,
    user: File,
    mount: File,
}

/// the size a short-memory row's filesystem takes for sessions of `sessions` bytes: the reserve
/// and half the sessions, so the reserve holds as the row's cold build starts, on an empty
/// filesystem, and not once its sessions are there. none where the sessions wouldn't fit the
/// bound such a filesystem gives them, a quarter of its size, since past it the owner's upkeep
/// would take them out of memory, which the row is there to show doesn't happen.
pub fn size_for(sessions: u64) -> Result<u64, String> {
    if sessions == 0 {
        return Err(
            "the round's cold build kept no sessions in memory to size the row by".to_owned(),
        );
    }
    let mib = 1 << 20;
    let size = (RESERVE + sessions / 2).div_ceil(mib) * mib;
    if size / 4 < sessions {
        return Err(format!(
            "sessions of {sessions} bytes don't fit the bound of a {size}-byte memory filesystem, \
             a quarter of it, which the reserve and half of them make"
        ));
    }
    Ok(size)
}

impl Private {
    /// a namespace with a memory filesystem of `size` bytes over /dev/shm, its holder started.
    pub fn start(size: u64) -> Result<Self, String> {
        let mut command = Command::new(HOLDER);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        shikumi_testing::with_memory(&mut command, size);
        // spawn returns once the holder has execed, so its namespace is made by then.
        let holder = command.spawn().map_err(|e| {
            format!("starting {HOLDER} in a namespace with a {size}-byte memory filesystem: {e}")
        })?;
        let open = |kind: &str| {
            let path = format!("/proc/{}/ns/{kind}", holder.id());
            File::open(&path).map_err(|e| format!("opening {path}: {e}"))
        };
        let (user, mount) = match (open("user"), open("mnt")) {
            (Ok(user), Ok(mount)) => (user, mount),
            (Err(error), _) | (_, Err(error)) => {
                let mut holder = holder;
                drop(holder.stdin.take());
                let _ = holder.wait();
                return Err(error);
            }
        };
        Ok(Self {
            holder,
            user,
            mount,
        })
    }

    /// what the namespace's memory filesystem and the machine have free now, read through the
    /// holder's view of it.
    pub fn room(&self) -> Option<Room> {
        shikumi_state::memory::room_at(&self.view().of(Path::new(MOUNT)))
    }

    /// the namespace as the bench reads it from outside, for as long as this lives.
    pub fn view(&self) -> View {
        View {
            holder: self.holder.id(),
        }
    }

    /// has `command` join the namespace before it execs, as its root, who is the user outside.
    /// the hook owns copies of the namespace's descriptors, so they're open in the child however
    /// long `command` outlives this borrow.
    pub fn join(&self, command: &mut Command) -> std::io::Result<()> {
        use std::os::unix::process::CommandExt;
        let (user, mount): (OwnedFd, OwnedFd) = (
            self.user.try_clone()?.into(),
            self.mount.try_clone()?.into(),
        );
        let hook = move || {
            use rustix::thread::{LinkNameSpaceType, move_into_link_name_space};
            move_into_link_name_space(user.as_fd(), Some(LinkNameSpaceType::User))?;
            move_into_link_name_space(mount.as_fd(), Some(LinkNameSpaceType::Mount))?;
            Ok(())
        };
        // SAFETY: the hook runs between fork and exec and makes only setns calls on descriptors
        // it owns, made before the fork, which allocate nothing and are async-signal-safe.
        unsafe { command.pre_exec(hook) };
        Ok(())
    }
}

/// the namespace's files, read from outside it through its holder's root, which shows the
/// holder's mounts: outside, a path in its memory filesystem names the machine's.
#[derive(Debug, Clone, Copy)]
pub struct View {
    holder: u32,
}

impl View {
    /// `path`, a path in the namespace, as the bench reaches it.
    fn of(self, path: &Path) -> PathBuf {
        let mut at = PathBuf::from(format!("/proc/{}/root", self.holder));
        at.push(path.strip_prefix("/").unwrap_or(path));
        at
    }

    /// where the bench reads what `link`, a link one of the row's commands may have made, points
    /// to, and whether that's in the namespace's memory filesystem: through the holder's root
    /// where it is, and `link` itself otherwise, a directory or nothing at all included.
    pub fn outside(self, link: &Path) -> std::io::Result<(PathBuf, bool)> {
        match std::fs::read_link(link) {
            Ok(target) if target.starts_with(MOUNT) => Ok((self.of(&target), true)),
            Ok(_) => Ok((link.to_owned(), false)),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidInput
                ) =>
            {
                Ok((link.to_owned(), false))
            }
            Err(error) => Err(error),
        }
    }
}

impl Drop for Private {
    /// the namespace and its filesystem go once the holder and every process that joined them
    /// have exited, so a row's owners still landing keep it until they're done.
    fn drop(&mut self) {
        drop(self.holder.stdin.take());
        let _ = self.holder.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // the size holds the reserve on an empty filesystem and doesn't once the sessions are in
    // it, and the sessions fit a quarter of it; sessions too large for both are refused by
    // name, and none at all are refused.
    #[test]
    fn a_short_memory_size_holds_the_reserve_only_while_the_sessions_are_out() {
        let sessions = 475_259_056;
        let size = size_for(sessions).unwrap();
        assert!(size >= RESERVE);
        assert!(size - sessions < RESERVE);
        assert!(size / 4 >= sessions);
        assert!(
            size_for(RESERVE)
                .unwrap_err()
                .contains("don't fit the bound")
        );
        assert!(size_for(0).is_err());
    }

    // a command that joins the namespace sees its memory filesystem, not the machine's, and
    // runs as root there; the room read through the holder is that filesystem's.
    #[test]
    fn a_joined_command_sees_the_namespace_s_memory_filesystem() {
        let size = 64 << 20;
        let private = Private::start(size).unwrap();
        assert_eq!(private.room().map(|room| room.size), Some(size));
        let mut command = Command::new("sh");
        command.args(["-c", "id -u && stat -f -c %b,%S /dev/shm"]);
        private.join(&mut command).unwrap();
        let output = command.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let said = String::from_utf8(output.stdout).unwrap();
        let mut lines = said.lines();
        assert_eq!(lines.next(), Some("0"));
        let (blocks, block) = lines.next().unwrap().split_once(',').unwrap();
        let bytes = blocks.parse::<u64>().unwrap() * block.parse::<u64>().unwrap();
        assert_eq!(bytes, size, "the joined command saw another /dev/shm");
    }
}
