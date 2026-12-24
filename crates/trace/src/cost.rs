//! the trace's own recording path timed part by part inside each record, for `shikumi-bench
//! trace-cost`. a record runs through the crate's own code with a mark at each moment between its
//! parts, and the clock is read at every mark. beside that, what the kernel counted of the
//! recording thread across the records is read as a held line reads it. nothing here is on a
//! build's path, which passes a mark that does nothing.

use std::hint::black_box;
use std::num::NonZeroUsize;
use std::sync::Barrier;
use std::time::Instant;

use crate::parted::{CHUNK, Mark};
use crate::{Pending, Tags, Times, Trace, Usage, WaitKind};

/// where the method reads its clock and the thread's switches. every reading that's set apart
/// when the thread was switched out, a repetition, a marked record or a run of pushes, reads
/// both from one of these. a run reads the machine's, and a test plants both to check the
/// method's arithmetic exactly. a whole loop timed beside them, and what the kernel counted
/// across it, are read from the machine alone.
pub(crate) trait Readings {
    fn clock(&self) -> u64;
    /// the thread's switches so far, voluntary and involuntary. a reading across which they moved
    /// holds time the thread spent off its CPU, which a loaded machine's scheduler adds and the
    /// step read doesn't cost. none where they aren't counted, so every reading there is kept.
    fn switches(&self) -> Option<u64>;
    /// the CPU time the whole process has spent so far, every thread's, in nanoseconds. a step
    /// that spreads its work across threads spends more of it than of the clock. none where it
    /// isn't counted.
    fn cpu(&self) -> Option<u64>;
}

/// the machine's readings. they're the trace's own clock, and the kernel's count of the thread's
/// switches and of the process's CPU time.
struct Machine;

impl Readings for Machine {
    fn clock(&self) -> u64 {
        crate::monotonic_ns()
    }

    fn switches(&self) -> Option<u64> {
        crate::wake::thread_usage()
            .map(|usage| usage.voluntary_switches + usage.involuntary_switches)
    }

    fn cpu(&self) -> Option<u64> {
        process_cpu_ns()
    }
}

/// the process's user and system CPU time, as the kernel counts it.
#[cfg(target_os = "linux")]
fn process_cpu_ns() -> Option<u64> {
    let usage = crate::wake::rusage(libc::RUSAGE_SELF)?;
    let ns = |time: libc::timeval| -> Option<u64> {
        Some(
            u64::try_from(time.tv_sec).ok()? * 1_000_000_000
                + u64::try_from(time.tv_usec).ok()? * 1_000,
        )
    };
    Some(ns(usage.ru_utime)? + ns(usage.ru_stime)?)
}

#[cfg(not(target_os = "linux"))]
fn process_cpu_ns() -> Option<u64> {
    None
}

/// one step's time a repetition, and what the kernel counted of its thread across all of them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Timed {
    pub ns: f64,
    /// none where the kernel doesn't count a thread's own faults and switches.
    pub usage: Option<Usage>,
}

/// times `each` over `count` repetitions on this thread, beside the thread's faults and switches
/// across them.
pub fn timed(count: u32, mut each: impl FnMut(u64)) -> Timed {
    let before = crate::wake::thread_usage();
    let started = Instant::now();
    for at in 0..u64::from(count) {
        each(at);
    }
    let ns = started.elapsed().as_nanos() as f64 / f64::from(count.max(1));
    Timed {
        ns,
        usage: since(before),
    }
}

/// what the kernel counted of this thread since `before`, a reading of its own.
fn since(before: Option<Usage>) -> Option<Usage> {
    before
        .zip(crate::wake::thread_usage())
        .map(|(before, after)| after.since(before))
}

/// a step read one repetition at a time between two clock reads, the repetitions across which the
/// thread was switched out set apart, so the reading is the step's own whatever else the machine
/// runs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Kept {
    /// the kept repetitions' mean, less the clock read that ends each.
    pub ns: f64,
    pub kept: u32,
    /// the repetitions set apart.
    pub switched: u32,
    /// what the kernel counted of the thread across every repetition, set apart or not.
    pub usage: Option<Usage>,
}

/// [`Kept`] for `each` over `count` repetitions, each less `read_ns`.
pub fn kept(count: u32, read_ns: f64, each: impl FnMut(u64)) -> Kept {
    kept_by(&Machine, count, read_ns, each)
}

/// runs `run` between two clock reads, and gives what it returns beside the reads. it gives none
/// beside it where the thread was switched out across it, since that's time it spent off its CPU,
/// which the step doesn't cost.
fn unswitched<T>(readings: &impl Readings, run: impl FnOnce() -> T) -> (T, Option<(u64, u64)>) {
    let switches = readings.switches();
    let from = readings.clock();
    let ran = run();
    let to = readings.clock();
    (ran, (readings.switches() == switches).then_some((from, to)))
}

