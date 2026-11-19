//! the user's memory root kept: what serves nothing is removed, a worktree's sessions are
//! measured, and the user's worktrees are kept within the root's bound, as a worktree's ingest
//! owner's last work. what of it holds the user's build lock, what runs beside builds, and why, is
//! in docs/explanation/architecture.md, under The memory root.
//!
//! a copied slot checks each source file against the stats it was kept with, before the copy and
//! again after it.

use std::io;
use std::path::{Path, PathBuf};

use shikumi_state::memory::{Direction, Kind, Record, Room, Root};

use crate::lane::Lane;
use crate::warm;

/// what sees an upkeep's copy reach each file; nothing does but a test.
trait Watch {
    /// a slot's file at `source` checked against what was kept, about to be copied.
    fn copying(&self, _source: &Path) {}
}

#[derive(Debug)]
struct Unwatched;

impl Watch for Unwatched {}

/// how long the upkeep waits for a gap in the user's builds each time it needs the build lock
/// whole, before it leaves its work to a later owner: each build holds the lock for its whole run,
/// so builds that overlap leave a worker that blocks no gap at all, and an owner kept waiting
/// keeps every wait for its worktree's owners waiting too.
const GAP: std::time::Duration = std::time::Duration::from_secs(1);

/// runs `work` with the user's build lock held whole, if the user's builds leave a gap within
/// [`GAP`].
fn in_gap<R>(lane: &Lane, work: impl FnOnce() -> io::Result<R>) -> io::Result<R> {
    lane.chunk_within(GAP, work)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "the user's builds left no gap to take the build lock in; a later owner does this",
        )
    })
}

/// keeps the user's memory root for the owner of the worktree whose sessions directory is
/// `sessions`, and returns what went wrong, which costs memory or speed and fails nothing. it
/// blocks. an upkeep another owner is running does the work instead.
pub fn upkeep(sessions: &Path) -> Vec<String> {
    keep(sessions, &Unwatched)
}

/// [`upkeep`], its copy seen by `watch`.
fn keep(sessions: &Path, watch: &dyn Watch) -> Vec<String> {
    let Some(root) = Root::find() else {
        return Vec::new();
    };
    let mut warnings = Vec::new();
    let _upkeep = match root.upkeep() {
        Ok(Some(held)) => held,
        Ok(None) => return warnings,
        Err(error) => {
            warnings.push(format!("taking the memory root's upkeep: {error}"));
            return warnings;
        }
    };
    let lane = Lane::new(root.building_turns());
    let steps: [(&str, &dyn Fn() -> io::Result<()>); 3] = [
        ("removing what nothing uses from the memory root", &|| {
            sweep(&root, &lane)
        }),
        ("measuring the worktree's sessions", &|| {
            measure(&root, sessions)
        }),
        (
            "keeping the user's worktrees within their memory bound",
            &|| bound(&root, &lane, watch, sessions),
        ),
    ];
    for (what, step) in steps {
        if let Err(error) = step() {
            warnings.push(format!("{what}: {error}"));
            // builds that left no gap now likely leave none for the next step either.
            if error.kind() == io::ErrorKind::TimedOut {
                break;
            }
        }
    }
    warnings
}

/// takes what serves nothing out of use with the build lock held, and removes it beside builds,
/// since nothing can reach it once it's renamed aside.
fn sweep(root: &Root, lane: &Lane) -> io::Result<()> {
    let going = in_gap(lane, || root.orphans())?;
    for dir in going {
        shikumi_tree::remove_tree(&dir)?;
    }
    Ok(())
}

/// where the worktree's sessions are now: behind its link, or at its path.
fn sessions_at(sessions: &Path) -> PathBuf {
    std::fs::read_link(sessions).unwrap_or_else(|_| sessions.to_owned())
}

/// writes the bytes the worktree's sessions take where they are into its record. it only reads,
/// beside builds: a size read while a build keeps a session is off by that session until the
/// next upkeep measures again.
fn measure(root: &Root, sessions: &Path) -> io::Result<()> {
    let mut size = 0;
    for found in Walk::new(&sessions_at(sessions)) {
        size += found?.1.blocks;
    }
    root.set_size(sessions, size)
}

