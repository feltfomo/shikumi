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

/// the size a short-memory row's filesystem takes for edited sessions of `edited` bytes: the
/// bound a filesystem gives sessions is a quarter of its size, and past it the owner's upkeep
/// takes them out of memory, which the row is there to show doesn't happen, so a quarter of the
/// size holds them with a tenth to spare. the reserve fails by a filler, [`filler_for`], not by
/// the size.
pub fn size_for(edited: u64) -> Result<u64, String> {
    if edited == 0 {
        return Err("the round's control kept no sessions in memory to size the row by".to_owned());
    }
    let mib = 1 << 20;
    Ok((edited.saturating_mul(4) / 10 * 11).div_ceil(mib) * mib)
}

/// what the filler takes of a filesystem with `room` so the reserve fails by [`FILLER_SHORT`]
/// and no more, leaving the edit's sessions room to grow; none where it already fails by that.
pub fn filler_for(room: Room) -> u64 {
    room.free.saturating_sub(RESERVE - FILLER_SHORT)
}

/// how far under the reserve the filler leaves the filesystem's free space.
const FILLER_SHORT: u64 = 64 << 20;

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
        shikumi_state::memory::room_at(
            &self.view().of(Path::new(MOUNT)),
            &shikumi_state::memory::Machine::host(),
        )
    }

    /// fills `bytes` of the namespace's memory filesystem with a file of the bench's own, its pages
    /// taken at once, as something else holding memory would hold them.
    pub fn fill(&self, bytes: u64) -> Result<(), String> {
        let at = self
            .view()
            .of(&Path::new(MOUNT).join("shikumi-bench-filler"));
        let file = File::create(&at).map_err(|e| format!("making {}: {e}", at.display()))?;
        rustix::fs::fallocate(&file, rustix::fs::FallocateFlags::empty(), 0, bytes)
            .map_err(|e| format!("filling {} with {bytes} bytes: {e}", at.display()))
    }

    /// the namespace as the bench reads it from outside, for as long as this lives.
    pub fn view(&self) -> View {
        View {
            holder: self.holder.id(),
        }
    }

    /// the command that reads the worktree's sessions at `sessions` inside the namespace, as
    /// [`sessions_reading`] does, through `bench`, this harness's own program, run with `bar
    /// sessions`; [`read_sessions`] reads what it printed.
    pub fn sessions_command(&self, bench: &Path, sessions: &Path) -> Result<Command, String> {
        let mut command = Command::new(bench);
        command.args(["bar", "sessions"]).arg(sessions);
        self.join(&mut command)
            .map_err(|e| format!("joining the row's namespace: {e}"))?;
        Ok(command)
    }

    /// the command that places the sessions at `sessions` in `place` inside the namespace, as
    /// [`crate::placement::plant_sessions`] does with the root it finds there, through `bench`,
    /// this harness's own program, run with `bar plant-sessions`.
    pub fn plant_command(
        &self,
        bench: &Path,
        place: &Path,
        sessions: &Path,
    ) -> Result<Command, String> {
        let mut command = Command::new(bench);
        command
            .args(["bar", "plant-sessions", "--place"])
            .arg(place)
            .arg(sessions);
        self.join(&mut command)
            .map_err(|e| format!("joining the row's namespace: {e}"))?;
        Ok(command)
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

/// the worktree's sessions at `sessions` as the command reading them sees them: what the link
/// there points to, what the user's memory root on `memory` records of the worktree, and the
/// blocks the sessions take, at each path and at each file once. a command in a row's namespace
/// calls this, so the root it finds is the one the row's builds and their owners used.
pub fn sessions_reading(
    memory: &Path,
    sessions: &Path,
) -> Result<crate::record::SessionsAfter, String> {
    use std::os::unix::fs::MetadataExt;
    let at = |e: std::io::Error| format!("reading {}: {e}", sessions.display());
    let link = match std::fs::read_link(sessions) {
        Ok(target) => Some(
            shikumi_contract::Text::new(target.to_string_lossy().into_owned())
                .map_err(|e| e.to_string())?,
        ),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidInput
            ) =>
        {
            None
        }
        Err(error) => return Err(at(error)),
    };
    let machine = shikumi_state::memory::Machine::host();
    let record = match shikumi_state::memory::Root::find_at(memory, machine) {
        Some(root) => root.sessions_record(sessions).map_err(at)?,
        None => None,
    };
    let (mut per_path, mut per_file, mut seen) = (0, 0, std::collections::HashSet::new());
    let mut pending = vec![sessions.to_owned()];
    while let Some(dir) = pending.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(at(error)),
        };
        for entry in entries {
            let entry = entry.map_err(at)?;
            let meta = entry.metadata().map_err(at)?;
            if meta.is_dir() {
                pending.push(entry.path());
            }
            let blocks = meta.blocks().saturating_mul(512);
            per_path += blocks;
            if seen.insert((meta.dev(), meta.ino())) {
                per_file += blocks;
            }
        }
    }
    Ok(crate::record::SessionsAfter {
        link,
        recorded: record
            .as_ref()
            .map(|record| crate::record::Recorded::of(record.kind)),
        recorded_bytes: record.map(|record| record.size),
        blocks_per_path_bytes: per_path,
        blocks_per_file_bytes: per_file,
    })
}

/// what a [`Private::sessions_command`] that ended as `output` read.
pub fn read_sessions(
    output: std::io::Result<std::process::Output>,
) -> Result<crate::record::SessionsAfter, String> {
    let output = output.map_err(|e| format!("reading the row's sessions in its namespace: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "reading the row's sessions in its namespace: {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("reading the row's sessions in its namespace: {e}"))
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

    // the size's bound holds the edited sessions, the filler leaves the reserve failed by its
    // margin and no more, a filesystem already that far under it takes no filler, and no
    // sessions at all are refused.
    #[test]
    fn a_short_memory_row_s_bound_holds_its_sessions_and_its_filler_fails_the_reserve() {
        let edited = 926_298_112;
        let size = size_for(edited).unwrap();
        assert!(size / 4 >= edited);
        let room = |free| Room {
            free,
            size,
            available: 20 << 30,
            total: 32 << 30,
        };
        let filler = filler_for(room(size - 494_665_728));
        let after = room(size - 494_665_728 - filler);
        assert!(!after.holds_reserve());
        assert_eq!(after.free, RESERVE - FILLER_SHORT);
        assert!(after.bound() >= edited);
        assert_eq!(filler_for(room(RESERVE - FILLER_SHORT)), 0);
        assert_eq!(
            filler_for(room(RESERVE - (1 << 20))),
            FILLER_SHORT - (1 << 20)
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