fn kept_by(readings: &impl Readings, count: u32, read_ns: f64, mut each: impl FnMut(u64)) -> Kept {
    let before = crate::wake::thread_usage();
    let (mut sum, mut kept, mut switched) = (0u128, 0u32, 0u32);
    for at in 0..u64::from(count) {
        match unswitched(readings, || each(at)) {
            ((), Some((from, to))) => {
                sum += u128::from(to.saturating_sub(from));
                kept += 1;
            }
            ((), None) => switched += 1,
        }
    }
    Kept {
        ns: sum as f64 / f64::from(kept.max(1)) - read_ns,
        kept,
        switched,
        usage: since(before),
    }
}

/// a step done once over many waits. its wall time a wait is read between two clock reads, as
/// [`Kept`] reads one repetition. its CPU time a wait is the process's across it, every thread's
/// that worked on it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Spent {
    pub wall: Kept,
    pub cpu_ns: Option<f64>,
}

impl Spent {
    /// the same step, its times shared over `waits` waits rather than one.
    fn a_wait(self, waits: u32) -> Self {
        let waits = f64::from(waits.max(1));
        Self {
            wall: Kept {
                ns: self.wall.ns / waits,
                ..self.wall
            },
            cpu_ns: self.cpu_ns.map(|ns| ns / waits),
        }
    }
}

/// [`Spent`] for a step done once over `count` waits, such as a trace's finish over the waits
/// recorded into it.
pub fn per_wait(count: u32, read_ns: f64, step: impl FnOnce()) -> Spent {
    per_wait_by(&Machine, count, read_ns, step)
}

fn per_wait_by(readings: &impl Readings, count: u32, read_ns: f64, step: impl FnOnce()) -> Spent {
    let mut step = Some(step);
    let cpu_from = readings.cpu();
    let once = kept_by(readings, 1, read_ns, |_| {
        if let Some(step) = step.take() {
            step();
        }
    });
    let cpu_ns = cpu_from
        .zip(readings.cpu())
        .map(|(from, to)| to.saturating_sub(from) as f64);
    Spent { wall: once, cpu_ns }.a_wait(count)
}

/// the step of a trace's finish that the waits recorded into it cost, a wait.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FinishParts {
    /// the waits whose lines the log gave back.
    pub waits: u32,
    /// the wait log's take, one merge of every thread's part, in number order, building each
    /// wait's line as it goes.
    pub take: Spent,
}

/// [`FinishParts`] for the waits recorded into `trace`, read once as [`per_wait`] reads it, as
/// the finish runs it. the log is taken, so the trace's own finish after it builds no wait's line.
pub fn finish_parts(trace: &Trace, read_ns: f64) -> FinishParts {
    let mut built: Vec<crate::WaitLine> = Vec::new();
    let take = per_wait(1, read_ns, || {
        built = trace.waits.log.take_with(Pending::line);
    });
    let waits = u32::try_from(built.len()).unwrap_or(u32::MAX);
    black_box(&built);
    FinishParts {
        waits,
        take: take.a_wait(waits),
    }
}

/// how many marks a record passes.
const MARKS: usize = Mark::ALL.len();

/// the parts of one record, in order. they run from the clock read before it to its first mark,
/// between each mark and the next, and from its last mark to the clock read after it. each is
/// named as [`Mark::part`] names the part ending at its mark.
pub const PARTS: [&str; MARKS + 1] = {
    let mut parts = ["giving the lock back and returning"; MARKS + 1];
    let mut part = 0;
    while part < MARKS {
        parts[part] = Mark::ALL[part].part();
        part += 1;
    }
    parts
};

/// how often a record is marked on many threads, one in this many, the rest left unmarked in the
/// same loop. a mark's clock read lands inside the record, inside its lock for some parts, so
/// marking every record on many threads at once would change what the threads contend on. one
/// thread contends with nothing and marks every record.
pub const MARK_EVERY: u32 = 16;

/// one record in how many [`records`] marks on `threads` threads.
pub fn mark_every(threads: NonZeroUsize) -> u32 {
    if threads.get() == 1 { 1 } else { MARK_EVERY }
}

/// one thread's records, every [`mark_every`]th read part by part inside itself.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RecordParts {
    /// the records with no mark read, each read whole: what the parts have to add up to.
    pub plain: Kept,
    /// the record's line made alone, by the same function the record makes it with. it's what
    /// the first part reads inside the record.
    pub line: Kept,
    pub marked: Marked,
}