/// what the bound does for one owner's upkeep.
#[derive(Debug)]
struct Kept {
    /// the worktrees in memory to take out, least recently built last.
    out: Vec<Record>,
    /// the owner's own worktree on disk, to move in.
    moving_in: Option<Record>,
}

/// which worktrees the bound keeps in memory, for the owner of the worktree at `sessions`: the
/// most recently built first, each while the sizes kept so far and its own fit, counting the
/// worktrees in memory and the owner's own, wherever it is. another worktree on disk claims
/// nothing until its own owner runs. what's in memory past the bound on its own goes out; what
/// would go out only to make room for the owner's worktree goes only if its move in would then
/// pass [`Room::lands`].
fn kept_within(mut records: Vec<Record>, bound: u64, room: Room, sessions: &Path) -> Kept {
    records.retain(|record| record.kind == Kind::Memory || record.sessions == sessions);
    records.sort_by(|a, b| {
        b.built
            .cmp(&a.built)
            .then_with(|| a.sessions.cmp(&b.sessions))
    });
    let fitting = |records: &[Record]| {
        let mut total = 0u64;
        let mut kept = Kept {
            out: Vec::new(),
            moving_in: None,
        };
        for record in records {
            let fits = total.saturating_add(record.size) <= bound;
            if fits {
                total += record.size;
            }
            match (record.kind, fits) {
                (Kind::Memory, false) => kept.out.push(record.clone()),
                (Kind::Disk(_), true) => kept.moving_in = Some(record.clone()),
                _ => {}
            }
        }
        kept
    };
    let with_owner = fitting(&records);
    if let Some(moving_in) = &with_owner.moving_in {
        let freed = with_owner.out.iter().map(|record| record.size).sum();
        if room.lands(freed, moving_in.size) {
            return with_owner;
        }
    }
    records.retain(|record| record.kind == Kind::Memory);
    fitting(&records)
}

fn bound(root: &Root, lane: &Lane, watch: &dyn Watch, sessions: &Path) -> io::Result<()> {
    let Some(room) = root.room() else {
        return Ok(());
    };
    let kept = kept_within(root.records()?, room.bound(), room, sessions);
    for record in kept.out {
        relocate(root, lane, watch, &record, Direction::Out)?;
    }
    let Some(record) = kept.moving_in else {
        return Ok(());
    };
    if root.room().is_some_and(|room| room.lands(0, record.size)) {
        relocate(root, lane, watch, &record, Direction::In)?;
    }
    Ok(())
}

/// copies a worktree's sessions `direction` and puts the copy in their place, if no build of the
/// worktree started meanwhile; then removes whichever of the two lost, which no build can reach.
fn relocate(
    root: &Root,
    lane: &Lane,
    watch: &dyn Watch,
    record: &Record,
    direction: Direction,
) -> io::Result<()> {
    let (from, to) = root.move_ends(&record.sessions, direction);
    shikumi_tree::remove_tree(&to)?;
    in_gap(lane, || shikumi_state::memory::make(&to))?;
    copy(watch, &from, &to)?;
    let landed = match in_gap(lane, || {
        root.land(&record.sessions, direction, record.built)
    }) {
        Ok(landed) => landed,
        Err(error) => {
            shikumi_tree::remove_tree(&to)?;
            return Err(error);
        }
    };
    shikumi_tree::remove_tree(landed.as_deref().unwrap_or(&to))
}

/// copies every slot of the sessions directory `from` into `to`, beside builds, each with its
/// stats recorded for the copy. a slot whose source changed since it was kept, or changes while
/// it's copied, or that a run left lent, isn't copied, and costs its key a seed from the store.
fn copy(watch: &dyn Watch, from: &Path, to: &Path) -> io::Result<()> {
    let slots: Vec<String> = std::fs::read_dir(from)?
        .filter_map(|entry| {
            let name = entry.ok()?.file_name().into_string().ok()?;
            warm::is_slot(&name).then_some(name)
        })
        .collect();
    let clock = warm::clock_in(to)?;
    for key in slots {
        let Some(mut slot) = SlotCopy::begin(&from.join(&key), &to.join(&key))? else {
            continue;
        };
        for found in Walk::new(&slot.session) {
            let (path, entry) = found?;
            if !slot.step(&path, &entry, watch)? {
                break;
            }
        }
        slot.land(&clock)?;
    }
    Ok(())
}

