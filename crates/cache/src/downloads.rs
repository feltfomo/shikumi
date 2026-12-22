//! the downloads a user's builds share before an owner lands them: one tree a path, in one
//! directory a filesystem. docs/architecture/memory-root.md, under Downloads, says who holds each
//! and what sweeps them.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, Seek, Write as _};
use std::path::{Path, PathBuf};

use shikumi_derivation::StorePath;
use shikumi_state::lane::{Halt, Quiet};
use shikumi_state::lock;
use shikumi_tree::remove_tree;

use crate::index::{CacheRead, CacheWrite};
use crate::{Cache, CacheError, Cached};

/// the lock each change to the directory's claims is made under, so one count holds them all.
const LOCK: &str = ".lock";
/// after a path's base name, its claim: a file holding the bytes the download may take or took.
/// whoever downloads it holds it whole, and each build that reads the tree shares it.
const CLAIM: &str = ".claim";
/// the directory that holds, under each path's base name, what its claim's holder works in: a
/// download that's running, or a tree on its way out. so listing it costs what's running, and
/// never what's whole. an entry whose claim nobody holds is a dead build's.
const RUNNING: &str = ".running";
/// the bytes of the whole trees, a [`Whole`], where the directory has a bound.
const WHOLE: &str = ".whole";

/// a directory of downloads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Downloads {
    dir: PathBuf,
    /// how many bytes the downloads here may take together, none where they're on disk.
    bound: Option<u64>,
}

/// what asking for a download found.
#[derive(Debug)]
pub enum Claimed {
    /// the caller downloads it.
    Mine(Claim),
    /// it's there, whole, for as long as it's held.
    There(Held),
    /// it might take the downloads here past their bound.
    NoRoom,
}

/// a download's directory, held whole while it's downloaded. dropped before it's whole, it leaves
/// nothing that counts, and the next build that wants the path takes it over.
#[derive(Debug)]
pub struct Claim {
    claim: File,
    tree: PathBuf,
    running: PathBuf,
    downloads: Downloads,
}

/// a whole download and a share of its claim, which keeps it from the sweep.
#[derive(Debug)]
pub struct Held {
    pub tree: PathBuf,
    _shared: File,
}

fn beside(tree: &Path, suffix: &str) -> PathBuf {
    shikumi_state::beside(tree, suffix)
}

/// the bytes a claim holds. one its writer died before it wrote reads as none.
fn reserved(claim: &Path) -> io::Result<u64> {
    Ok(std::fs::read_to_string(claim)?.trim().parse().unwrap_or(0))
}

/// what the whole trees of a directory take: `others`, and the bytes of the tree `last` names while
/// that tree is there. it's written before the one rename that takes `last` in or out, so it's
/// right on either side of that rename, a crash there included.
#[derive(Debug, Default, PartialEq, Eq)]
struct Whole {
    others: u64,
    last: Option<(String, u64)>,
}

impl Whole {
    /// what's in `text`, or none where it isn't one.
    fn parse(text: &str) -> Option<Self> {
        let mut lines = text.lines();
        let others = lines.next()?.parse().ok()?;
        let last = match lines.next() {
            Some(line) => {
                let (bytes, name) = line.split_once(' ')?;
                Some((name.to_owned(), bytes.parse().ok()?))
            }
            None => None,
        };
        Some(Self { others, last })
    }

    fn text(&self) -> String {
        match &self.last {
            Some((name, bytes)) => format!("{}\n{bytes} {name}\n", self.others),
            None => format!("{}\n", self.others),
        }
    }
}

/// the bytes of every file in the tree at `at`.
fn size(at: &Path) -> io::Result<u64> {
    let metadata = std::fs::symlink_metadata(at)?;
    if !metadata.is_dir() {
        return Ok(metadata.len());
    }
    let mut bytes = 0u64;
    for entry in shikumi_state::listed(at)? {
        bytes = bytes.saturating_add(size(&entry)?);
    }
    Ok(bytes)
}

fn there(at: &Path) -> bool {
    std::fs::symlink_metadata(at).is_ok()
}

fn reserve(claim: &mut File, bytes: u64) -> io::Result<()> {
    claim.rewind()?;
    claim.set_len(0)?;
    claim.write_all(bytes.to_string().as_bytes())
}