/// the marked records' parts, among a loop of records most of which aren't marked.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Marked {
    /// each part's mean over the marked records kept, in [`PARTS`]'s order, less the clock read
    /// that ends it.
    pub parts: [f64; PARTS.len()],
    /// the marked records kept.
    pub kept: u32,
    /// the marked records across which the thread was switched out, set apart.
    pub switched: u32,
    /// the loop the marked records ran in, among the unmarked ones, timed whole. its switches
    /// against the plain records' say whether the marks changed what the thread did.
    pub mixed: Timed,
}

/// each thread's [`RecordParts`], when they record into one trace at once.
#[derive(Debug, Clone, PartialEq)]
pub struct Records {
    /// each thread's records, the count asked for shared out among the threads.
    pub each: u32,
    /// one clock read, the mean over as many back to back. each part is less it.
    pub read_ns: f64,
    pub threads: Vec<RecordParts>,
    /// the trace's finish after every thread's records, its wait step and then the rest of it.
    /// the rest builds no wait's line once the waits are taken. each is a wait over the waits the
    /// log held.
    pub finish: FinishParts,
    pub finish_rest: Spent,
}

/// one clock read's mean cost over `count` read back to back.
pub fn read_ns(count: u32) -> f64 {
    read_ns_by(&Machine, count)
}

fn read_ns_by(readings: &impl Readings, count: u32) -> f64 {
    let started = readings.clock();
    for _ in 0..count {
        black_box(readings.clock());
    }
    // the interval from the first read to the last holds the reads between and the last one.
    (readings.clock() - started) as f64 / (f64::from(count) + 1.0)
}

/// where a record's clock read each of its marks.
struct Stamps<'a, R> {
    readings: &'a R,
    at: [Option<u64>; MARKS],
}

impl<R: Readings> Stamps<'_, R> {
    fn mark(&mut self, mark: Mark) {
        self.at[mark as usize] = Some(self.readings.clock());
    }
}

/// [`Marked`] for `count` records, every `every`th run through `marked` and the rest through
/// `plain`. `marked` passes each [`Mark`] it reaches to the stamps it's given. a marked record
/// across which the thread was switched out is set apart as [`Kept`] sets a repetition apart. an
/// error names the first mark a marked record never reached.
fn parts_of<R: Readings>(
    readings: &R,
    count: u32,
    read_ns: f64,
    every: u32,
    mut marked: impl FnMut(u64, &mut Stamps<'_, R>),
    mut plain: impl FnMut(u64),
) -> std::io::Result<Marked> {
    let mut sums = [0u128; PARTS.len()];
    let (mut kept, mut switched) = (0u32, 0u32);
    let before = crate::wake::thread_usage();
    let started = Instant::now();
    for at in 0..u64::from(count) {
        if at % u64::from(every.max(1)) != 0 {
            plain(at);
            continue;
        }
        let mut stamps = Stamps {
            readings,
            at: [None; MARKS],
        };
        let ((), read) = unswitched(readings, || marked(at, &mut stamps));
        let mut marks = [0u64; MARKS];
        for (part, stamp) in stamps.at.iter().enumerate() {
            marks[part] = stamp.ok_or_else(|| {
                std::io::Error::other(format!("a measured record never reached its mark {part}"))
            })?;
        }
        let Some((start, end)) = read else {
            switched += 1;
            continue;
        };
        let mut from = start;
        for (part, to) in marks.into_iter().chain([end]).enumerate() {
            sums[part] += u128::from(to.saturating_sub(from));
            from = to;
        }
        kept += 1;
    }
    let mixed = Timed {
        ns: started.elapsed().as_nanos() as f64 / f64::from(count.max(1)),
        usage: since(before),
    };
    Ok(Marked {
        parts: sums.map(|sum| sum as f64 / f64::from(kept.max(1)) - read_ns),
        kept,
        switched,
        mixed,
    })
}

/// runs `each` on `threads` threads at once, each given the barrier they all start their steps on,
/// and gives back each thread's result in the order they were started.
fn on_threads<T: Send>(
    threads: NonZeroUsize,
    each: impl Fn(&Barrier) -> std::io::Result<T> + Sync,
) -> std::io::Result<Vec<T>> {
    let together = Barrier::new(threads.get());
    shikumi_parallel::thread::beside(|scope| {
        let started = (0..threads.get())
            .map(|_| scope.start("trace-cost", || each(&together)))
            .collect::<std::io::Result<Vec<_>>>()?;
        started
            .into_iter()
            .map(|thread| {
                thread
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })
            .collect()
    })
}

/// [`RecordParts`] for each of `threads` threads recording into one trace at once, over `count`
/// records shared out among them. each thread runs the plain records, the line alone, then the
/// mixed loop, each begun with every other thread's.
pub fn records(count: u32, threads: NonZeroUsize) -> std::io::Result<Records> {
    let each = (count / u32::try_from(threads.get()).unwrap_or(u32::MAX)).max(1);
    let read_ns = read_ns(count.max(1000));
    let trace = Trace::start();
    let every = mark_every(threads);
    let parts = on_threads(threads, |together| {
        thread_parts(each, read_ns, every, &trace, together)
    })?;
    let finish = finish_parts(&trace, read_ns);
    let finish_rest = per_wait(finish.waits, read_ns, || {
        black_box(trace.finish().ok());
    });
    Ok(Records {
        each,
        read_ns,
        threads: parts,
        finish,
        finish_rest,
    })
}

/// the record's line made alone `count` times on this thread, as the record makes it, each less
/// `read_ns`.
pub fn line_alone(count: u32, read_ns: f64) -> Kept {
    let trace = Trace::start();
    lines(
        count,
        read_ns,
        &trace,
        std::panic::Location::caller(),
        crate::monotonic_ns(),
    )
}

/// `count` lines a job's wait record makes, from `site` at times from `now`, made by the record's
/// own `pending`, each less `read_ns`.
fn lines(
    count: u32,
    read_ns: f64,
    trace: &Trace,
    site: &'static std::panic::Location<'static>,
    now: u64,
) -> Kept {
    kept(count, read_ns, |at| {
        black_box(
            trace
                .waits()
                .pending(WaitKind::Job, Some(site), None, JOB, job_times(now + at)),
        );
    })
}

/// what the measured records tag their waits with, a job made for watched task 1.
const JOB: Tags = Tags {
    task: Some(1),
    thread: None,
    counts: None,
    cpu_wait: None,
    on_cpu: None,
    unfinished_wait_ns: None,
};

/// a measured job's times, asked and begun at `at` and ended a nanosecond later.
fn job_times(at: u64) -> Times {
    Times {
        asked_ns: at,
        began_ns: at,
        ended_ns: at + 1,
    }
}

/// one thread's [`RecordParts`], over the records a build makes, a job's wait line each, one in
/// `every` marked.
fn thread_parts(
    count: u32,
    read_ns: f64,
    every: u32,
    trace: &Trace,
    together: &Barrier,
) -> std::io::Result<RecordParts> {
    let site = std::panic::Location::caller();
    let now = crate::monotonic_ns();
    let times = |at: u64| (now + at, now + at, now + at + 1);
    let plain = |at: u64| {
        trace
            .waits()
            .record(WaitKind::Job, Some(site), None, Some(1), times(at));
    };
    together.wait();
    let unmarked = kept(count, read_ns, plain);
    together.wait();
    let line = lines(count, read_ns, trace, site, now);
    together.wait();
    let marked = parts_of(
        &Machine,
        count,
        read_ns,
        every,
        |at, stamps| {
            trace.waits().record_marking(
                WaitKind::Job,
                Some(site),
                None,
                JOB,
                job_times(now + at),
                &mut |mark| stamps.mark(mark),
            );
        },
        plain,
    )?;
    Ok(RecordParts {
        plain: unmarked,
        line,
        marked,
    })
}

/// a base page's first write, timed on a page the process just mapped, which the write faults
/// in, against one on a page written before.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Touch {
    pub fresh: Kept,
    pub touched: Kept,
}