/// one slot's copy in progress: each file is checked against the stats the source was kept with
/// before it's copied and again after, and the copy's stat taken once it's written, so landing the
/// slot needs neither walked again.
struct SlotCopy {
    source: PathBuf,
    /// the source's session, which the copy walks.
    session: PathBuf,
    copied: PathBuf,
    kept: shikumi_stat::StatCache<shikumi_stat::Nothing>,
    state: Copying,
}

/// how a slot's copy stands.
enum Copying {
    /// every file so far read as it was kept: how many, and each file of the copy, relative to
    /// its session, with the stat taken once it was written.
    AsKept {
        seen: usize,
        stats: Vec<(String, shikumi_stat::Stat)>,
    },
    /// a file didn't, so the slot isn't landed.
    Changed,
}

impl SlotCopy {
    /// the copy of the slot `source` into `copied`, none for a slot a run left lent or that has
    /// no session.
    fn begin(source: &Path, copied: &Path) -> io::Result<Option<Self>> {
        let lent = [warm::SEED, warm::NAR]
            .iter()
            .any(|name| std::fs::symlink_metadata(source.join(name)).is_ok());
        let session = source.join(warm::SESSION);
        if lent || !session.is_dir() {
            return Ok(None);
        }
        std::fs::create_dir_all(copied.join(warm::SESSION))?;
        Ok(Some(Self {
            source: source.to_owned(),
            session,
            copied: copied.to_owned(),
            kept: warm::stats(source),
            state: Copying::AsKept {
                seen: 0,
                stats: Vec::new(),
            },
        }))
    }

    /// copies the entry at `path` in the source's session, checking a file against what was
    /// kept before the copy, and its source against the same stat after it; says whether the slot
    /// still reads as kept, past which nothing more of it is worth copying.
    fn step(&mut self, path: &Path, entry: &Entry, watch: &dyn Watch) -> io::Result<bool> {
        let Copying::AsKept { seen, stats } = &mut self.state else {
            return Ok(false);
        };
        let relative = path
            .strip_prefix(&self.session)
            .expect("a walk of the session hands out what's in it");
        let target = self.copied.join(warm::SESSION).join(relative);
        if entry.kind == EntryKind::Directory {
            // the walk hands out a directory before what's in it.
            std::fs::create_dir(&target)?;
            return Ok(true);
        }
        let name = relative.to_string_lossy();
        *seen += 1;
        if !self.kept.holds_one(&self.session, &name, &entry.stat)? {
            self.state = Copying::Changed;
            return Ok(false);
        }
        watch.copying(path);
        match entry.kind {
            EntryKind::Link => std::os::unix::fs::symlink(std::fs::read_link(path)?, &target)?,
            _ => {
                std::fs::copy(path, &target)?;
            }
        }
        // the copy runs beside builds: a write to the source while it was read moves its ctime,
        // so a source whose stat isn't the one the check passed may have been copied half
        // written. a write after this leaves a copy of the version that was kept.
        let after = std::fs::symlink_metadata(path).map(|meta| shikumi_stat::Stat::of(&meta));
        if after.ok() != Some(entry.stat) {
            self.state = Copying::Changed;
            return Ok(false);
        }
        let stat = shikumi_stat::Stat::of(&std::fs::symlink_metadata(&target)?);
        stats.push((name.into_owned(), stat));
        Ok(true)
    }

    /// records the copy's stats once every file the source was kept with was copied as it was,
    /// with the source's time of last use, which bounds the sessions directory by; removes the
    /// copy otherwise.
    fn land(self, clock: &shikumi_stat::Clock) -> io::Result<()> {
        let Copying::AsKept { seen, mut stats } = self.state else {
            return shikumi_tree::remove_tree(&self.copied);
        };
        if seen != self.kept.len() {
            return shikumi_tree::remove_tree(&self.copied);
        }
        stats.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
        warm::record_listed(&self.copied, clock, &stats)?;
        let used = std::fs::metadata(self.source.join(warm::STATS))?.modified()?;
        std::fs::File::options()
            .write(true)
            .open(self.copied.join(warm::STATS))?
            .set_modified(used)
    }
}

/// what a walk found at an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    Directory,
    File,
    Link,
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    kind: EntryKind,
    /// the bytes the entry takes on its filesystem.
    blocks: u64,
    /// what `lstat` said of it.
    stat: shikumi_stat::Stat,
}

