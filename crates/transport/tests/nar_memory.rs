//! what reading a NAR holds in memory: however large the NAR, a reader verifying it keeps a
//! bounded amount, never the whole NAR again beside what its source holds. it's a binary of its
//! own because it counts every allocation the process makes.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicIsize, Ordering};

use shikumi_derivation::{NarNode, StorePath};
use shikumi_transport::{MemoryStore, StoreTransport};
use tokio::io::AsyncReadExt;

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

/// the most memory reading a NAR of a regular file of `size` bytes took beyond what was live when
/// its reader was made, which holds the NAR's own copy in the store.
fn peak_reading(size: usize) -> isize {
    let store = MemoryStore::default();
    let nar = NarNode::regular(false, (0..size).map(|i| (i % 251) as u8).collect())
        .to_nar()
        .unwrap();
    let path = StorePath::from_base_name("0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-big").unwrap();
    store.insert(path.clone(), BTreeSet::new(), nar.bytes);
    shikumi_testing::runtime().block_on(async {
        let info = store
            .query_path_info(std::slice::from_ref(&path))
            .await
            .unwrap()
            .remove(0);
        let mut reader = store.read_nar(&info);
        let mut buffer = vec![0; 64 * 1024];
        let before = LIVE.load(Ordering::Relaxed);
        PEAK.store(before, Ordering::Relaxed);
        while reader.read(&mut buffer).await.unwrap() > 0 {}
        PEAK.load(Ordering::Relaxed) - before
    })
}

#[test]
fn a_reader_holds_the_same_whatever_the_nar_s_size() {
    let small = peak_reading(2 << 20);
    let large = peak_reading(32 << 20);
    assert!(
        large < 2 * small.max(1 << 20) && large < (32 << 20) / 4,
        "reading a 2 MiB NAR held {small} bytes more and a 32 MiB one {large}"
    );
}