/// [`Touch`] over `count` pages, each write less `read_ns`, the faults and switches across each.
#[cfg(target_os = "linux")]
pub fn touch(count: u32, read_ns: f64) -> std::io::Result<Touch> {
    let page = page_size()?;
    let length = page * usize::try_from(count.max(1)).unwrap_or(usize::MAX);
    // SAFETY: an anonymous private mapping of `length` bytes, at an address the kernel picks. its
    // result is checked before any of it is touched.
    let mapped = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            length,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    if mapped == libc::MAP_FAILED {
        return Err(std::io::Error::last_os_error());
    }
    // base pages, so each page's first write is one fault whether or not the host backs a large
    // mapping with huge pages, where one fault maps many.
    // SAFETY: madvise on the whole live mapping made above, which it only advises.
    if unsafe { libc::madvise(mapped, length, libc::MADV_NOHUGEPAGE) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let first = mapped.cast::<u8>();
    let write = |at: u64| {
        let offset = usize::try_from(at).unwrap_or(0) * page;
        // SAFETY: `offset` is below `length`, inside the live, writable mapping made above.
        let byte = unsafe { first.add(offset) };
        // SAFETY: `byte` points inside the mapping, which is writable.
        unsafe { byte.write_volatile(1) };
    };
    let fresh = kept(count, read_ns, write);
    let touched = kept(count, read_ns, write);
    // SAFETY: the mapping made above, of that length, unmapped once.
    let unmapped = unsafe { libc::munmap(mapped, length) };
    if unmapped != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(Touch { fresh, touched })
}

/// the system's page size, as the kernel gives it.
#[cfg(target_os = "linux")]
fn page_size() -> std::io::Result<usize> {
    // SAFETY: sysconf reads a configuration value and takes no pointer.
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    usize::try_from(size).map_err(|_| std::io::Error::last_os_error())
}

/// one run of pushes read by [`split_pushes`], the pushes it named and the rest. each is a sum in
/// nanoseconds with every clock read taken off, and a count.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Split {
    named_ns: f64,
    named: u32,
    others_ns: f64,
    others: u32,
}

