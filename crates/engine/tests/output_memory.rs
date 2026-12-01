//! what the owned sandbox holds in memory for an output: however large the output, addressing it
//! and adding it to the store keeps a buffer, never the whole output. it's a binary of its own
//! because it counts every allocation the process makes.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::BTreeSet;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicIsize, Ordering};

use shikumi_action::{Action, Family, Piece, Program, Template, Work, Writes};
use shikumi_derivation::{StoreDir, StoreName, StorePath};
use shikumi_engine::{Choice, Config, Engine, Plan, Unit};
use shikumi_state::Database;
use shikumi_testing::runtime;
use shikumi_trace::Trace;
use shikumi_transport::MemoryStore;

/// the bytes allocated and not yet freed, across every thread, and the most there have been since
/// the last reset.
static LIVE: AtomicIsize = AtomicIsize::new(0);
static PEAK: AtomicIsize = AtomicIsize::new(0);

struct Counting;

fn grew(by: isize) {
    let live = LIVE.fetch_add(by, Ordering::Relaxed) + by;
    PEAK.fetch_max(live, Ordering::Relaxed);
}

// SAFETY: every call goes straight to the system allocator with the caller's own arguments; the
// counts are atomics, which never allocate.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        grew(layout.size() as isize);
        // SAFETY: the caller's layout is passed on unchanged.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size() as isize, Ordering::Relaxed);
        // SAFETY: the pointer came from `alloc` above with this layout.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        grew(new_size as isize - layout.size() as isize);
        // SAFETY: the pointer came from this allocator with this layout.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

/// one unit whose program writes an output of `bytes` zero bytes.
struct Large {
    units: Vec<Unit>,
    bytes: usize,
    package: StorePath,
}

impl Plan for Large {
    fn units(&self) -> &[Unit] {
        &self.units
    }

    fn action(&self, _: usize, _: &[StorePath]) -> Result<Action, String> {
        Ok(Action::new(
            StoreName::new("large".to_owned()).map_err(|e| e.to_string())?,
            Family::new("test").map_err(|e| e.to_string())?,
            Work::Compile,
            Writes::Directory,
            "x86_64-linux",
            Program {
                package: self.package.clone(),
                path: "bin/busybox".to_owned(),
            },
        )
        .arg("truncate")
        .arg("-s")
        .arg(Template::text(self.bytes.to_string()))
        .arg(Template::new(vec![
            Piece::Output,
            Piece::Text("/large".to_owned()),
        ])))
    }
}

const OUTPUT: usize = 32 << 20;

// an output read whole to be hashed and scanned puts the whole output in memory; addressed as it
// streams, and handed to the cache where it was written, it never is. the store here keeps
// nothing on disk, as the other engine tests' store does: no unit reads another's output.
#[test]
fn an_output_is_addressed_and_handed_over_without_being_held_whole() {
    let directory = tempfile::tempdir().unwrap();
    let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
    let dir = StoreDir::default();
    let package = dir
        .parse(&shikumi_testing::busybox_package().to_string_lossy())
        .expect("busybox is in the store");
    let store = Arc::new(MemoryStore::default());
    store.insert(package.clone(), BTreeSet::new(), b"busybox".to_vec());
    let plan = Arc::new(Large {
        units: vec![Unit {
            name: "large".to_owned(),
            inputs: Vec::new(),
        }],
        bytes: OUTPUT,
        package,
    });
    let (above, held) = runtime().block_on(async {
        let (engine, fallback) = Engine::new(
            store.clone(),
            database,
            Config {
                dir,
                work_dir: shikumi_engine::WorkPlace::on_disk(directory.path().join("work")),
                slots: NonZeroUsize::MIN,
                choice: Choice::Edit,
                cache: cache_beside(directory.path()),
                sessions: None,
                machine: None,
                cores: NonZeroUsize::new(4).unwrap(),
            },
        )
        .await
        .unwrap();
        assert_eq!(fallback, None, "the owned sandbox can't start here");
        let before = LIVE.load(Ordering::Relaxed);
        PEAK.store(before, Ordering::Relaxed);
        let built = engine
            .build(
                plan,
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
            )
            .await
            .unwrap();
        let after = LIVE.load(Ordering::Relaxed);
        drop(built);
        (PEAK.load(Ordering::Relaxed) - after, after - before)
    });
    // the output goes to the cache, not the store, so nothing of it stays in memory.
    assert!(
        held < (OUTPUT / 4) as isize,
        "the build kept {held} bytes of a {OUTPUT}-byte output in memory after it returned"
    );
    assert!(
        above < (OUTPUT / 4) as isize,
        "building a {OUTPUT}-byte output held {above} bytes beyond the store's copy"
    );
}

/// a cache for an engine whose work directory is under `base`, beside it.
fn cache_beside(base: &std::path::Path) -> shikumi_engine::Cache {
    shikumi_engine::Cache {
        dir: shikumi_state::CacheDir::new(base.join("cache")),
        handed: shikumi_engine::WorkPlace::on_disk(base.join("handed")),
    }
}