/// the entries below `top`, by their paths, a directory before what's in it. each directory on
/// the walk's way down is read as the walk goes, by the listing it keeps open, so handing out an
/// entry reads one name whatever a directory's width. links aren't followed, and a tree that's
/// gone has none.
#[derive(Debug)]
struct Walk {
    /// each directory from `top` down to the one being read, by its listing; the top's, before the
    /// walk starts, is opened on the first entry asked for.
    open: Vec<std::fs::ReadDir>,
    top: Option<PathBuf>,
}

impl Walk {
    fn new(top: &Path) -> Self {
        Self {
            open: Vec::new(),
            top: Some(top.to_owned()),
        }
    }

    /// the next entry and what it is, none once every one was handed out.
    fn found(&mut self) -> io::Result<Option<(PathBuf, Entry)>> {
        use std::os::unix::fs::MetadataExt;
        if let Some(top) = self.top.take() {
            match std::fs::read_dir(&top) {
                Ok(listed) => self.open.push(listed),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        while let Some(listing) = self.open.last_mut() {
            let Some(entry) = listing.next() else {
                self.open.pop();
                continue;
            };
            let entry = entry?;
            let meta = match entry.metadata() {
                Ok(meta) => meta,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            let path = entry.path();
            let kind = if meta.is_dir() {
                match std::fs::read_dir(&path) {
                    Ok(listed) => self.open.push(listed),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error),
                }
                EntryKind::Directory
            } else if meta.file_type().is_symlink() {
                EntryKind::Link
            } else {
                EntryKind::File
            };
            let found = Entry {
                kind,
                blocks: meta.blocks().saturating_mul(512),
                stat: shikumi_stat::Stat::of(&meta),
            };
            return Ok(Some((path, found)));
        }
        Ok(None)
    }
}

impl Iterator for Walk {
    type Item = io::Result<(PathBuf, Entry)>;

    fn next(&mut self) -> Option<Self::Item> {
        self.found().transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shikumi_state::StateDir;
    use shikumi_state::memory::{GOING, LEFT, Left, Work, place};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    /// how long a step of the upkeep the test waits for may take before the test fails naming it.
    const WAIT: Duration = Duration::from_secs(60);

    /// the size of the memory filesystem the namespace tests mount: the reserve's 2 GiB has to be
    /// free for a move in, and a size only caps what's written, so it costs no memory.
    const MEMORY: u64 = 4 << 30;

    /// a key's name, as a slot is named.
    fn key(n: u8) -> String {
        format!("{n:064x}")
    }

    /// makes the slot of `key` in `sessions` hold a session of `files` files of a KiB each, and
    /// records its stats as a keep does.
    fn slot(sessions: &Path, key: &str, files: usize) {
        let slot = sessions.join(key);
        let session = slot.join(warm::SESSION).join("crate").join("s-1");
        std::fs::create_dir_all(&session).unwrap();
        for n in 0..files {
            std::fs::write(session.join(format!("f{n}")), [n as u8; 1024]).unwrap();
        }
        warm::record(&slot, &warm::clock_in(sessions).unwrap()).unwrap();
    }

    /// whether the slot of `key` in `sessions` holds what its stats say, as a seed checks it.
    fn checks_out(sessions: &Path, key: &str) -> bool {
        let slot = sessions.join(key);
        let session = slot.join(warm::SESSION);
        warm::files(&session)
            .and_then(|listed| warm::stats(&slot).holds(&session, &listed))
            .unwrap_or(false)
    }

    fn in_memory(sessions: &Path) -> bool {
        std::fs::symlink_metadata(sessions).is_ok_and(|meta| meta.file_type().is_symlink())
    }

    fn kind(root: &Root, sessions: &Path) -> Kind {
        root.records()
            .unwrap()
            .into_iter()
            .find(|record| record.sessions == sessions)
            .expect("the worktree has a record")
            .kind
    }

    /// two worktrees placed in the namespace's memory root, `old` and then `owner`, each with
    /// slots of `files` files.
    struct Two {
        _directory: tempfile::TempDir,
        root: Root,
        old: PathBuf,
        owner: PathBuf,
    }

    impl Two {
        fn new(files: usize) -> Self {
            let directory = tempfile::tempdir().unwrap();
            let root = Root::find().expect("the namespace mounts a memory filesystem");
            let state = StateDir::new(directory.path().join("state"));
            let worktree = |name: &str| directory.path().join(name).join(".shikumi/roots/sessions");
            let (old, owner) = (worktree("old"), worktree("owner"));
            for sessions in [&old, &owner] {
                let building = root.building().unwrap();
                let placed = place(Some((&root, building)), &state, sessions).unwrap();
                assert!(
                    matches!(placed.work, Work::InMemory { .. }),
                    "a worktree wasn't put in memory: the machine needs {} MiB available",
                    shikumi_state::memory::RESERVE >> 20
                );
                slot(sessions, &key(1), files);
                slot(sessions, &key(2), 2);
            }
            Self {
                _directory: directory,
                root,
                old,
                owner,
            }
        }
    }

    // past the bound the least recently built worktree is taken out to disk, its sessions still
    // checking out there; its own owner moves it back once it fits, and they check out in memory.
    #[test]
    fn the_bound_takes_the_oldest_out_and_its_owner_moves_it_back() {
        shikumi_testing::passes_with_memory(
            "upkeep::tests::the_bound_takes_the_oldest_out_and_its_owner_moves_it_back_inside",
            MEMORY,
        );
    }

    #[test]
    #[ignore = "run in a namespace of its own by the_bound_takes_the_oldest_out_and_its_owner_moves_it_back"]
    fn the_bound_takes_the_oldest_out_and_its_owner_moves_it_back_inside() {
        let two = Two::new(3);
        let bound = two.root.room().unwrap().bound();
        two.root.set_size(&two.old, bound).unwrap();
        assert_eq!(upkeep(&two.owner), Vec::<String>::new());
        assert!(
            !in_memory(&two.old),
            "the oldest worktree stayed in memory past the bound"
        );
        assert_eq!(kind(&two.root, &two.old), Kind::Disk(Left::Bound));
        assert!(checks_out(&two.old, &key(1)) && checks_out(&two.old, &key(2)));
        assert!(in_memory(&two.owner), "the owner's worktree was taken out");
        assert_eq!(upkeep(&two.old), Vec::<String>::new());
        assert!(
            in_memory(&two.old),
            "its owner didn't move it back once it fit"
        );
        assert_eq!(kind(&two.root, &two.old), Kind::Memory);
        assert!(checks_out(&two.old, &key(1)) && checks_out(&two.old, &key(2)));
        assert!(
            !shikumi_state::beside(&two.old, LEFT).exists(),
            "the sessions it left on disk stayed"
        );
    }

    // a deleted worktree's sessions in memory go with any owner's upkeep after it, whatever they
    // held, and the worktree that's still there keeps its own.
    #[test]
    fn a_deleted_worktree_s_memory_goes_with_the_next_upkeep() {
        shikumi_testing::passes_with_memory(
            "upkeep::tests::a_deleted_worktree_s_memory_goes_with_the_next_upkeep_inside",
            MEMORY,
        );
    }

    #[test]
    #[ignore = "run in a namespace of its own by a_deleted_worktree_s_memory_goes_with_the_next_upkeep"]
    fn a_deleted_worktree_s_memory_goes_with_the_next_upkeep_inside() {
        let two = Two::new(20);
        let home = two.root.home_of(&two.old);
        assert!(home.is_dir());
        let worktree = two.old.ancestors().nth(3).unwrap().to_owned();
        shikumi_tree::remove_tree(&worktree).unwrap();
        assert_eq!(upkeep(&two.owner), Vec::<String>::new());
        assert!(
            !home.exists(),
            "the deleted worktree's sessions stayed in memory"
        );
        let going = std::fs::read_dir(two.root.dir())
            .unwrap()
            .filter(|entry| {
                entry
                    .as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(GOING)
            })
            .count();
        assert_eq!(going, 0, "what the sweep took out stayed");
        assert!(in_memory(&two.owner) && checks_out(&two.owner, &key(1)));
    }

    /// a move out of the oldest of two worktrees, each slot of `files` files, by the owner's
    /// upkeep, with `watch` seeing it: what the tests below drive.
    fn move_out(files: usize, watch: &dyn Watch) -> Two {
        let two = Two::new(files);
        let bound = two.root.room().unwrap().bound();
        two.root.set_size(&two.old, bound).unwrap();
        assert_eq!(keep(&two.owner, watch), Vec::<String>::new());
        assert!(!in_memory(&two.old), "the oldest worktree didn't move out");
        two
    }

    // a move's copy never holds the user's build lock: no copy step runs while the upkeep holds
    // it whole, so a build that asks during the copy waits for none of it.
    #[test]
    fn a_copy_step_never_holds_the_build_lock() {
        shikumi_testing::passes_with_memory(
            "upkeep::tests::a_copy_step_never_holds_the_build_lock_inside",
            MEMORY,
        );
    }

    #[test]
    #[ignore = "run in a namespace of its own by a_copy_step_never_holds_the_build_lock"]
    fn a_copy_step_never_holds_the_build_lock_inside() {
        /// each copy step, by whether the build lock was held whole as it ran: a look at it that
        /// waits for nothing finds it held.
        struct CopySteps {
            building: shikumi_state::turns::Turns,
            under_lock: AtomicU64,
            off_lock: AtomicU64,
        }
        impl Watch for CopySteps {
            fn copying(&self, _source: &Path) {
                let free = self
                    .building
                    .whole_within(Duration::ZERO)
                    .unwrap()
                    .is_some();
                let count = if free {
                    &self.off_lock
                } else {
                    &self.under_lock
                };
                count.fetch_add(1, Ordering::SeqCst);
            }
        }
        let steps = CopySteps {
            building: Root::find().unwrap().building_turns(),
            under_lock: AtomicU64::new(0),
            off_lock: AtomicU64::new(0),
        };
        move_out(20, &steps);
        assert_eq!(
            steps.under_lock.load(Ordering::SeqCst),
            0,
            "copy steps ran with the build lock held"
        );
        assert!(
            steps.off_lock.load(Ordering::SeqCst) > 0,
            "nothing was copied"
        );
    }

    // a slot a build writes to while it's being copied, between the file's check and its copy,
    // is discarded, not landed, and seeds again from the store; the slot nothing wrote to lands
    // and checks out.
    #[test]
    fn a_slot_written_mid_copy_is_discarded() {
        shikumi_testing::passes_with_memory(
            "upkeep::tests::a_slot_written_mid_copy_is_discarded_inside",
            MEMORY,
        );
    }

    #[test]
    #[ignore = "run in a namespace of its own by a_slot_written_mid_copy_is_discarded"]
    fn a_slot_written_mid_copy_is_discarded_inside() {
        #[derive(Debug, Default)]
        struct Writes(std::sync::Mutex<Option<PathBuf>>);
        impl Watch for Writes {
            fn copying(&self, source: &Path) {
                let mut written = self.0.lock().unwrap();
                if written.is_none() && source.to_string_lossy().contains(&key(1)) {
                    std::fs::OpenOptions::new()
                        .append(true)
                        .open(source)
                        .and_then(|mut file| std::io::Write::write_all(&mut file, b"a build's"))
                        .unwrap();
                    *written = Some(source.to_owned());
                }
            }
        }
        let writes = Writes::default();
        let two = move_out(3, &writes);
        assert!(
            writes.0.lock().unwrap().is_some(),
            "the test never wrote mid-copy"
        );
        assert!(
            !two.old.join(key(1)).exists(),
            "a slot written mid-copy landed on disk"
        );
        assert!(checks_out(&two.old, &key(2)));
    }

    // a copy step that stalls, as a write can for as long as the filesystem takes, doesn't hold
    // a build that starts meanwhile: the step holds until the test lets it go, which it does only
    // once the build has the build lock.
    #[test]
    fn a_stalled_copy_step_doesn_t_hold_a_starting_build() {
        shikumi_testing::passes_with_memory(
            "upkeep::tests::a_stalled_copy_step_doesn_t_hold_a_starting_build_inside",
            MEMORY,
        );
    }

    #[test]
    #[ignore = "run in a namespace of its own by a_stalled_copy_step_doesn_t_hold_a_starting_build"]
    fn a_stalled_copy_step_doesn_t_hold_a_starting_build_inside() {
        use std::sync::atomic::AtomicBool;
        #[derive(Debug, Default)]
        struct Stalls {
            stalling: AtomicBool,
            released: AtomicBool,
        }
        impl Watch for Stalls {
            fn copying(&self, _source: &Path) {
                if !self.stalling.swap(true, Ordering::SeqCst) {
                    let released = || self.released.load(Ordering::SeqCst);
                    assert!(
                        shikumi_testing::within(WAIT, released),
                        "the test never let the stalled copy step go"
                    );
                }
            }
        }
        let stalls = Stalls::default();
        let got_in = AtomicBool::new(false);
        let two = Two::new(3);
        let bound = two.root.room().unwrap().bound();
        two.root.set_size(&two.old, bound).unwrap();
        std::thread::scope(|scope| {
            let running = scope.spawn(|| keep(&two.owner, &stalls));
            assert!(
                shikumi_testing::within(WAIT, || stalls.stalling.load(Ordering::SeqCst)),
                "the copy never reached a file"
            );
            let building = scope.spawn(|| {
                let building = two.root.building().unwrap();
                got_in.store(true, Ordering::SeqCst);
                building
            });
            let in_time = shikumi_testing::within(WAIT, || got_in.load(Ordering::SeqCst));
            stalls.released.store(true, Ordering::SeqCst);
            drop(building.join().unwrap());
            assert!(
                in_time,
                "a starting build waited for a stalled copy step to end"
            );
            assert_eq!(running.join().unwrap(), Vec::<String>::new());
        });
    }

    // an upkeep doesn't block behind builds that hold the build lock back to back, which leave a
    // blocking upkeep no gap: with a build holding it throughout, the upkeep returns, saying it
    // found no gap, and moves nothing.
    #[test]
    fn an_upkeep_returns_while_a_build_holds_on_throughout() {
        shikumi_testing::passes_with_memory(
            "upkeep::tests::an_upkeep_returns_while_a_build_holds_on_throughout_inside",
            MEMORY,
        );
    }

    #[test]
    #[ignore = "run in a namespace of its own by an_upkeep_returns_while_a_build_holds_on_throughout"]
    fn an_upkeep_returns_while_a_build_holds_on_throughout_inside() {
        let two = Two::new(3);
        let bound = two.root.room().unwrap().bound();
        two.root.set_size(&two.old, bound).unwrap();
        let building = two.root.building().unwrap();
        std::thread::scope(|scope| {
            let running = scope.spawn(|| upkeep(&two.owner));
            let returned = shikumi_testing::within(WAIT, || running.is_finished());
            // let a blocked upkeep go, so the test ends either way.
            drop(building);
            let warnings = running.join().unwrap();
            assert!(returned, "the upkeep blocked behind a build that held on");
            assert!(
                warnings.iter().any(|warning| warning.contains("no gap")),
                "{warnings:?}"
            );
        });
        assert!(
            in_memory(&two.old),
            "the upkeep moved a worktree without the lock"
        );
    }

    fn record(name: &str, kind: Kind, built: u64, size: u64) -> Record {
        Record {
            sessions: PathBuf::from(name),
            kind,
            built,
            size,
        }
    }

    // the bound keeps the most recently built worktrees whose sizes fit, takes out those in
    // memory that don't, and moves the owner's worktree in once it's among those that fit.
    #[test]
    fn the_bound_keeps_the_most_recently_built_that_fit() {
        let records = vec![
            record("old", Kind::Memory, 1, 300),
            record("newest", Kind::Memory, 4, 400),
            record("owner", Kind::Disk(Left::Bound), 3, 300),
            record("middle", Kind::Memory, 2, 400),
        ];
        // newest 400 and owner 300 fit; middle's 400 doesn't, old's 300 does.
        assert_eq!(
            decide(records.clone(), 1000, roomy(), "owner"),
            (vec!["middle".to_owned()], Some("owner".to_owned()))
        );
        let (out, moving_in) = decide(records, 500, roomy(), "owner");
        assert_eq!(out.len(), 2, "{out:?}");
        assert_eq!(
            moving_in, None,
            "the owner's worktree doesn't fit behind the newest"
        );
    }

    /// a machine with room enough that the reserve holds whatever moves in.
    fn roomy() -> Room {
        Room {
            free: 64 << 30,
            size: 64 << 30,
            available: 64 << 30,
            total: 64 << 30,
        }
    }

    /// what the bound decides for the owner of `owner`: the worktrees it takes out, and the one
    /// it moves in, by name.
    fn decide(
        records: Vec<Record>,
        bound: u64,
        room: Room,
        owner: &str,
    ) -> (Vec<String>, Option<String>) {
        let name = |record: &Record| record.sessions.to_string_lossy().into_owned();
        let kept = kept_within(records, bound, room, Path::new(owner));
        (
            kept.out.iter().map(name).collect(),
            kept.moving_in.as_ref().map(name),
        )
    }

    // a worktree on disk claims no share of the bound until its own owner runs: the oldest
    // worktree's owner, with the newest on disk, keeps the two in memory, which fit together.
    #[test]
    fn a_worktree_on_disk_claims_nothing_for_another_s_owner() {
        let records = vec![
            record("newest", Kind::Disk(Left::Bound), 3, 400),
            record("middle", Kind::Memory, 2, 400),
            record("oldest", Kind::Memory, 1, 300),
        ];
        assert_eq!(
            decide(records, 1000, roomy(), "oldest"),
            (Vec::new(), None),
            "a worktree in memory was taken out for one on disk whose owner isn't running"
        );
    }

    // nothing is taken out for a move in that won't land: the owner's worktree on disk fits the
    // bound, but the machine is short of the reserve, so its move in would break it whatever
    // goes out first.
    #[test]
    fn nothing_goes_out_for_a_move_in_the_reserve_would_refuse() {
        let records = vec![
            record("owner", Kind::Disk(Left::Bound), 3, 400),
            record("older", Kind::Memory, 2, 400),
        ];
        let short = Room {
            available: shikumi_state::memory::RESERVE - 1,
            ..roomy()
        };
        assert_eq!(
            decide(records, 500, short, "owner"),
            (Vec::new(), None),
            "a worktree went out for a move in the reserve refuses"
        );
    }

    // a move in that lands only once what goes out for it has gone still takes it out: the room
    // it makes counts toward the reserve.
    #[test]
    fn a_move_in_that_lands_once_room_is_made_takes_out_what_it_needs() {
        let records = vec![
            record("owner", Kind::Disk(Left::Bound), 3, 400),
            record("older", Kind::Memory, 2, 400),
        ];
        let tight = Room {
            free: shikumi_state::memory::RESERVE + 100,
            ..roomy()
        };
        assert_eq!(
            decide(records.clone(), 500, tight, "owner"),
            (vec!["older".to_owned()], Some("owner".to_owned()))
        );
        let tighter = Room {
            free: shikumi_state::memory::RESERVE - 100,
            ..roomy()
        };
        assert_eq!(decide(records, 500, tighter, "owner"), (Vec::new(), None));
    }

    // what's in memory on its own past a smaller bound goes out least recently built first,
    // until what's left fits, whoever's owner runs.
    #[test]
    fn memory_past_a_smaller_bound_loses_its_least_recently_built() {
        let records = vec![
            record("newest", Kind::Memory, 3, 400),
            record("middle", Kind::Memory, 2, 400),
            record("oldest", Kind::Memory, 1, 300),
        ];
        assert_eq!(
            decide(records, 500, roomy(), "newest"),
            (vec!["middle".to_owned(), "oldest".to_owned()], None)
        );
    }

    // a walk hands out every entry once, by its path, a directory before what's in it, and a link
    // as itself.
    #[test]
    fn a_walk_hands_out_every_entry_once_a_directory_before_its_contents() {
        let directory = tempfile::tempdir().unwrap();
        let top = directory.path().join("top");
        std::fs::create_dir_all(top.join("a/b")).unwrap();
        std::fs::write(top.join("a/b/f"), "xyz").unwrap();
        std::fs::write(top.join("g"), "x").unwrap();
        std::os::unix::fs::symlink("g", top.join("link")).unwrap();
        let seen: Vec<(PathBuf, EntryKind)> = Walk::new(&top)
            .map(|found| {
                let (path, entry) = found.unwrap();
                (path.strip_prefix(&top).unwrap().to_owned(), entry.kind)
            })
            .collect();
        let at = |path: &str| {
            seen.iter()
                .position(|(relative, _)| relative == Path::new(path))
        };
        assert_eq!(seen.len(), 5, "{seen:?}");
        assert!(at("a").unwrap() < at("a/b").unwrap() && at("a/b").unwrap() < at("a/b/f").unwrap());
        assert_eq!(seen[at("link").unwrap()].1, EntryKind::Link);
    }
}