/// a run of pushes split in two by `starts`. the clock is read around each push it names, alone,
/// and the run of every other push is read whole. so a push too short for its own two clock reads
/// is still read, as the run less the named pushes and their reads. none for a run across which
/// the thread was switched out, as [`Kept`] sets one apart.
fn split_pushes(
    readings: &impl Readings,
    count: usize,
    read_ns: f64,
    starts: impl Fn(usize) -> bool,
    mut push: impl FnMut(usize),
) -> Option<Split> {
    let ((named, named_count), read) = unswitched(readings, || {
        let (mut named, mut named_count) = (0u64, 0u32);
        for at in 0..count {
            if starts(at) {
                let from = readings.clock();
                push(at);
                named += readings.clock() - from;
                named_count += 1;
            } else {
                push(at);
            }
        }
        (named, named_count)
    });
    let (first, last) = read?;
    let whole = (last - first) as f64;
    // the run holds each named push's two reads and the read that ends it. each named interval
    // holds one of its two.
    Some(Split {
        named_ns: named as f64 - f64::from(named_count) * read_ns,
        named: named_count,
        others_ns: whole - named as f64 - (f64::from(named_count) + 1.0) * read_ns,
        others: u32::try_from(count).unwrap_or(u32::MAX) - named_count,
    })
}

/// runs of pushes read by [`split_pushes`], added up, and how many were set apart.
#[derive(Debug, Clone, Copy, Default)]
struct Runs {
    named: f64,
    named_count: u32,
    others: f64,
    others_count: u32,
    switched: u32,
}

impl Runs {
    fn add(&mut self, run: Option<Split>) {
        match run {
            Some(split) => {
                self.named += split.named_ns;
                self.named_count += split.named;
                self.others += split.others_ns;
                self.others_count += split.others;
            }
            None => self.switched += 1,
        }
    }

    /// the named pushes' mean and the others'.
    fn means(&self) -> (f64, f64) {
        (
            self.named / f64::from(self.named_count.max(1)),
            self.others / f64::from(self.others_count.max(1)),
        )
    }
}

/// the log's chunk pushes split by whether each starts a page the chunk hadn't written yet. they're
/// read in a chunk just allocated, as the log's next chunk is, and in one written through before
/// and emptied, so its pages are touched. a page-starting push is read alone. the rest are read as
/// the run around them, which is long enough for its clock reads to be a small part of it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChunkPushes {
    pub fresh_page: f64,
    pub fresh_within: f64,
    pub touched_page: f64,
    pub touched_within: f64,
    /// how many of the first chunk's pushes start a page.
    pub page_starts: u32,
    /// a chunk's pushes, the log's chunk size.
    pub per_chunk: u32,
    /// the fresh chunks' pushes, all of them.
    pub pushes: u32,
    /// the fresh chunks and the touched ones across whose pushes the thread was switched out,
    /// set apart.
    pub fresh_switched: u32,
    pub touched_switched: u32,
    /// what the kernel counted of the thread across the fresh chunks' pushes.
    pub fresh_usage: Option<Usage>,
}

/// the bytes the wait log keeps for each record, before the trace finishes.
pub fn line_bytes() -> usize {
    std::mem::size_of::<Pending>()
}