impl Downloads {
    /// the downloads in `dir`, a memory filesystem's, which take `bound` bytes together at most.
    pub fn in_memory(dir: impl Into<PathBuf>, bound: u64) -> Self {
        Self {
            dir: dir.into(),
            bound: Some(bound),
        }
    }

    pub fn on_disk(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            bound: None,
        }
    }

    /// the most one download may take here, for one that declares no size: `share`, or no limit on
    /// disk.
    pub fn most(&self, share: u64) -> Option<u64> {
        self.bound.map(|bound| bound.min(share))
    }

    /// asks for `path`, reserving `share` bytes for it where the directory has a bound. it blocks
    /// while another build downloads the path. that one's tree is then the caller's too, or, where
    /// it came to nothing, the download is.
    pub fn claim(&self, path: &StorePath, share: u64) -> io::Result<Claimed> {
        std::fs::create_dir_all(&self.dir)?;
        let tree = self.dir.join(path.base_name());
        let (at, lock) = (beside(&tree, CLAIM), self.dir.join(LOCK));
        loop {
            let counting = lock::take(&lock, |_| {})?;
            if there(&tree) {
                return Ok(Claimed::There(Held {
                    tree,
                    _shared: lock::share(&at)?,
                }));
            }
            let Some(mut claim) = lock::try_take(&at)? else {
                drop(counting);
                // its downloader lets it go once the tree is whole, or as it dies.
                drop(lock::share(&at)?);
                continue;
            };
            if let Some(bound) = self.bound
                && self.taken(&tree)?.saturating_add(share) > bound
            {
                std::fs::remove_file(&at)?;
                return Ok(Claimed::NoRoom);
            }
            let running = self.running(&tree);
            std::fs::create_dir_all(&running)?;
            reserve(&mut claim, self.bound.map_or(0, |_| share))?;
            drop(counting);
            // what a build that died part way left. it can be large, and the claim alone keeps
            // everyone else from it.
            for left in shikumi_state::listed(&running)? {
                remove_tree(&left)?;
            }
            return Ok(Claimed::Mine(Claim {
                claim,
                tree,
                running,
                downloads: self.clone(),
            }));
        }
    }

    /// where whoever holds the claim of the tree at `tree` works.
    fn running(&self, tree: &Path) -> PathBuf {
        let name = tree.file_name().expect("a download's tree has a name");
        self.dir.join(RUNNING).join(name)
    }

    /// removes `held`'s tree, whose bytes aren't those its path names, unless another build holds
    /// it too. whoever claims the path next downloads it.
    pub fn discard(&self, held: Held) -> io::Result<()> {
        let tree = held.tree.clone();
        drop(held);
        let at = beside(&tree, CLAIM);
        let counting = lock::take(&self.dir.join(LOCK), |_| {})?;
        let Some(_claim) = lock::try_take(&at)? else {
            return Ok(());
        };
        self.set_aside(&tree, &at)?;
        drop(counting);
        remove_tree(&self.running(&tree))
    }

    /// the one of `all` whose directory the tree at `tree` is a download in.
    pub(crate) fn holding<'a>(all: &'a [Self], tree: &Path) -> Option<&'a Self> {
        all.iter()
            .find(|downloads| tree.parent() == Some(&downloads.dir))
    }

    /// has `rename`, one rename, take the tree at `tree` out of the downloads for good. it's
    /// false, and the tree stays, where a build holds it. the caller may hold the leases' lock,
    /// since nobody who holds the directory's waits for that one.
    pub(crate) fn give(
        &self,
        tree: &Path,
        rename: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<bool> {
        let at = beside(tree, CLAIM);
        let _counting = lock::take(&self.dir.join(LOCK), |_| {})?;
        let Some(_claim) = lock::try_take(&at)? else {
            return Ok(false);
        };
        self.leaving(tree, &at, rename)?;
        Ok(true)
    }

    /// has `rename`, one rename, take the tree at `tree` from its place, with its bytes off the
    /// count. the caller holds its claim, at `at`, and the directory's lock.
    fn leaving(
        &self,
        tree: &Path,
        at: &Path,
        rename: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        self.moving(tree, reserved(at)?)?;
        #[cfg(test)]
        crash::at(crash::Point::Recorded)?;
        rename()?;
        #[cfg(test)]
        crash::at(crash::Point::Renamed)?;
        Ok(())
    }

    /// renames the tree at `tree`, if it's there, to where the holder of its claim, at `at`,
    /// removes it. the caller holds that claim and the directory's lock. until it's removed it
    /// counts as what's running does.
    fn set_aside(&self, tree: &Path, at: &Path) -> io::Result<()> {
        if !there(tree) {
            return Ok(());
        }
        let running = self.running(tree);
        std::fs::create_dir_all(&running)?;
        self.leaving(tree, at, || {
            std::fs::rename(tree, running.join(shikumi_state::unique_name("gone.")))
        })
    }

    /// puts each file among the downloads as the path beside it, with its row in `cache`, as a
    /// build that downloaded it would. one that's there stays. it's for a machine with no network
    /// whose files came another way.
    pub fn bring(&self, cache: &Cache, files: &[(StorePath, PathBuf)]) -> Result<(), CacheError> {
        let mut rows = Vec::with_capacity(files.len());
        let mut held = Vec::with_capacity(files.len());
        for (path, file) in files {
            let bring = || match self.claim(path, 0)? {
                Claimed::There(held) => Ok(held),
                Claimed::Mine(claim) => {
                    let into = claim.into_dir().join(path.base_name());
                    std::fs::copy(file, &into)?;
                    claim.whole(&into)
                }
                Claimed::NoRoom => Err(io::ErrorKind::StorageFull.into()),
            };
            let download = bring().map_err(CacheError::io(file))?;
            rows.push(download.row(path.clone()).map_err(CacheError::io(file))?);
            held.push(download);
        }
        cache
            .database
            .write(move |write| write.record_cached(&rows))
            .map_err(CacheError::State)
    }

    /// the bytes the claims here hold, but for `besides`'s: the whole trees', and each running
    /// download's. a claim nobody holds with no tree is a dead build's, and takes nothing.
    fn taken(&self, besides: &Path) -> io::Result<u64> {
        let whole = self.whole()?;
        let mut taken = self.bytes(&whole);
        for running in shikumi_state::listed(&self.dir.join(RUNNING))? {
            #[cfg(test)]
            visits::note(1);
            let Some(name) = running.file_name() else {
                continue;
            };
            let tree = self.dir.join(name);
            // one with its tree is counted there. a build that died just after its rename left it.
            if tree == besides || there(&tree) {
                continue;
            }
            let at = beside(&tree, CLAIM);
            if lock::try_take(&at)?.is_none() {
                taken = taken.saturating_add(reserved(&at)?);
            }
        }
        Ok(taken)
    }

    /// what the whole trees take, as `whole` has it.
    fn bytes(&self, whole: &Whole) -> u64 {
        let last = match &whole.last {
            Some((name, bytes)) if there(&self.dir.join(name)) => *bytes,
            _ => 0,
        };
        whole.others.saturating_add(last)
    }

    /// what's recorded of the whole trees, or, where nothing is or it doesn't read, what their
    /// claims say, counted once and recorded.
    fn whole(&self) -> io::Result<Whole> {
        match std::fs::read_to_string(self.dir.join(WHOLE)) {
            Ok(text) => {
                if let Some(whole) = Whole::parse(&text) {
                    return Ok(whole);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let mut whole = Whole::default();
        for tree in self.claimed()? {
            if there(&tree) {
                whole.others = whole
                    .others
                    .saturating_add(reserved(&beside(&tree, CLAIM))?);
            }
        }
        self.record(&whole)?;
        Ok(whole)
    }

    fn record(&self, whole: &Whole) -> io::Result<()> {
        let at = self.dir.join(WHOLE);
        let new = beside(&at, ".new");
        std::fs::write(&new, whole.text())?;
        std::fs::rename(new, at)
    }

    /// records that the tree at `tree`, which takes `bytes`, is about to be renamed in or out. the
    /// caller holds the directory's lock, and renames it next.
    fn moving(&self, tree: &Path, bytes: u64) -> io::Result<()> {
        if self.bound.is_none() {
            return Ok(());
        }
        let taken = self.bytes(&self.whole()?);
        let leaving = if there(tree) { bytes } else { 0 };
        let name = tree.file_name().expect("a download's tree has a name");
        self.record(&Whole {
            others: taken.saturating_sub(leaving),
            last: Some((name.to_string_lossy().into_owned(), bytes)),
        })
    }

    /// where the tree of each claim here is, or will be.
    fn claimed(&self) -> io::Result<Vec<PathBuf>> {
        let mut claimed = Vec::new();
        for at in shikumi_state::listed(&self.dir)? {
            #[cfg(test)]
            visits::note(1);
            let name = at.file_name().and_then(|name| name.to_str());
            if let Some(name) = name.and_then(|name| name.strip_suffix(CLAIM)) {
                claimed.push(self.dir.join(name));
            }
        }
        Ok(claimed)
    }

    /// every tree the sweep judges: each claim's, and each a dead build was at whose claim is gone.
    fn judged(&self) -> io::Result<BTreeSet<PathBuf>> {
        let running = shikumi_state::listed(&self.dir.join(RUNNING))?;
        let named = running.iter().filter_map(|at| at.file_name());
        Ok(self
            .claimed()?
            .into_iter()
            .chain(named.map(|name| self.dir.join(name)))
            .collect())
    }

    /// removes each download no row of `cache` names and no build holds, as [`Self::let_go`] does.
    pub(crate) fn sweep(
        &self,
        cache: &Cache,
        quiet: &Quiet,
        remove: impl Fn(&Path) -> Result<(), Halt>,
    ) -> Result<(), Halt> {
        for tree in quiet.step(|| self.judged())? {
            self.let_go(cache, quiet, &tree, &remove)?;
        }
        Ok(())
    }

    /// removes the download at `tree` through `remove`, and its claim, unless a row of `cache`
    /// names it or a build holds it. it's judged as one step of `quiet`'s, and removed with the
    /// directory's lock free, so a build that starts waits for one claim's step at most.
    pub(crate) fn let_go(
        &self,
        cache: &Cache,
        quiet: &Quiet,
        tree: &Path,
        remove: impl Fn(&Path) -> Result<(), Halt>,
    ) -> Result<(), Halt> {
        let at = beside(tree, CLAIM);
        let Some(_claim) = quiet.step(|| self.unneeded(cache, tree, &at))? else {
            return Ok(());
        };
        let running = self.running(tree);
        if there(&running) {
            remove(&running)?;
        }
        // a build opens a claim under this lock, so none is left holding a file that's gone.
        let _counting = lock::take(&self.dir.join(LOCK), |_| {})?;
        std::fs::remove_file(&at)?;
        Ok(())
    }

    /// the claim at `at`, of the tree at `tree`, held and with that tree set aside, if no build
    /// holds it and no row of `cache` names the tree.
    fn unneeded(&self, cache: &Cache, tree: &Path, at: &Path) -> io::Result<Option<File>> {
        let _counting = lock::take(&self.dir.join(LOCK), |_| {})?;
        let Some(claim) = lock::try_take(at)? else {
            return Ok(None);
        };
        // read once nobody holds the claim: a build lets it go only after its rows are in.
        let name = tree.file_name().and_then(|name| name.to_str());
        if let Some(path) = name.and_then(|name| StorePath::from_base_name(name).ok()) {
            let rows = cache
                .database
                .read(|read| read.cached(std::iter::once(&path)))
                .map_err(io::Error::other)?;
            #[cfg(test)]
            visits::note(rows.len());
            let front = rows.get(&path).and_then(|row| row.front.as_deref());
            if front == Some(tree) {
                return Ok(None);
            }
        }
        self.set_aside(tree, at)?;
        Ok(Some(claim))
    }
}

impl Claim {
    /// the empty directory to download into.
    pub fn into_dir(&self) -> &Path {
        &self.running
    }

    /// the download's tree is `from`, in the claim's directory and whole. it takes its place, and
    /// the claim holds its real size from here on.
    pub fn whole(self, from: &Path) -> io::Result<Held> {
        let Self {
            mut claim,
            tree,
            running,
            downloads,
        } = self;
        let bytes = size(from)?;
        let counting = lock::take(&downloads.dir.join(LOCK), |_| {})?;
        reserve(&mut claim, bytes)?;
        downloads.moving(&tree, bytes)?;
        #[cfg(test)]
        crash::at(crash::Point::Recorded)?;
        std::fs::rename(from, &tree)?;
        #[cfg(test)]
        crash::at(crash::Point::Renamed)?;
        // shared from whole on the one open file, so nothing sweeps it between.
        claim.lock_shared()?;
        drop(counting);
        remove_tree(&running)?;
        Ok(Held {
            tree,
            _shared: claim,
        })
    }
}

impl Held {
    /// the row that names the download as `path`. a file or tree fetched by its hash refers to
    /// nothing.
    pub fn row(&self, path: StorePath) -> io::Result<Cached> {
        Cached::hashed(path, &self.tree)
    }
}

/// how many entries and rows a test's calls went through, on its own thread.
#[cfg(test)]
mod visits {
    use std::cell::Cell;

    thread_local! {
        static VISITS: Cell<usize> = const { Cell::new(0) };
    }

    pub(super) fn note(count: usize) {
        VISITS.with(|visits| visits.set(visits.get() + count));
    }

    /// how many `work` went through.
    pub(super) fn of<R>(work: impl FnOnce() -> R) -> (usize, R) {
        VISITS.with(|visits| visits.set(0));
        let done = work();
        (VISITS.with(Cell::get), done)
    }
}

/// where a test has a tree's move in or out stop, as a crash there would.
#[cfg(test)]
mod crash {
    use std::cell::Cell;
    use std::io;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum Point {
        Recorded,
        Renamed,
    }

    thread_local! {
        static CRASH: Cell<Option<Point>> = const { Cell::new(None) };
    }

    pub(super) fn at(point: Point) -> io::Result<()> {
        if CRASH.with(Cell::get) == Some(point) {
            return Err(io::Error::other("the test's crash"));
        }
        Ok(())
    }

    /// runs `work`, stopped at `point`.
    pub(super) fn during<R>(point: Point, work: impl FnOnce() -> io::Result<R>) {
        CRASH.with(|crash| crash.set(Some(point)));
        let ended = work();
        CRASH.with(|crash| crash.set(None));
        assert!(ended.is_err(), "it never reached {point:?}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::planted::fixture;
    use shikumi_state::lane::{Lane, Stop};
    use shikumi_state::locks::Locks;

    fn path(name: &str) -> StorePath {
        StorePath::from_base_name(&format!("00000000000000000000000000000000-{name}")).unwrap()
    }

    fn mine(claimed: Claimed) -> Claim {
        match claimed {
            Claimed::Mine(claim) => claim,
            other => panic!("not the caller's to download: {other:?}"),
        }
    }

    /// downloads `text` for `claim`.
    fn download(claim: Claim, text: &str) -> Held {
        let at = claim.into_dir().join("file");
        std::fs::write(&at, text).unwrap();
        claim.whole(&at).unwrap()
    }

    // a second build that wants a path another is downloading waits for it and reads the one tree.
    #[test]
    fn two_builds_that_want_one_path_download_it_once() {
        let directory = tempfile::tempdir().unwrap();
        let downloads = Downloads::in_memory(directory.path().join("d"), 100);
        let first = mine(downloads.claim(&path("a"), 10).unwrap());
        std::thread::scope(|scope| {
            let second = scope.spawn(|| downloads.claim(&path("a"), 10).unwrap());
            let claim = directory.path().join("d").join(path("a").base_name());
            let inode = std::os::unix::fs::MetadataExt::ino(
                &std::fs::metadata(beside(&claim, CLAIM)).unwrap(),
            );
            assert!(shikumi_testing::within(
                std::time::Duration::from_secs(30),
                || shikumi_testing::lock_waited_on(inode)
            ));
            let held = download(first, "crate");
            let Claimed::There(second) = second.join().unwrap() else {
                panic!("the second build downloaded it again");
            };
            assert_eq!(second.tree, held.tree);
            assert_eq!(std::fs::read_to_string(&second.tree).unwrap(), "crate");
        });
    }

    // the reservation is the claim's, so it goes with the build that held it, and a whole tree
    // counts what it took rather than what was set aside for it.
    #[test]
    fn a_dead_build_s_reservation_counts_nothing_and_a_whole_tree_its_size() {
        let directory = tempfile::tempdir().unwrap();
        let downloads = Downloads::in_memory(directory.path().join("d"), 100);
        let ask = |name: &str| downloads.claim(&path(name), 60).unwrap();
        let first = mine(ask("a"));
        assert!(matches!(ask("b"), Claimed::NoRoom));
        drop(first);
        let second = mine(ask("b"));
        assert!(matches!(ask("a"), Claimed::NoRoom));
        let _held = download(second, "1234567890");
        drop(mine(ask("a")));
        assert!(matches!(
            Downloads::on_disk(directory.path().join("disk"))
                .claim(&path("c"), u64::MAX)
                .unwrap(),
            Claimed::Mine(_)
        ));
    }

    // the sweep takes what a dead build left, part way or whole, and spares what a build holds or a
    // row names.
    #[test]
    fn the_sweep_spares_what_a_row_names_or_a_build_holds() {
        let (fixture, _) = fixture();
        let downloads = Downloads::in_memory(fixture.cache.root().join("d"), 1000);
        let ask = |name: &str| mine(downloads.claim(&path(name), 10).unwrap());
        drop(download(ask("dead"), "dead"));
        std::mem::drop(ask("part"));
        let held = download(ask("held"), "held");
        let named = download(ask("named"), "named").tree;
        crate::testing::record_at(&fixture.database, &named, &path("named"));
        let sweep = || {
            swept(&fixture, &downloads);
            let mut left: Vec<String> = std::fs::read_dir(&downloads.dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .filter(|name| !name.starts_with('.') && !name.ends_with(CLAIM))
                .map(|name| name[33..].to_owned())
                .collect();
            left.sort();
            left
        };
        assert_eq!(sweep(), ["held", "named"]);
        drop(held);
        assert_eq!(sweep(), ["named"]);
    }

    fn quiet(fixture: &crate::testing::planted::Fixture) -> Quiet {
        let locks = Locks::at(&fixture.cache.root().join("user"));
        Lane::new(locks.building_turns()).quiet().unwrap()
    }

    fn swept(fixture: &crate::testing::planted::Fixture, downloads: &Downloads) {
        downloads
            .sweep(&fixture.both(), &quiet(fixture), |at| Ok(remove_tree(at)?))
            .unwrap();
    }

    /// what the directory's claims take, as the next build that asks counts it.
    fn taken(downloads: &Downloads) -> u64 {
        downloads.taken(Path::new("")).unwrap()
    }

    // what's whole can be thousands of crates, and every build of the user waits on the one lock,
    // so a claim goes through what's running and nothing else.
    #[test]
    fn a_claim_goes_through_what_s_running_and_not_what_s_whole() {
        let directory = tempfile::tempdir().unwrap();
        let downloads = Downloads::in_memory(directory.path().join("d"), 1000);
        let ask = |name: &str| downloads.claim(&path(name), 10).unwrap();
        let _running = mine(ask("running"));
        let (alone, claim) = visits::of(|| mine(ask("a")));
        drop(download(claim, "a"));
        for whole in 0..40 {
            drop(download(mine(ask(&format!("whole-{whole}"))), "crate"));
        }
        let (among, _claim) = visits::of(|| mine(ask("b")));
        assert_eq!(among, alone, "a claim went through whole downloads");
    }

    // the sweep reads the row of each claim it judges, never every row for each.
    #[test]
    fn the_sweep_reads_one_row_for_each_claim_it_judges() {
        const TREES: usize = 40;
        let (fixture, _) = fixture();
        let downloads = Downloads::in_memory(fixture.cache.root().join("d"), 1000);
        for one in 0..TREES {
            let name = path(&format!("named-{one}"));
            let Claimed::Mine(claim) = downloads.claim(&name, 10).unwrap() else {
                panic!("it's new");
            };
            let held = download(claim, "crate");
            crate::testing::record_at(&fixture.database, &held.tree, &name);
        }
        let entries = std::fs::read_dir(&downloads.dir).unwrap().count();
        let (visits, ()) = visits::of(|| swept(&fixture, &downloads));
        assert_eq!(visits, entries + TREES);
    }

    // a tree is counted by a record written before it's renamed in or out. a crash on either side
    // of that rename leaves a count that says what's there, and the next build's work goes on from
    // it.
    #[test]
    fn a_crash_beside_a_tree_s_rename_leaves_the_count_right() {
        for (point, whole) in [(crash::Point::Recorded, 0), (crash::Point::Renamed, 5)] {
            let directory = tempfile::tempdir().unwrap();
            let downloads = Downloads::in_memory(directory.path().join("d"), 1000);
            let ask = |name: &str| downloads.claim(&path(name), 10).unwrap();
            drop(download(mine(ask("before")), "123"));
            let claim = mine(ask("in"));
            let at = claim.into_dir().join("file");
            std::fs::write(&at, "12345").unwrap();
            crash::during(point, || claim.whole(&at));
            assert_eq!(taken(&downloads), 3 + whole, "in, stopped at {point:?}");
            drop(download(mine(ask("after")), "1234567"));
            assert_eq!(taken(&downloads), 10 + whole, "after, from {point:?}");
        }
        for (point, whole) in [(crash::Point::Recorded, 5), (crash::Point::Renamed, 0)] {
            let directory = tempfile::tempdir().unwrap();
            let downloads = Downloads::in_memory(directory.path().join("d"), 1000);
            let ask = |name: &str| downloads.claim(&path(name), 10).unwrap();
            let held = download(mine(ask("out")), "12345");
            // the tree the record names counts only while it's there, so it has to be another.
            drop(download(mine(ask("before")), "123"));
            crash::during(point, || downloads.discard(held));
            assert_eq!(taken(&downloads), 3 + whole, "out, stopped at {point:?}");
            drop(download(mine(ask("after")), "1234567"));
            assert_eq!(taken(&downloads), 10 + whole, "after, from {point:?}");
        }
    }

    /// an owner's landing of what `downloads` holds.
    fn landed(fixture: &crate::testing::planted::Fixture, downloads: &Downloads) -> io::Result<()> {
        let caching = crate::Caching {
            cache: &fixture.both(),
            handed: &[],
            downloads: std::slice::from_ref(downloads),
            evicting: &[],
        };
        let ended = caching.land(&quiet(fixture), |at| Ok(remove_tree(at)?), &mut 0);
        ended.map_err(|halt| match halt {
            Halt::Failed(error) => error,
            Halt::Stopped(stop) => panic!("no build runs, and it stopped: {stop:?}"),
        })
    }

    /// lands a download from `dir`, stopped on each side of its tree's rename, and then with a
    /// build holding it. the count is what's there each time, and the next upkeep ends the landing.
    fn a_landing_counts_what_s_there(dir: &Path) {
        let start = |name: &str| {
            let (fixture, _) = fixture();
            let downloads = Downloads::in_memory(dir.join(name), 1000);
            let ask = |name: &str| mine(downloads.claim(&path(name), 10).unwrap());
            let held = download(ask("out"), "12345");
            crate::testing::record_at(&fixture.database, &held.tree, &path("out"));
            // the tree the record names counts only while it's there, so it has to be another.
            let other = download(ask("other"), "123");
            (fixture, downloads, held, other)
        };
        let ends = |fixture: &crate::testing::planted::Fixture, downloads: &Downloads| {
            landed(fixture, downloads).unwrap();
            swept(fixture, downloads);
            assert_eq!(taken(downloads), 3, "a landed download still counts");
            assert!(!there(&downloads.dir.join(path("out").base_name())));
            let row = crate::testing::row(&fixture.database, &path("out")).unwrap();
            assert_eq!(row.front, None);
            let named = fixture.cache.named(&path("out"));
            assert_eq!(std::fs::read_to_string(named).unwrap(), "12345");
        };
        for (point, whole) in [(crash::Point::Renamed, 0), (crash::Point::Recorded, 5)] {
            let (fixture, downloads, held, _other) = start(&format!("{point:?}"));
            drop(held);
            crash::during(point, || landed(&fixture, &downloads));
            assert_eq!(taken(&downloads), 3 + whole, "stopped at {point:?}");
            ends(&fixture, &downloads);
        }
        let (fixture, downloads, held, _other) = start("held");
        landed(&fixture, &downloads).unwrap();
        assert_eq!(std::fs::read_to_string(&held.tree).unwrap(), "12345");
        assert_eq!(
            taken(&downloads),
            8,
            "a tree a build holds stopped counting"
        );
        drop(held);
        ends(&fixture, &downloads);
    }

    #[test]
    fn a_landing_that_moves_a_download_counts_what_s_there() {
        let directory = tempfile::tempdir().unwrap();
        a_landing_counts_what_s_there(directory.path());
    }

    // the downloads are on a memory filesystem and the cache isn't, so the landing copies.
    #[test]
    fn a_landing_that_copies_a_download_counts_what_s_there() {
        shikumi_testing::passes_with_memory(
            "downloads::tests::a_landing_that_copies_a_download_counts_what_s_there_inside",
            64 << 20,
        );
    }

    #[test]
    #[ignore = "run in a namespace of its own by a_landing_that_copies_a_download_counts_what_s_there"]
    fn a_landing_that_copies_a_download_counts_what_s_there_inside() {
        shikumi_testing::in_memory_of_its_own();
        a_landing_counts_what_s_there(Path::new(shikumi_testing::MEMORY));
    }

    // with its record gone or torn, the count is made again from the claims.
    #[test]
    fn a_lost_record_is_made_again_from_the_claims() {
        let directory = tempfile::tempdir().unwrap();
        let downloads = Downloads::in_memory(directory.path().join("d"), 1000);
        for (name, text) in [("a", "123"), ("b", "12345")] {
            drop(download(
                mine(downloads.claim(&path(name), 10).unwrap()),
                text,
            ));
        }
        let record = downloads.dir.join(WHOLE);
        std::fs::remove_file(&record).unwrap();
        assert_eq!(taken(&downloads), 8);
        std::fs::write(&record, "8 of").unwrap();
        assert_eq!(taken(&downloads), 8);
        assert!(Whole::parse(&std::fs::read_to_string(record).unwrap()).is_some());
    }

    // a download of many files counts all of them, not its directory's own entry.
    #[test]
    fn a_downloaded_directory_counts_its_files() {
        let directory = tempfile::tempdir().unwrap();
        let downloads = Downloads::in_memory(directory.path().join("d"), 1000);
        let claim = mine(downloads.claim(&path("tree"), 10).unwrap());
        let at = claim.into_dir().join("tree");
        std::fs::create_dir_all(at.join("inner")).unwrap();
        std::fs::write(at.join("a"), [0; 300]).unwrap();
        std::fs::write(at.join("inner").join("b"), [0; 400]).unwrap();
        let _held = claim.whole(&at).unwrap();
        assert_eq!(taken(&downloads), 700);
    }

    // removing a tree can take a while, so the lock every claim takes is free meanwhile, and what's
    // being removed still counts. the look at the lane comes before each claim, so a build that
    // starts then finds the sweep ended after the one in hand.
    #[test]
    fn the_sweep_removes_with_the_lock_free_and_stops_for_a_build() {
        let (fixture, _) = fixture();
        let downloads = Downloads::in_memory(fixture.cache.root().join("d"), 1000);
        for name in ["a", "b", "c"] {
            drop(download(
                mine(downloads.claim(&path(name), 10).unwrap()),
                "12345",
            ));
        }
        let locks = Locks::at(&fixture.cache.root().join("user"));
        let building = std::cell::RefCell::new(None);
        let ended = downloads.sweep(&fixture.both(), &quiet(&fixture), |at| {
            let free = lock::try_take(&downloads.dir.join(LOCK))?;
            assert!(free.is_some(), "a tree is removed under the lock");
            drop(free);
            assert_eq!(
                taken(&downloads),
                15,
                "what's being removed stopped counting"
            );
            *building.borrow_mut() = Some(locks.building()?);
            Ok(remove_tree(at)?)
        });
        assert!(
            matches!(ended, Err(Halt::Stopped(Stop::Shared))),
            "{ended:?}"
        );
        assert_eq!(taken(&downloads), 10, "it went on past the build");
    }
}
