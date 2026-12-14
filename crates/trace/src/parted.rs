//! a log every thread of a build appends to, each thread to a part of its own, every item numbered
//! from one counter, and the log's owner takes the parts whole, in that order, once it closes the
//! log. an append takes no lock another thread's append can hold, apart from a thread's first on
//! a log, which adds its part to the list every first append takes.

use std::any::Any;
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, PoisonError, Weak};

/// a log's items, each thread's in a part of its own. a worker's poll appends to the trace's logs
/// before it ends, so one lock for every thread would hold each worker that appends while a
/// holder is off its CPU, all of them asleep together for as long as the scheduler keeps the
/// holder off. a part is taken from outside its thread only as the log closes.
#[derive(Debug)]
pub(crate) struct Parted<T> {
    /// whether the log refuses appends, which logs made by [`Parted::closing_with`] share, so
    /// closing one closes them all at once.
    closed: Arc<AtomicBool>,
    /// the number the next item gets, so the items come back in the order they were appended.
    next: AtomicU64,
    /// every thread's part, each added by its thread's first item. a thread off its CPU inside
    /// its first append holds another thread's first append here, once per thread per log.
    parts: Mutex<Vec<Arc<Part<T>>>>,
}

type Part<T> = Mutex<Chunked<(u64, T)>>;

type Entry = (Weak<dyn Any + Send + Sync>, Arc<dyn Any + Send + Sync>);

thread_local! {
    /// this thread's part of each log it has appended to, by the log, whose allocation the entry
    /// keeps from being reused, so an address names one log.
    static PARTS: RefCell<Vec<Entry>> = const { RefCell::new(Vec::new()) };
}

impl<T> Default for Parted<T> {
    fn default() -> Self {
        Self::closing_with(&Arc::default())
    }
}

impl<T> Parted<T> {
    /// a log closed whenever any other log made with `closed` is: a record that spans logs, such
    /// as a unit's outcome and the span after it, is then the build's in every log or in none,
    /// whichever log a finish takes first.
    pub(crate) fn closing_with(closed: &Arc<AtomicBool>) -> Self {
        Self {
            closed: Arc::clone(closed),
            next: AtomicU64::new(0),
            parts: Mutex::new(Vec::new()),
        }
    }
}

/// a moment inside one record, in the order a record passes them, which the cost module reads
/// its clock at to time each part of the record between them. a build's record passes a mark that
/// does nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mark {
    /// the record's line made.
    Made,
    /// the append entered the log.
    Checked,
    /// this thread's part found.
    Found,
    /// the part's lock taken.
    Locked,
    /// the closed check under the lock passed.
    Rechecked,
    /// the line's number taken.
    Numbered,
    /// the line pushed into the part's chunk.
    Pushed,
}

impl Mark {
    /// every mark, in the order a record passes them, which is also their discriminants' order,
    /// each with the part of the record that ends at it.
    pub(crate) const ALL: [(Mark, &str); 7] = [
        (Mark::Made, "making the line"),
        (Mark::Checked, "entering the log"),
        (Mark::Found, "finding its part"),
        (Mark::Locked, "taking its lock"),
        (Mark::Rechecked, "the closed check under the lock"),
        (Mark::Numbered, "taking its number"),
        (Mark::Pushed, "the chunk's push"),
    ];
}

// the cost module keeps each mark's reading at its discriminant.
const _: () = {
    let mut place = 0;
    while place < Mark::ALL.len() {
        assert!(
            Mark::ALL[place].0 as usize == place,
            "Mark::ALL lists the marks in the order they're declared"
        );
        place += 1;
    }
};