/// [`ChunkPushes`] over about `pushes` pushes, in whole chunks of the log's size and at least
/// one, of the wait a record keeps.
#[cfg(target_os = "linux")]
pub fn chunk_pushes(pushes: u32, read_ns: f64) -> std::io::Result<ChunkPushes> {
    let per_chunk = u32::try_from(CHUNK).unwrap_or(u32::MAX);
    let chunks = (pushes / per_chunk).max(1);
    let page = page_size()?;
    let trace = Trace::start();
    let now = crate::monotonic_ns();
    let line = trace
        .waits()
        .pending(
            WaitKind::Job,
            Some(std::panic::Location::caller()),
            None,
            JOB,
            job_times(now),
        )
        .ok_or_else(|| std::io::Error::other("a measured wait from before its trace"))?;
    let size = std::mem::size_of::<(u64, Pending)>();
    // whether a chunk at `base` starts a page with its push at `at`.
    let starts = |base: usize, at: usize| {
        let start = (base + at * size) / page;
        at == 0
            || start != (base + (at - 1) * size) / page
            || (base + at * size + size - 1) / page != start
    };
    // one chunk's pushes, added to `runs`.
    let fill = |chunk: &mut Vec<(u64, Pending)>, runs: &mut Runs| {
        let base = chunk.as_ptr().addr();
        runs.add(split_pushes(
            &Machine,
            CHUNK,
            read_ns,
            |at| starts(base, at),
            |at| chunk.push((at as u64, line.clone())),
        ));
    };
    let mut fresh = Runs::default();
    let before = crate::wake::thread_usage();
    let mut made = Vec::with_capacity(usize::try_from(chunks).unwrap_or(0));
    for _ in 0..chunks {
        let mut chunk = Vec::with_capacity(CHUNK);
        fill(&mut chunk, &mut fresh);
        made.push(chunk);
    }
    let fresh_usage = since(before);
    black_box(&made);
    let mut touched = Runs::default();
    for chunk in &mut made {
        chunk.clear();
        fill(chunk, &mut touched);
    }
    let page_starts = made.first().map_or(0, |chunk| {
        let base = chunk.as_ptr().addr();
        (0..CHUNK).filter(|&at| starts(base, at)).count()
    });
    black_box(&made);
    let ((fresh_page, fresh_within), (touched_page, touched_within)) =
        (fresh.means(), touched.means());
    Ok(ChunkPushes {
        fresh_page,
        fresh_within,
        touched_page,
        touched_within,
        page_starts: u32::try_from(page_starts).unwrap_or(u32::MAX),
        per_chunk,
        pushes: chunks * per_chunk,
        fresh_switched: fresh.switched,
        touched_switched: touched.switched,
        fresh_usage,
    })
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    /// a planted clock, switch count and CPU time. each read gives the time and then costs `read`
    /// ns. the test plants the time, the switches and the CPU spent between reads, so every
    /// reading of it is exact whatever the machine runs and however the test was built.
    struct Planted {
        now: Cell<u64>,
        read: u64,
        switches: Cell<u64>,
        cpu: Cell<u64>,
    }

    impl Planted {
        fn new(read: u64) -> Self {
            Self {
                now: Cell::new(0),
                read,
                switches: Cell::new(0),
                cpu: Cell::new(0),
            }
        }

        /// `ns` passes on the clock, as work between reads.
        fn spend(&self, ns: u64) {
            self.now.set(self.now.get() + ns);
        }

        /// the process spends `ns` of CPU time, on however many threads.
        fn burn(&self, ns: u64) {
            self.cpu.set(self.cpu.get() + ns);
        }

        /// the thread is switched out.
        fn switch(&self) {
            self.switches.set(self.switches.get() + 1);
        }
    }

    impl Readings for Planted {
        fn clock(&self) -> u64 {
            let now = self.now.get();
            self.now.set(now + self.read);
            now
        }

        fn switches(&self) -> Option<u64> {
            Some(self.switches.get())
        }

        fn cpu(&self) -> Option<u64> {
            Some(self.cpu.get())
        }
    }

    const READ: u64 = 25;

    /// a planted record whose parts spend `costs`, passing each mark between them to `mark`.
    fn planted(clock: &Planted, costs: [u64; PARTS.len()], mark: &mut dyn FnMut(Mark)) {
        for (cost, &at) in costs.iter().zip(Mark::ALL) {
            clock.spend(*cost);
            mark(at);
        }
        clock.spend(costs[MARKS]);
    }

    fn as_f64(costs: [u64; PARTS.len()]) -> [f64; PARTS.len()] {
        costs.map(|cost| cost as f64)
    }

    // a clock read's cost reads as exactly what one read costs.
    #[test]
    fn a_clock_read_reads_its_cost() {
        assert_eq!(read_ns_by(&Planted::new(READ), 1000), READ as f64);
    }

    // each part reads exactly what was spent between its two marks, less one read, and the
    // parts add up to the same records read with no mark. here a part is spent 0 to 7000 ns, and
    // the third has 3000 ns more spent in it than its planted cost, which it reads too.
    #[test]
    fn each_part_reads_what_was_spent_between_its_marks() {
        let clock = Planted::new(READ);
        let mut costs: [u64; PARTS.len()] = [0, 1000, 2000, 3000, 4000, 5000, 6000, 7000];
        costs[2] += 3000;
        let marked = parts_of(
            &clock,
            200,
            READ as f64,
            1,
            |_, stamps| planted(&clock, costs, &mut |mark| stamps.mark(mark)),
            |_| {},
        )
        .unwrap();
        assert_eq!((marked.parts, marked.kept), (as_f64(costs), 200));
        let plain = kept_by(&clock, 200, READ as f64, |_| {
            planted(&clock, costs, &mut |_| {});
        });
        assert_eq!(plain.ns, costs.iter().sum::<u64>() as f64);
        assert_eq!(marked.parts.iter().sum::<f64>(), plain.ns);
    }

    // a record across which the thread was switched out is set apart, and the rest read as
    // before. record 7 spends 2 ms more and is switched out in its fourth part.
    #[test]
    fn a_switched_record_is_set_apart() {
        let clock = Planted::new(READ);
        let costs: [u64; PARTS.len()] = [100, 200, 300, 400, 500, 600, 700, 800];
        let marked = parts_of(
            &clock,
            200,
            READ as f64,
            1,
            |at, stamps| {
                planted(&clock, costs, &mut |mark| {
                    stamps.mark(mark);
                    if at == 7 && mark == Mark::Found {
                        clock.spend(2_000_000);
                        clock.switch();
                    }
                });
            },
            |_| {},
        )
        .unwrap();
        assert_eq!(
            (marked.parts, marked.kept, marked.switched),
            (as_f64(costs), 199, 1)
        );
        let plain = kept_by(&clock, 200, READ as f64, |at| {
            planted(&clock, costs, &mut |_| {});
            if at == 7 {
                clock.spend(2_000_000);
                clock.switch();
            }
        });
        assert_eq!(
            (plain.ns, plain.kept, plain.switched),
            (costs.iter().sum::<u64>() as f64, 199, 1)
        );
    }

    // only the marked records among the rest are read, and the rest are run unmarked, one in
    // sixteen of 160.
    #[test]
    fn one_record_in_so_many_is_marked() {
        let clock = Planted::new(READ);
        let costs = [10; PARTS.len()];
        let unmarked = Cell::new(0u32);
        let marked = parts_of(
            &clock,
            160,
            READ as f64,
            16,
            |_, stamps| planted(&clock, costs, &mut |mark| stamps.mark(mark)),
            |_| unmarked.set(unmarked.get() + 1),
        )
        .unwrap();
        assert_eq!(
            (marked.parts, marked.kept, unmarked.get()),
            (as_f64(costs), 10, 150)
        );
    }

    // a record that misses a mark is refused, naming the mark.
    #[test]
    fn a_record_that_misses_a_mark_is_refused() {
        let clock = Planted::new(READ);
        let refused = parts_of(
            &clock,
            1,
            READ as f64,
            1,
            |_, stamps| {
                for at in Mark::ALL.iter().copied().filter(|&at| at != Mark::Locked) {
                    stamps.mark(at);
                }
            },
            |_| {},
        )
        .unwrap_err();
        assert!(refused.to_string().contains("mark 3"), "{refused}");
    }

    // a part read inside the record reads exactly as the same part read alone, extra time spent
    // in it included.
    #[test]
    fn a_part_reads_the_same_inside_the_record_and_alone() {
        let clock = Planted::new(READ);
        let costs: [u64; PARTS.len()] = [3000 + 3000, 500, 500, 500, 500, 500, 500, 500];
        let marked = parts_of(
            &clock,
            400,
            READ as f64,
            1,
            |_, stamps| planted(&clock, costs, &mut |mark| stamps.mark(mark)),
            |_| {},
        )
        .unwrap();
        let alone = kept_by(&clock, 400, READ as f64, |_| clock.spend(costs[0]));
        assert_eq!(marked.parts[0], alone.ns);
    }

    // pushes too short for their own two reads read exactly what each spent, as the run less the
    // pushes read alone and every read. every tenth push spends 2000 ns and is read alone. the
    // rest spend 7 ns, and 3000 ns more is spent in each of the rest, which they read too. a run
    // across which the thread was switched out is set apart.
    #[test]
    fn a_batched_push_reads_what_it_spent() {
        let clock = Planted::new(READ);
        let mut runs = Runs::default();
        for run in 0..10 {
            runs.add(split_pushes(
                &clock,
                1000,
                READ as f64,
                |at| at % 10 == 0,
                |at| {
                    clock.spend(if at % 10 == 0 { 2000 } else { 7 + 3000 });
                    if run == 3 && at == 7 {
                        clock.switch();
                    }
                },
            ));
        }
        assert_eq!(
            (
                runs.means(),
                runs.named_count,
                runs.others_count,
                runs.switched
            ),
            ((2000.0, 3007.0), 900, 8100, 1)
        );
        let mut short = Runs::default();
        short.add(split_pushes(
            &clock,
            1000,
            READ as f64,
            |_| false,
            |_| {
                clock.spend(7);
            },
        ));
        assert_eq!(short.means().1, 7.0);
    }

    // a step done once over many waits reads its time a wait. 30 µs over 1000 waits is 30 ns
    // a wait, and the reading is set apart when the thread was switched out across it.
    #[test]
    fn a_step_over_many_waits_reads_its_time_a_wait() {
        let clock = Planted::new(READ);
        let once = per_wait_by(&clock, 1000, READ as f64, || clock.spend(30_000)).wall;
        assert_eq!((once.ns, once.kept, once.switched), (30.0, 1, 0));
        let switched = per_wait_by(&clock, 1000, READ as f64, || {
            clock.spend(30_000);
            clock.switch();
        })
        .wall;
        assert_eq!((switched.kept, switched.switched), (0, 1));
    }

    // a step spread over threads reads its CPU time beside its wall time. 30 µs on the clock and
    // 120 µs of CPU, as four threads working through it at once spend, over 1000 waits is 30 ns
    // and 120 ns a wait.
    #[test]
    fn a_step_reads_its_cpu_time_beside_its_wall_time() {
        let clock = Planted::new(READ);
        let spent = per_wait_by(&clock, 1000, READ as f64, || {
            clock.spend(30_000);
            clock.burn(120_000);
        });
        assert_eq!((spent.wall.ns, spent.cpu_ns), (30.0, Some(120.0)));
    }

    // the machine's CPU reading counts the CPU a step burns on another thread, one that spins
    // until it has run 20 ms on a CPU of its own, however long the machine kept it off one.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_machine_counts_another_thread_s_cpu() {
        let spent = per_wait(1, read_ns(1000), || {
            shikumi_parallel::thread::beside(|scope| {
                let started = scope
                    .start("trace-cost", || {
                        crate::on_cpu_for(std::time::Duration::from_millis(20));
                    })
                    .unwrap();
                started.join().unwrap();
            });
        });
        assert!(spent.cpu_ns.unwrap() >= 10_000_000.0, "{spent:?}");
    }

    // the finish's wait step is read once, over a trace's recorded waits.
    #[test]
    fn the_finish_s_wait_steps_are_each_read_once() {
        let trace = Trace::start();
        let now = crate::monotonic_ns();
        for at in 0..100 {
            trace.waits().record(
                WaitKind::Job,
                None,
                None,
                Some(1),
                (now + at, now + at, now + at + 1),
            );
        }
        let parts = finish_parts(&trace, read_ns(1000));
        assert_eq!(
            (parts.waits, parts.take.wall.kept + parts.take.wall.switched),
            (100, 1)
        );
        assert!(trace.finish().unwrap().waits.is_empty());
    }

    // the machine's readings set apart a repetition across which the thread sleeps, which the
    // kernel counts as a switch.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_machine_s_readings_set_apart_a_sleep() {
        let slept = kept(20, read_ns(1000), |at| {
            if at == 7 {
                shikumi_parallel::pause(std::time::Duration::from_millis(1));
            }
        });
        assert!(slept.switched >= 1, "{slept:?}");
    }

    // a planted switch reads as one. each repetition sleeps, which the kernel counts as a
    // voluntary switch.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_planted_switch_reads_as_one() {
        let slept = timed(20, |_| {
            shikumi_parallel::pause(std::time::Duration::from_millis(1));
        });
        let usage = slept.usage.expect("this kernel counts a thread's switches");
        assert!(usage.voluntary_switches >= 20, "{slept:?}");
    }

    // a fresh page's first write counts its fault. each of 512 pages just mapped faults once.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_fresh_page_s_first_write_counts_its_fault() {
        let touch = touch(512, read_ns(1000)).unwrap();
        let fresh = touch
            .fresh
            .usage
            .expect("this kernel counts a thread's faults");
        assert!(fresh.minor_faults >= 512, "{touch:?}");
    }

    // every part of a real record is read for every thread recording at once, a mark reached
    // in each, the line made alone, and a log's chunk pushes split by page.
    #[test]
    fn every_part_of_a_real_record_is_read_for_every_thread() {
        let records = records(4000, NonZeroUsize::new(2).unwrap()).unwrap();
        assert_eq!((records.each, records.threads.len()), (2000, 2));
        for thread in &records.threads {
            assert_eq!(
                thread.marked.kept + thread.marked.switched,
                2000 / MARK_EVERY
            );
            assert_eq!(thread.plain.kept + thread.plain.switched, 2000);
        }
        // the finish after them reads every wait both threads recorded, plain and marked loops
        // alike, once each step.
        let finish = records.finish;
        assert_eq!(finish.waits, 2 * 2 * 2000);
        for step in [finish.take, records.finish_rest] {
            assert_eq!(step.wall.kept + step.wall.switched, 1, "{records:?}");
        }
        let one = super::records(100, NonZeroUsize::MIN).unwrap();
        let marked = one.threads[0].marked;
        assert_eq!(marked.kept + marked.switched, 100);
        #[cfg(target_os = "linux")]
        {
            let pushes = chunk_pushes(u32::try_from(4 * CHUNK).unwrap(), records.read_ns).unwrap();
            assert!(pushes.page_starts > 0, "{pushes:?}");
            assert_eq!(pushes.pushes, 4 * pushes.per_chunk);
        }
    }
}