impl<T: Send + 'static> Parted<T> {
    /// appends `item` after every item appended before it, and gives its number from 0; none once
    /// the log is closed.
    pub(crate) fn push(self: &Arc<Self>, item: T) -> Option<u64> {
        self.push_marking(item, &mut |_| {})
    }

    /// [`Parted::push`], passing `mark` each [`Mark`] it reaches.
    pub(crate) fn push_marking(
        self: &Arc<Self>,
        item: T,
        mark: &mut impl FnMut(Mark),
    ) -> Option<u64> {
        // whether the log is closed is read under the part's lock alone: a check before finding
        // the part would only spare a closed log's late appends that search.
        mark(Mark::Checked);
        let mut item = Some(item);
        let mut at = None;
        let pushed = PARTS.try_with(|parts| {
            let mut parts = parts.borrow_mut();
            match self.found(&parts) {
                Some(part) => {
                    mark(Mark::Found);
                    at = self.append_marking(part, item.take(), mark);
                }
                None => {
                    parts.retain(|(log, _)| log.strong_count() > 0);
                    let part = self.add_part();
                    mark(Mark::Found);
                    at = self.append_marking(&part, item.take(), mark);
                    let log: Weak<Self> = Arc::downgrade(self);
                    let log: Weak<dyn Any + Send + Sync> = log;
                    parts.push((log, part as Arc<dyn Any + Send + Sync>));
                }
            }
        });
        // a thread whose locals are going away appends to a part of its own once.
        if pushed.is_err() {
            mark(Mark::Found);
            at = self.append_marking(&self.add_part(), item.take(), mark);
        }
        at
    }

    /// this log's part among a thread's `parts`, if the thread has one.
    fn found<'a>(self: &Arc<Self>, parts: &'a [Entry]) -> Option<&'a Part<T>> {
        let key = Arc::as_ptr(self).cast::<()>();
        parts
            .iter()
            .find(|(log, _)| std::ptr::eq(log.as_ptr().cast::<()>(), key))
            .and_then(|(_, part)| part.downcast_ref::<Part<T>>())
    }

    /// appends `item` to `part`, under the part's own lock, which only closing takes from
    /// another thread. closing marks the log closed and then takes each part's lock, so the lock
    /// orders the check against it: an item appended before closing looks is the log's, and none
    /// is appended after.
    fn append_marking(
        &self,
        part: &Part<T>,
        item: Option<T>,
        mark: &mut impl FnMut(Mark),
    ) -> Option<u64> {
        let item = item?;
        let mut items = part.lock().unwrap_or_else(PoisonError::into_inner);
        mark(Mark::Locked);
        if self.closed.load(Relaxed) {
            return None;
        }
        mark(Mark::Rechecked);
        let at = self.next.fetch_add(1, Relaxed);
        mark(Mark::Numbered);
        items.push((at, item));
        mark(Mark::Pushed);
        Some(at)
    }

    fn add_part(&self) -> Arc<Part<T>> {
        let part = Arc::new(Mutex::new(Chunked::default()));
        self.parts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Arc::clone(&part));
        part
    }

    /// closes the log, and every log that shares its flag, and takes every item, in the order they
    /// were appended.
    pub(crate) fn take(&self) -> Vec<T> {
        self.take_with(Some)
    }

    /// closes the log, and every log that shares its flag, and gives `each` every item, in the
    /// order they were appended, keeping what it gives back. an item takes its number under its
    /// part's lock as it's pushed there, so each part already holds its items in number order,
    /// and this is one merge of the parts.
    pub(crate) fn take_with<U>(&self, mut each: impl FnMut(T) -> Option<U>) -> Vec<U> {
        self.closed.store(true, Relaxed);
        let parts = self.parts.lock().unwrap_or_else(PoisonError::into_inner);
        let taken: Vec<Chunked<(u64, T)>> = parts
            .iter()
            .map(|part| std::mem::take(&mut *part.lock().unwrap_or_else(PoisonError::into_inner)))
            .collect();
        drop(parts);
        let mut out = Vec::with_capacity(taken.iter().map(Chunked::len).sum());
        let mut taken: Vec<_> = taken
            .into_iter()
            .map(|part| part.into_iter().peekable())
            .collect();
        // each part's next number, smallest first.
        let mut next: std::collections::BinaryHeap<std::cmp::Reverse<(u64, usize)>> = taken
            .iter_mut()
            .enumerate()
            .filter_map(|(at, part)| Some(std::cmp::Reverse((part.peek()?.0, at))))
            .collect();
        while let Some(std::cmp::Reverse((_, at))) = next.pop() {
            let part = &mut taken[at];
            if let Some((_, item)) = part.next()
                && let Some(kept) = each(item)
            {
                out.push(kept);
            }
            if let Some(&(number, _)) = part.peek() {
                next.push(std::cmp::Reverse((number, at)));
            }
        }
        out
    }

    /// runs `run` with the list of parts held, and each part `pick` takes by its place in the
    /// order threads first appended: an append to a held part, or a thread's first, stops inside
    /// itself until `run` returns.
    #[cfg(test)]
    pub(crate) fn holding_parts<R>(
        &self,
        pick: impl Fn(usize) -> bool,
        run: impl FnOnce() -> R,
    ) -> R {
        let parts = self.parts.lock().unwrap_or_else(PoisonError::into_inner);
        let held: Vec<_> = parts
            .iter()
            .enumerate()
            .filter(|(at, _)| pick(*at))
            .map(|(_, part)| part.lock().unwrap_or_else(PoisonError::into_inner))
            .collect();
        let ran = run();
        drop(held);
        ran
    }

    /// whether the log refuses appends, for a test that acts once a finish has closed it.
    #[cfg(test)]
    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Relaxed)
    }

    /// where this thread's first item is, to tell that appending more never moves it.
    #[cfg(test)]
    pub(crate) fn first_here(self: &Arc<Self>) -> Option<*const T> {
        PARTS.with(|parts| {
            let parts = parts.borrow();
            let items = self
                .found(&parts)?
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            items.first().map(|(_, item)| std::ptr::from_ref(item))
        })
    }
}

/// a list that grows by chunks it never moves, so a push copies nothing already in it: a
/// worker's part of a build's spans runs to thousands, its record pushes one inside a poll, and
/// a growing `Vec` would copy them all there, as large copies fault in fresh pages.
#[derive(Debug)]
struct Chunked<T> {
    chunks: Vec<Vec<T>>,
}

/// how many a chunk holds: past it, the next push starts another rather than growing this one.
pub(crate) const CHUNK: usize = 1024;

impl<T> Chunked<T> {
    fn push(&mut self, item: T) {
        match self.chunks.last_mut() {
            Some(chunk) if chunk.len() < CHUNK => chunk.push(item),
            _ => {
                let mut chunk = Vec::with_capacity(CHUNK);
                chunk.push(item);
                self.chunks.push(chunk);
            }
        }
    }

    fn len(&self) -> usize {
        self.chunks.iter().map(Vec::len).sum()
    }

    #[cfg(test)]
    fn first(&self) -> Option<&T> {
        self.chunks.first().and_then(|chunk| chunk.first())
    }
}

impl<T> Default for Chunked<T> {
    fn default() -> Self {
        Self { chunks: Vec::new() }
    }
}

impl<T> IntoIterator for Chunked<T> {
    type Item = T;
    type IntoIter = std::iter::Flatten<std::vec::IntoIter<Vec<T>>>;

    fn into_iter(self) -> Self::IntoIter {
        self.chunks.into_iter().flatten()
    }
}
