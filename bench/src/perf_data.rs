//! reads perf.data files for the late-step and fault breakdowns. it keeps what a capture holds
//! inside given windows, as [`Read`] lists it, walking the data section's pieces side by side on
//! the pool. it also counts a capture's records by type, and names a sample's kernel addresses
//! from the kernel's symbols.
//!
//! why the bench decodes captures itself rather than through `perf script` is in
//! docs/architecture/bench.md, under "Reading perf.data". the maintained reader, linux-perf-data
//! 0.13.0, walks one cursor in time order (src/file_reader.rs, `PerfRecordIter::next_record`),
//! so it would read on one core as perf does.
//!
//! the format is perf's own, as tools/perf/util/header.h and include/uapi/linux/perf_event.h have
//! it at linux-7.3. a file header names the attribute and data sections. the data section's
//! records follow, each led by an 8-byte header with its type and size.

use std::collections::BTreeMap;
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;

use shikumi_parallel::rayon::prelude::*;

shikumi_closed::closed_set! {
    /// a record type, by its number in include/uapi/linux/perf_event.h and
    /// tools/lib/perf/include/perf/event.h at linux-7.3, with its name as `perf_event__names` in
    /// tools/perf/util/event.c has it. a type with no entry here is counted under its number.
    enum Kind (number: u32, name: &'static str) {
        Mmap => { number: 1, name: "MMAP" },
        Lost => { number: 2, name: "LOST" },
        Comm => { number: 3, name: "COMM" },
        Exit => { number: 4, name: "EXIT" },
        Throttle => { number: 5, name: "THROTTLE" },
        Unthrottle => { number: 6, name: "UNTHROTTLE" },
        Fork => { number: 7, name: "FORK" },
        Read => { number: 8, name: "READ" },
        Sample => { number: 9, name: "SAMPLE" },
        Mmap2 => { number: 10, name: "MMAP2" },
        Aux => { number: 11, name: "AUX" },
        ItraceStart => { number: 12, name: "ITRACE_START" },
        LostSamples => { number: 13, name: "LOST_SAMPLES" },
        Switch => { number: 14, name: "SWITCH" },
        SwitchCpuWide => { number: 15, name: "SWITCH_CPU_WIDE" },
        Namespaces => { number: 16, name: "NAMESPACES" },
        Ksymbol => { number: 17, name: "KSYMBOL" },
        BpfEvent => { number: 18, name: "BPF_EVENT" },
        Cgroup => { number: 19, name: "CGROUP" },
        TextPoke => { number: 20, name: "TEXT_POKE" },
        AuxOutputHwId => { number: 21, name: "AUX_OUTPUT_HW_ID" },
        CallchainDeferred => { number: 22, name: "CALLCHAIN_DEFERRED" },
        Attr => { number: 64, name: "ATTR" },
        EventType => { number: 65, name: "EVENT_TYPE" },
        TracingData => { number: 66, name: "TRACING_DATA" },
        BuildId => { number: 67, name: "BUILD_ID" },
        FinishedRound => { number: 68, name: "FINISHED_ROUND" },
        IdIndex => { number: 69, name: "ID_INDEX" },
        AuxtraceInfo => { number: 70, name: "AUXTRACE_INFO" },
        Auxtrace => { number: 71, name: "AUXTRACE" },
        AuxtraceError => { number: 72, name: "AUXTRACE_ERROR" },
        ThreadMap => { number: 73, name: "THREAD_MAP" },
        CpuMap => { number: 74, name: "CPU_MAP" },
        StatConfig => { number: 75, name: "STAT_CONFIG" },
        Stat => { number: 76, name: "STAT" },
        StatRound => { number: 77, name: "STAT_ROUND" },
        EventUpdate => { number: 78, name: "EVENT_UPDATE" },
        TimeConv => { number: 79, name: "TIME_CONV" },
        Feature => { number: 80, name: "FEATURE" },
        Compressed => { number: 81, name: "COMPRESSED" },
        FinishedInit => { number: 82, name: "FINISHED_INIT" },
        Compressed2 => { number: 83, name: "COMPRESSED2" },
        BpfMetadata => { number: 84, name: "BPF_METADATA" },
        SchedstatCpu => { number: 85, name: "SCHEDSTAT_CPU" },
        SchedstatDomain => { number: 86, name: "SCHEDSTAT_DOMAIN" },
    }
}

/// each record type by its number, built from [`Kind::ALL`] once, since every record a walk reads
/// is looked up by its number.
const BY_NUMBER: [Option<Kind>; 128] = {
    let mut table = [None; 128];
    let mut at = 0;
    while at < Kind::ALL.len() {
        let kind = Kind::ALL[at];
        table[kind.number() as usize] = Some(kind);
        at += 1;
    }
    table
};

impl Kind {
    fn of(number: u32) -> Option<Self> {
        BY_NUMBER.get(number as usize).copied().flatten()
    }
}

/// `perf_event_attr`'s flag bits, by their place in its bitfield word at offset 40.
const FREQ: u64 = 1 << 10;
const SAMPLE_ID_ALL: u64 = 1 << 18;
const USE_CLOCKID: u64 = 1 << 25;
/// `CLOCK_MONOTONIC` as include/uapi/linux/time.h numbers it at linux-7.3.
const CLOCK_MONOTONIC: i32 = 1;

const IP: u64 = 1 << 0;
const TID: u64 = 1 << 1;
const TIME: u64 = 1 << 2;
const ADDR: u64 = 1 << 3;
const READ: u64 = 1 << 4;
const CALLCHAIN: u64 = 1 << 5;
const ID: u64 = 1 << 6;
const CPU: u64 = 1 << 7;
const PERIOD: u64 = 1 << 8;
const STREAM_ID: u64 = 1 << 9;
const RAW: u64 = 1 << 10;
const IDENTIFIER: u64 = 1 << 16;

/// `PERF_TYPE_TRACEPOINT`, whose attribute's config is the tracepoint's id in its format text.
const TRACEPOINT: u32 = 2;
const SOFTWARE: u32 = 1;
const MMAP_BUILD_ID: u16 = 1 << 14;
const SW_DUMMY: u64 = 9;
/// `HEADER_TRACING_DATA`'s bit among the file header's feature bits (tools/perf/util/header.h at
/// linux-7.3).
const TRACING_DATA: u32 = 1;
/// the scheduler tracepoints whose `pid` field names the task woken, each fired in the context of
/// the task that woke it: sched_waking always, the others where the wakeup isn't queued to the
/// target CPU (kernel/sched/core.c's `try_to_wake_up` at linux-7.3).
const WAKING: &[&str] = &["sched_waking", "sched_wakeup", "sched_wakeup_new"];

/// a callchain's markers of where its frames ran, as the kernel writes them among the addresses.
const CONTEXT_KERNEL: u64 = -128i64 as u64;
const CONTEXT_USER: u64 = -512i64 as u64;
const CONTEXT_MAX: u64 = -4095i64 as u64;

/// one sample of a capture's event, a context switch's or a fault's: the task, where and when,
/// with its kernel frames' addresses, innermost first, where the event records a chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sample {
    pub pid: i64,
    pub tid: i64,
    pub cpu: u32,
    pub at_ns: u64,
    pub kernel: Vec<u64>,
    /// its user frames' addresses, innermost first, where the capture records user chains. empty
    /// in one recorded with `--kernel-callchains`.
    pub user: Vec<u64>,
    /// the address the event names, for an event recorded with `-d`, such as a fault's.
    pub addr: Option<u64>,
}

/// a region a process mapped from `at_ns` on, as an MMAP or MMAP2 record says: `len` bytes from
/// `start`, the file's bytes from `pgoff`, or a name in brackets or `//anon` for none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mapping {
    pub pid: i64,
    pub at_ns: u64,
    pub start: u64,
    pub len: u64,
    pub pgoff: u64,
    pub file: String,
    /// the mapped file's identity, from an MMAP2 record that carries it. none from an MMAP record,
    /// or one carrying a build id in its place.
    pub id: Option<FileId>,
}

/// a file as the kernel knows it while it's mapped: its device, major and minor, and its inode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileId {
    pub dev: (u32, u32),
    pub ino: u64,
}

/// one scheduler wakeup: the task that woke `wakee`, where and when, with its kernel frames'
/// addresses, innermost first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wake {
    pub pid: i64,
    pub tid: i64,
    pub cpu: u32,
    pub at_ns: u64,
    pub wakee: i64,
    pub kernel: Vec<u64>,
}

/// a task's command as a COMM record named it from `at_ns` on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Comm {
    pub pid: i64,
    pub tid: i64,
    pub at_ns: u64,
    pub comm: String,
}

/// what a read keeps: the samples and wakeups inside its windows, every thread's COMM records,
/// where the capture's kernel image was, which says which boot's symbols name its addresses, and
/// where its ring buffers lost records.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Read {
    pub samples: Vec<Sample>,
    pub wakes: Vec<Wake>,
    pub comms: Vec<Comm>,
    /// the kernel's `_text` as the capture's kernel map record has it, when it has one.
    pub kernel_text: Option<u64>,
    /// every MMAP and MMAP2 record of the capture, by time: a region mapped before a window is
    /// still where an address in it lands.
    pub mappings: Vec<Mapping>,
    pub losses: Losses,
}

/// what a read of more windows of a capture keeps: the samples inside them and every main
/// thread's COMM records among the rounds it walked. a capture's losses come only from the read
/// that walked all of it, since placing one needs the records before it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Within {
    pub samples: Vec<Sample>,
    pub wakes: Vec<Wake>,
    pub comms: Vec<Comm>,
}

/// records a CPU's ring buffer lost, as a LOST record placed them: after the last switch sample
/// written on `cpu` before it, none when there was none, and before the record written right after
/// it, whose time `at_ns` is.
///
/// kernel/events/ring_buffer.c's `__perf_output_begin` at linux-7.3 counts what it can't write and
/// writes the count as a LOST record just before the next record it has room for, both stamped
/// from that next record's sample data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Loss {
    pub cpu: u32,
    pub after_ns: Option<u64>,
    pub at_ns: u64,
    pub lost: u64,
}

/// a capture's losses, indexed by when each lies, so whether a stretch between two records could
/// have lost one is answered without walking them all.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Losses {
    places: Vec<Loss>,
    /// what LOST_SAMPLES records with no time give. perf writes one per event and CPU as the
    /// capture ends, counting every record that event lost (tools/perf/builtin-record.c's
    /// `record__read_lost_samples` at linux-7.3). so it places nothing the LOST records didn't.
    /// the records it counts past theirs were never followed by a record in their buffer, so they
    /// lie past its last one.
    counted: u64,
    all: Reach,
    by_cpu: BTreeMap<u32, Reach>,
}

/// losses in the order of the records written after them, each with the earliest time any loss
/// from it on could lie after, none for one with no record before it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Reach {
    at: Vec<u64>,
    after_min: Vec<Option<u64>>,
}

impl Reach {
    fn of<'a>(losses: impl Iterator<Item = &'a Loss>) -> Self {
        let mut pairs: Vec<(u64, Option<u64>)> =
            losses.map(|loss| (loss.at_ns, loss.after_ns)).collect();
        pairs.sort_unstable();
        // each loss's least `after` among it and every later one. `None` orders first, so a loss
        // with no record before it reaches back to any time.
        let mut after_min: Vec<Option<u64>> = pairs.iter().map(|(_, after)| *after).collect();
        for k in (0..after_min.len().saturating_sub(1)).rev() {
            after_min[k] = after_min[k].min(after_min[k + 1]);
        }
        Self {
            at: pairs.into_iter().map(|(at, _)| at).collect(),
            after_min,
        }
    }

    fn over(&self, from_ns: u64, to_ns: u64) -> bool {
        let k = self.at.partition_point(|at| *at <= from_ns);
        self.after_min
            .get(k)
            .is_some_and(|after| after.is_none_or(|after| after < to_ns))
    }
}

impl Losses {
    fn new(places: Vec<Loss>, counted: u64) -> Self {
        let mut cpus: BTreeMap<u32, Vec<&Loss>> = BTreeMap::new();
        for loss in &places {
            cpus.entry(loss.cpu).or_default().push(loss);
        }
        let by_cpu = cpus
            .into_iter()
            .map(|(cpu, losses)| (cpu, Reach::of(losses.into_iter())))
            .collect();
        let mut places = places;
        places.sort_unstable_by_key(|loss| (loss.at_ns, loss.cpu));
        Self {
            all: Reach::of(places.iter()),
            by_cpu,
            places,
            counted,
        }
    }

    /// whether records lost on `cpu`, or on any CPU when it's none, could lie between two records
    /// stamped `from_ns` and `to_ns`, on the capture's clock.
    pub fn over(&self, cpu: Option<u32>, from_ns: u64, to_ns: u64) -> bool {
        match cpu {
            Some(cpu) => self
                .by_cpu
                .get(&cpu)
                .is_some_and(|reach| reach.over(from_ns, to_ns)),
            None => self.all.over(from_ns, to_ns),
        }
    }

    /// every place a LOST record gave, in the order of their times.
    pub fn places(&self) -> &[Loss] {
        &self.places
    }

    /// the records perf counted lost as the capture ended, placed or not.
    pub fn counted(&self) -> u64 {
        self.counted
    }
}

/// one event's attribute, as the capture's header gives it.
#[derive(Debug, Clone)]
struct Attr {
    /// which fields its samples carry.
    sample_type: u64,
    /// whether its records other than samples carry the sample id fields too.
    sample_id_all: bool,
    /// the ids its samples name it by.
    ids: Vec<u64>,
    /// the clock its times are on, none when it names none.
    clock: Option<i32>,
    /// where a wakeup tracepoint's raw record holds the woken task's pid, none for any other
    /// event.
    waking: Option<usize>,
    /// the events between two samples, `sample_period`, for an event sampled at a fixed period.
    /// none for one sampled at a frequency, whose period moves sample to sample.
    period: Option<u64>,
    /// whether the event is perf's dummy, a software event that counts nothing.
    dummy: bool,
}

/// what a perf.data file's header says: its events, and where its data section lies.
#[derive(Debug)]
struct Header {
    attrs: Vec<Attr>,
    data_at: u64,
    end: u64,
}

/// a span of the data section between two of perf's FINISHED_ROUND records, with the first and
/// last time its samples carry. a round's samples aren't in time order with the next round's, so
/// a time is found by the span of times each round holds, not by the rounds' order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Round {
    from: u64,
    to: u64,
    first_ns: u64,
    last_ns: u64,
}

/// a capture's rounds as a first read found them, so a later read of a few more windows walks only
/// the rounds that hold samples in them rather than the whole file again.
#[derive(Debug, Clone)]
pub struct Rounds {
    path: std::path::PathBuf,
    rounds: Vec<Round>,
}

/// the samples of `path` whose time falls in one of `windows` (each from, to, in ns on the
/// capture's clock), read on the pool, and the capture's rounds. the records carry no index, so
/// the data section is split where perf ended a round of flushing its ring buffers (a
/// FINISHED_ROUND record), each piece is walked on its own, and what the walks keep comes back in
/// time order.
pub fn read(path: &Path, windows: &[(u64, u64)]) -> Result<(Read, Rounds), String> {
    // pieces of at least a MiB each: a smaller one costs more to find and hand out than to walk.
    let size = std::fs::metadata(path)
        .map_err(|e| format!("reading {}: {e}", path.display()))?
        .len();
    let pieces = (shikumi_parallel::threads().max(1) * 4).min((size >> 20).max(1) as usize);
    read_split(path, windows, pieces)
}

/// [`read`], with the data section cut into at most `pieces` before each is walked, so a test can
/// show that how it's cut changes nothing it reads.
pub fn read_split(
    path: &Path,
    windows: &[(u64, u64)],
    pieces: usize,
) -> Result<(Read, Rounds), String> {
    let file = File::open(path).map_err(|e| format!("opening {}: {e}", path.display()))?;
    let Header {
        attrs,
        data_at,
        end,
    } = header(&file, path)?;
    monotonic(&attrs, path)?;
    let windows = merged(windows);
    let spans = spans_of(&file, data_at, end, pieces)?;
    let walked = walk_all(&file, path, &spans, &attrs, &windows)?;
    // a loss first in its span had the records before it walked by an earlier span.
    let mut last: BTreeMap<u32, u64> = BTreeMap::new();
    let mut places = Vec::new();
    let mut counted = 0;
    let mut read = Read::default();
    let mut rounds = Vec::new();
    let (mut samples, mut wakes, mut comms, mut mappings) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for piece in walked {
        places.extend(piece.places.into_iter().map(|loss| Loss {
            after_ns: loss.after_ns.or_else(|| last.get(&loss.cpu).copied()),
            ..loss
        }));
        last.extend(piece.last);
        counted += piece.counted;
        samples.push(piece.samples);
        wakes.push(piece.wakes);
        comms.push(piece.comms);
        read.kernel_text = read.kernel_text.or(piece.kernel_text);
        mappings.push(piece.mappings);
        rounds.extend(piece.rounds);
    }
    let ((samples, mappings), (wakes, comms)) = shikumi_parallel::rayon::join(
        || {
            shikumi_parallel::rayon::join(
                || by_time(samples, |sample| sample.at_ns),
                || by_time(mappings, |mapping| mapping.at_ns),
            )
        },
        || {
            shikumi_parallel::rayon::join(
                || by_time(wakes, |wake| wake.at_ns),
                || by_time(comms, |comm| comm.at_ns),
            )
        },
    );
    (read.samples, read.mappings, read.wakes, read.comms) = (samples, mappings, wakes, comms);
    read.losses = Losses::new(places, counted);
    Ok((
        read,
        Rounds {
            path: path.to_owned(),
            rounds,
        },
    ))
}

/// `pieces`' items in one list by `at_ns`, those at the same time in their pieces' order. a
/// system-wide capture's pieces hold millions of records of 70 bytes and more, and a sort of the
/// records themselves moves each one many times, so only their times are sorted, on the pool,
/// and each record is moved once, to its place.
fn by_time<T: Send + Sync>(pieces: Vec<Vec<T>>, at_ns: impl Fn(&T) -> u64 + Send + Sync) -> Vec<T> {
    let at_ns = &at_ns;
    let mut order: Vec<(u64, usize, usize)> = pieces
        .par_iter()
        .enumerate()
        .flat_map_iter(|(piece, items)| {
            items
                .iter()
                .enumerate()
                .map(move |(index, item)| (at_ns(item), piece, index))
        })
        .collect();
    order.par_sort_unstable();
    let mut pieces: Vec<Vec<Option<T>>> = pieces
        .into_iter()
        .map(|items| items.into_iter().map(Some).collect())
        .collect();
    order
        .into_iter()
        .filter_map(|(_, piece, index)| pieces[piece][index].take())
        .collect()
}

/// refuses a capture whose events aren't all timed on the monotonic clock: its times are put
/// against the trace's, which are on that clock, and perf's own default clock is another.
fn monotonic(attrs: &[Attr], path: &Path) -> Result<(), String> {
    match attrs
        .iter()
        .find(|attr| attr.clock != Some(CLOCK_MONOTONIC))
    {
        None => Ok(()),
        Some(Attr { clock: None, .. }) => Err(format!(
            "{} is on perf's default clock, not the monotonic one: record it with -k \
             CLOCK_MONOTONIC",
            path.display()
        )),
        Some(Attr {
            clock: Some(clock), ..
        }) => Err(format!(
            "{} is on clock {clock}, not the monotonic one: record it with -k CLOCK_MONOTONIC",
            path.display()
        )),
    }
}

/// refuses `path` unless every event of it is timed on the monotonic clock, for a capture another
/// program decodes.
pub fn check_clock(path: &Path) -> Result<(), String> {
    let file = File::open(path).map_err(|e| format!("opening {}: {e}", path.display()))?;
    monotonic(&header(&file, path)?.attrs, path)
}

/// the fixed period every event of `path` with call chains is sampled at: for a cpu-clock
/// capture, the nanoseconds each sample stands for. refuses a capture sampled at a frequency,
/// whose samples each stand for a different time, and one whose events disagree.
pub fn sample_period(path: &Path) -> Result<u64, String> {
    let file = File::open(path).map_err(|e| format!("opening {}: {e}", path.display()))?;
    let attrs = header(&file, path)?.attrs;
    let mut periods = attrs
        .iter()
        .filter(|attr| attr.sample_type & CALLCHAIN != 0)
        .map(|attr| {
            attr.period.filter(|period| *period > 0).ok_or_else(|| {
                format!(
                    "{} is sampled at a frequency, not a fixed period: record it with -c",
                    path.display()
                )
            })
        });
    let first = periods
        .next()
        .ok_or_else(|| format!("{} has no event with call chains", path.display()))??;
    for period in periods {
        if period? != first {
            return Err(format!(
                "{}'s events are sampled at different periods",
                path.display()
            ));
        }
    }
    Ok(first)
}

/// the data section from `data_at` to `end` cut into at most `pieces` spans, each starting and
/// ending on a record: the cuts fall where perf ended a round, each checked by walking the records
/// after it.
fn spans_of(file: &File, data_at: u64, end: u64, pieces: usize) -> Result<Vec<(u64, u64)>, String> {
    let width = (end - data_at).div_ceil(pieces.max(1) as u64).max(8);
    let starts: Vec<u64> = (1..pieces as u64)
        .map(|k| data_at + k * width)
        .filter(|start| *start < end)
        .collect();
    let mut splits: Vec<u64> = starts
        .par_iter()
        .map(|start| round_after(file, *start, end, data_at))
        .collect::<Result<Vec<_>, String>>()?
        .into_iter()
        .flatten()
        .collect();
    splits.push(data_at);
    splits.push(end);
    splits.sort_unstable();
    splits.dedup();
    Ok(splits.windows(2).map(|pair| (pair[0], pair[1])).collect())
}

/// how many records of each type `path`'s data section holds, its records walked on the pool.
/// perf's `report --stats` totals are these counts, its TOTAL their sum, so a capture is counted on
/// every core rather than by perf on one. every record the kernel wrote has to name one of the
/// capture's own events, so a capture with a record from another capture in it is refused where
/// that record lies. perf's `report -D` stops there without a word, and every read after it misses
/// the rest. a capture of compressed records is refused, since the events inside them aren't
/// counted here.
pub fn record_counts(path: &Path) -> Result<BTreeMap<u32, u64>, String> {
    let file = File::open(path).map_err(|e| format!("opening {}: {e}", path.display()))?;
    let Header {
        attrs,
        data_at,
        end,
        ..
    } = header(&file, path)?;
    let size = end - data_at;
    let pieces = (shikumi_parallel::threads().max(1) * 4).min((size >> 20).max(1) as usize);
    let spans = spans_of(&file, data_at, end, pieces)?;
    // every piece is walked and kept in file order, so a capture with several bad records is
    // refused at the first of them, whichever piece finishes first.
    let walked: Vec<Result<BTreeMap<u32, u64>, String>> = spans
        .par_iter()
        .map(|(from, to)| count(&file, &attrs, *from, *to))
        .collect();
    let counted: Vec<BTreeMap<u32, u64>> = walked
        .into_iter()
        .collect::<Result<Vec<_>, String>>()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let mut counts = BTreeMap::new();
    for piece in counted {
        for (kind, n) in piece {
            *counts.entry(kind).or_default() += n;
        }
    }
    for kind in [Kind::Compressed, Kind::Compressed2] {
        if counts.contains_key(&kind.number()) {
            return Err(format!(
                "{} holds compressed records, whose events this doesn't count",
                path.display()
            ));
        }
    }
    Ok(counts)
}

/// how many PERF_RECORD_SWITCH records `counts`, as [`record_counts`] gives them, holds: the
/// switch records a per-thread capture with `--switch-events` wrote.
pub fn switch_records(counts: &BTreeMap<u32, u64>) -> u64 {
    counts
        .get(&Kind::Switch.number())
        .copied()
        .unwrap_or_default()
}

/// `counts` as perf's `report --stats` prints its aggregated stats (ui/stdio/hist.c's
/// `events_stats__fprintf` at linux-7.3): the total, then each type that has records, in the
/// types' order, with its share.
pub fn render_stats(counts: &BTreeMap<u32, u64>) -> String {
    let total: u64 = counts.values().sum();
    let mut out = String::from("Aggregated stats:\n");
    out.push_str(&format!("{:>20} events: {total:>10}\n", "TOTAL"));
    for (kind, n) in counts {
        let name = Kind::of(*kind).map_or_else(|| kind.to_string(), |kind| kind.name().to_owned());
        let share = 100.0 * *n as f64 / total as f64;
        out.push_str(&format!("{name:>20} events: {n:>10}  ({share:4.1}%)\n"));
    }
    out
}

/// the records from `from` to `to`, which have to end exactly at `to`, counted by type, each the
/// kernel wrote checked to name one of `attrs`' events.
fn count(file: &File, attrs: &[Attr], from: u64, to: u64) -> Result<BTreeMap<u32, u64>, String> {
    const CHUNK: usize = 8 << 20;
    let mut counts: BTreeMap<u32, u64> = BTreeMap::new();
    let mut buffer = vec![0u8; CHUNK];
    let mut at = from;
    // the next record's offset within the chunk read last, which may lie past it.
    let mut loaded = (from, 0usize);
    while at < to {
        let into = (at - loaded.0) as usize;
        if into + 8 > loaded.1 {
            if to - at < 8 {
                return Err(format!("a record header at {at} runs past {to}"));
            }
            let len = CHUNK.min((to - at) as usize);
            file.read_exact_at(&mut buffer[..len], at)
                .map_err(|e| format!("reading at {at}: {e}"))?;
            loaded = (at, len);
            continue;
        }
        let kind = u32_at(&buffer, into);
        let size = u64::from(u16::from_le_bytes([buffer[into + 6], buffer[into + 7]]));
        if size < 8 || at + size > to {
            return Err(format!("a record of {size} bytes at {at} doesn't fit"));
        }
        // a record reaches at most 64 KiB, so one that runs past the chunk is read again from its
        // start.
        if into + size as usize > loaded.1 {
            let len = CHUNK.min((to - at) as usize);
            file.read_exact_at(&mut buffer[..len], at)
                .map_err(|e| format!("reading at {at}: {e}"))?;
            loaded = (at, len);
            continue;
        }
        let record = &buffer[into + 8..into + size as usize];
        names_its_event(kind, record, attrs).map_err(|e| format!("the record at {at}: {e}"))?;
        *counts.entry(kind).or_default() += 1;
        at += size;
    }
    Ok(counts)
}

impl Rounds {
    /// the first and last time any round's samples carry.
    pub fn span(&self) -> Option<(u64, u64)> {
        let first = self.rounds.iter().map(|round| round.first_ns).min()?;
        let last = self.rounds.iter().map(|round| round.last_ns).max()?;
        Some((first, last))
    }

    /// the samples whose time falls in `windows`, as [`read`] gives them, from only the rounds
    /// whose samples' times reach into a window.
    pub fn read(&self, windows: &[(u64, u64)]) -> Result<Within, String> {
        let file =
            File::open(&self.path).map_err(|e| format!("opening {}: {e}", self.path.display()))?;
        let attrs = header(&file, &self.path)?.attrs;
        let windows = merged(windows);
        let reaches = |round: &Round| {
            let k = windows.partition_point(|(from, _)| *from <= round.last_ns);
            k > 0 && windows[k - 1].1 >= round.first_ns
        };
        // rounds that lie next to each other in the file are walked as one span.
        let mut spans: Vec<(u64, u64)> = Vec::new();
        for round in self.rounds.iter().filter(|round| reaches(round)) {
            match spans.last_mut() {
                Some(last) if last.1 == round.from => last.1 = round.to,
                _ => spans.push((round.from, round.to)),
            }
        }
        let mut within = Within::default();
        for piece in walk_all(&file, &self.path, &spans, &attrs, &windows)? {
            within.samples.extend(piece.samples);
            within.wakes.extend(piece.wakes);
            within.comms.extend(piece.comms);
        }
        within.samples.sort_by_key(|sample| sample.at_ns);
        within.wakes.sort_by_key(|wake| wake.at_ns);
        within.comms.sort_by_key(|comm| comm.at_ns);
        Ok(within)
    }
}

/// every span of `spans`, each of which starts and ends on a record, walked side by side on the
/// pool, in the file's order.
fn walk_all(
    file: &File,
    path: &Path,
    spans: &[(u64, u64)],
    attrs: &[Attr],
    windows: &[(u64, u64)],
) -> Result<Vec<Walked>, String> {
    spans
        .par_iter()
        .map(|(from, to)| walk(file, *from, *to, attrs, windows))
        .collect::<Result<Vec<_>, String>>()
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// what one span's walk keeps: its samples inside the windows, its main threads' COMM records,
/// the kernel's map, its losses, each placed after the last switch sample on its CPU before it in
/// the span, the time of the last switch sample on each CPU, and its rounds that hold samples.
#[derive(Debug, Default)]
struct Walked {
    samples: Vec<Sample>,
    wakes: Vec<Wake>,
    comms: Vec<Comm>,
    kernel_text: Option<u64>,
    mappings: Vec<Mapping>,
    places: Vec<Loss>,
    counted: u64,
    last: BTreeMap<u32, u64>,
    rounds: Vec<Round>,
}

fn header(file: &File, path: &Path) -> Result<Header, String> {
    let at = |offset: u64, len: usize| -> Result<Vec<u8>, String> {
        let mut buffer = vec![0; len];
        file.read_exact_at(&mut buffer, offset)
            .map_err(|e| format!("reading {} at {offset}: {e}", path.display()))?;
        Ok(buffer)
    };
    let head = at(0, 104)?;
    if &head[0..8] != b"PERFILE2" {
        return Err(format!("{} isn't a perf.data file", path.display()));
    }
    let attr_size = u64_at(&head, 16) as usize;
    let (attrs_at, attrs_len) = (u64_at(&head, 24), u64_at(&head, 32) as usize);
    let (data_at, data_len) = (u64_at(&head, 40), u64_at(&head, 48));
    if data_len == 0 {
        return Err(format!(
            "{} has no data: perf didn't finish writing it",
            path.display()
        ));
    }
    // each entry is perf's `struct perf_file_attr`: the event's attribute, then the section of its
    // ids, and the header's size counts both. `clockid` is the attribute's i32 at 92
    // (include/uapi/linux/perf_event.h at linux-7.3). an attribute too old to reach it names no
    // clock.
    if attr_size < 16 + 48 {
        return Err(format!(
            "{} gives attributes of {attr_size} bytes",
            path.display()
        ));
    }
    let table = at(attrs_at, attrs_len)?;
    let tracepoints = table
        .chunks_exact(attr_size)
        .any(|entry| u32_at(entry, 0) == TRACEPOINT);
    // a capture of tracepoints carries their format text in its tracing data feature, the first
    // feature section after the data section, as perf_header__adds_write writes them.
    let waking: BTreeMap<u64, usize> =
        match tracepoints && u64_at(&head, 72) & (1 << TRACING_DATA) != 0 {
            true => {
                let before = (u64_at(&head, 72) & ((1 << TRACING_DATA) - 1)).count_ones() as u64;
                let section = at(data_at + data_len + 16 * before, 16)?;
                let tracing = at(u64_at(&section, 0), u64_at(&section, 8) as usize)?;
                waking_fields(&tracing)
                    .map_err(|e| format!("{}'s tracing data: {e}", path.display()))?
            }
            false => BTreeMap::new(),
        };
    let mut attrs = Vec::new();
    for entry in table.chunks_exact(attr_size) {
        let (ids_at, ids_len) = (
            u64_at(entry, attr_size - 16),
            u64_at(entry, attr_size - 8) as usize,
        );
        let ids = at(ids_at, ids_len)?;
        let flags = u64_at(entry, 40);
        attrs.push(Attr {
            sample_type: u64_at(entry, 24),
            sample_id_all: flags & SAMPLE_ID_ALL != 0,
            clock: (flags & USE_CLOCKID != 0 && attr_size - 16 >= 96)
                .then(|| u32_at(entry, 92) as i32),
            ids: ids
                .as_chunks::<8>()
                .0
                .iter()
                .map(|id| u64::from_le_bytes(*id))
                .collect(),
            waking: match u32_at(entry, 0) == TRACEPOINT {
                true => waking.get(&u64_at(entry, 8)).copied(),
                false => None,
            },
            // `sample_period` and `sample_freq` share the word at offset 16. the flag says which.
            period: (flags & FREQ == 0).then(|| u64_at(entry, 16)),
            // the attribute's type, then its config at 8: PERF_TYPE_SOFTWARE and
            // PERF_COUNT_SW_DUMMY (include/uapi/linux/perf_event.h at linux-7.3).
            dummy: u32_at(entry, 0) == SOFTWARE && u64_at(entry, 8) == SW_DUMMY,
        });
    }
    if attrs.is_empty() {
        return Err(format!("{} names no event", path.display()));
    }
    Ok(Header {
        attrs,
        data_at,
        end: data_at + data_len,
    })
}

/// each wakeup tracepoint's id in `tracing`, a capture's tracing data, with where its raw record
/// holds the woken task's pid. the data is perf's `tracing_data_get` in
/// tools/perf/util/trace-event-info.c at linux-7.3: a magic and version, the endianness, long and
/// page sizes, the header_page and header_event files, then the ftrace events' formats and each
/// system's, every file led by its size.
fn waking_fields(tracing: &[u8]) -> Result<BTreeMap<u64, usize>, String> {
    let mut at = 0usize;
    let take = |at: &mut usize, len: usize| -> Result<&[u8], String> {
        let end = at
            .checked_add(len)
            .filter(|end| *end <= tracing.len())
            .ok_or_else(|| format!("it ends before the {len} bytes at {at}"))?;
        let bytes = &tracing[*at..end];
        *at = end;
        Ok(bytes)
    };
    let text = |at: &mut usize| -> Result<String, String> {
        let len = tracing[*at..]
            .iter()
            .position(|b| *b == 0)
            .ok_or("a name with no end")?;
        let name = String::from_utf8_lossy(&tracing[*at..*at + len]).into_owned();
        *at += len + 1;
        Ok(name)
    };
    if take(&mut at, 10)? != b"\x17\x08\x44tracing" {
        return Err("it doesn't start with perf's tracing magic".to_owned());
    }
    text(&mut at)?;
    if take(&mut at, 1)?[0] != 0 {
        return Err("it was written big-endian".to_owned());
    }
    take(&mut at, 1 + 4)?;
    for name in ["header_page", "header_event"] {
        if text(&mut at)? != name {
            return Err(format!("no {name} where it belongs"));
        }
        let len = u64_at(take(&mut at, 8)?, 0) as usize;
        take(&mut at, len)?;
    }
    let mut formats = Vec::new();
    let ftrace = u32_at(take(&mut at, 4)?, 0);
    for _ in 0..ftrace {
        let len = u64_at(take(&mut at, 8)?, 0) as usize;
        take(&mut at, len)?;
    }
    let systems = u32_at(take(&mut at, 4)?, 0);
    for _ in 0..systems {
        let system = text(&mut at)?;
        let events = u32_at(take(&mut at, 4)?, 0);
        for _ in 0..events {
            let len = u64_at(take(&mut at, 8)?, 0) as usize;
            let format = take(&mut at, len)?;
            if system == "sched" {
                formats.push(String::from_utf8_lossy(format).into_owned());
            }
        }
    }
    let mut waking = BTreeMap::new();
    for format in formats {
        let line = |key: &str| {
            format
                .lines()
                .find_map(|line| line.strip_prefix(key))
                .map(str::trim)
        };
        let (Some(name), Some(id)) = (line("name:"), line("ID:")) else {
            continue;
        };
        if !WAKING.contains(&name) {
            continue;
        }
        let id = id
            .parse::<u64>()
            .map_err(|e| format!("{name}'s ID {id}: {e}"))?;
        let pid = format
            .lines()
            .find(|line| line.trim_start().starts_with("field:pid_t pid;"))
            .and_then(|line| {
                let offset = line.split("offset:").nth(1)?.split(';').next()?;
                let size = line.split("size:").nth(1)?.split(';').next()?;
                (size.trim() == "4").then(|| offset.trim().parse::<usize>().ok())?
            })
            .ok_or_else(|| format!("{name}'s format has no 4-byte pid field"))?;
        waking.insert(id, pid);
    }
    Ok(waking)
}

/// how much time `windows` cover, each instant once.
pub(crate) fn covered_ns(windows: &[(u64, u64)]) -> u64 {
    merged(windows)
        .iter()
        .map(|&(from, to)| to.saturating_sub(from))
        .sum()
}

/// the stretches of `[from, to)` none of `windows` covers, in order.
pub(crate) fn uncovered(windows: &[(u64, u64)], (from, to): (u64, u64)) -> Vec<(u64, u64)> {
    let mut gaps = Vec::new();
    let mut at = from;
    for (start, end) in merged(windows) {
        if start > at && at < to {
            gaps.push((at, start.min(to)));
        }
        at = at.max(end);
    }
    if at < to {
        gaps.push((at, to));
    }
    gaps
}

/// `windows` sorted, with any that overlap or touch made one, so a time falls in at most one.
pub(crate) fn merged<T: Ord + Copy>(windows: &[(T, T)]) -> Vec<(T, T)> {
    let mut sorted = windows.to_vec();
    sorted.sort_unstable();
    let mut out: Vec<(T, T)> = Vec::with_capacity(sorted.len());
    for (from, to) in sorted {
        match out.last_mut() {
            Some(last) if from <= last.1 => last.1 = last.1.max(to),
            _ => out.push((from, to)),
        }
    }
    out
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().expect("eight bytes"))
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().expect("four bytes"))
}

/// how far a walk checks past a candidate FINISHED_ROUND: the bytes of a sample's payload that
/// happen to look like one still won't lead to this many records that each fit.
const CHECKED: usize = 64;

/// the first FINISHED_ROUND record at or after `from`, checked by walking the records after it,
/// or none before `end`. records start on 8-byte boundaries from the data section's start.
fn round_after(file: &File, from: u64, end: u64, data_at: u64) -> Result<Option<u64>, String> {
    // perf ends a round about every MiB of a busy capture, so most searches end in their first
    // read.
    const READ_AHEAD: usize = 1 << 20;
    let mut offset = data_at + (from - data_at).div_ceil(8) * 8;
    let mut buffer = vec![0; READ_AHEAD];
    while offset < end {
        let len = READ_AHEAD.min((end - offset) as usize);
        let buffer = &mut buffer[..len];
        file.read_exact_at(buffer, offset)
            .map_err(|e| format!("reading at {offset}: {e}"))?;
        let mut at = 0;
        while at + 8 <= len {
            if u32_at(buffer, at) == Kind::FinishedRound.number()
                && buffer[at + 4..at + 6] == [0, 0]
                && buffer[at + 6..at + 8] == [8, 0]
                && fits_after(file, offset + at as u64, end)?
            {
                return Ok(Some(offset + at as u64));
            }
            at += 8;
        }
        offset += len as u64;
    }
    Ok(None)
}

/// whether [`CHECKED`] records, or every record to `end`, follow `at`, each with a size of a
/// multiple of 8 that fits.
fn fits_after(file: &File, mut at: u64, end: u64) -> Result<bool, String> {
    let mut header = [0u8; 8];
    for _ in 0..CHECKED {
        if at == end {
            return Ok(true);
        }
        if at + 8 > end {
            return Ok(false);
        }
        file.read_exact_at(&mut header, at)
            .map_err(|e| format!("reading at {at}: {e}"))?;
        let size = u64::from(u16::from_le_bytes([header[6], header[7]]));
        if size < 8 || size % 8 != 0 || at + size > end || u32_at(&header, 0) > 0xffff {
            return Ok(false);
        }
        at += size;
    }
    Ok(true)
}

/// the records from `from` to `to`, which have to end exactly at `to`.
fn walk(
    file: &File,
    from: u64,
    to: u64,
    attrs: &[Attr],
    windows: &[(u64, u64)],
) -> Result<Walked, String> {
    // a record is at most 64 KiB, its size being a u16.
    const RECORD: usize = 1 << 16;
    const CHUNK: usize = 8 << 20;
    let mut walked = Walked::default();
    let mut round = Round {
        from,
        to: from,
        first_ns: u64::MAX,
        last_ns: 0,
    };
    let close = |rounds: &mut Vec<Round>, round: &mut Round, to: u64| {
        if round.first_ns <= round.last_ns {
            rounds.push(Round { to, ..*round });
        }
        *round = Round {
            from: to,
            to,
            first_ns: u64::MAX,
            last_ns: 0,
        };
    };
    // one buffer for the whole walk, zeroed once: zeroing it before every read, which the kernel
    // then writes over, would touch every byte of the file twice.
    let mut buffer = vec![0u8; CHUNK + RECORD];
    let mut filled = 0usize;
    let mut loaded = from;
    let mut at = from;
    let mut start = 0usize;
    while at < to {
        // keeps at least one whole record ahead of `at` in the buffer.
        if filled - start < RECORD && loaded < to {
            buffer.copy_within(start..filled, 0);
            filled -= start;
            start = 0;
            let len = (buffer.len() - filled).min((to - loaded) as usize);
            file.read_exact_at(&mut buffer[filled..filled + len], loaded)
                .map_err(|e| format!("reading at {loaded}: {e}"))?;
            filled += len;
            loaded += len as u64;
        }
        if filled - start < 8 {
            return Err(format!("a record header at {at} runs past {to}"));
        }
        let kind = Kind::of(u32_at(&buffer, start));
        let size = usize::from(u16::from_le_bytes([buffer[start + 6], buffer[start + 7]]));
        if size < 8 || start + size > filled {
            return Err(format!("a record of {size} bytes at {at} doesn't fit"));
        }
        let record = &buffer[start + 8..start + size];
        let read = match kind {
            Some(Kind::Sample) => sample(record, attrs, windows, &mut walked).map(|switched| {
                if let Some((at_ns, cpu)) = switched {
                    round.first_ns = round.first_ns.min(at_ns);
                    round.last_ns = round.last_ns.max(at_ns);
                    walked.last.insert(cpu, at_ns);
                }
            }),
            Some(Kind::Comm) => comm(record, attrs, &mut walked.comms),
            Some(kind @ (Kind::Mmap | Kind::Mmap2)) => {
                if kind == Kind::Mmap2 {
                    kernel_text(record, &mut walked.kernel_text);
                }
                let misc = u16::from_le_bytes([buffer[start + 4], buffer[start + 5]]);
                mapping(record, (kind, misc), attrs, &mut walked.mappings)
            }
            Some(kind @ (Kind::Lost | Kind::LostSamples)) => lost(record, kind, attrs, &mut walked),
            Some(Kind::Compressed | Kind::Compressed2) => {
                Err("a compressed record, whose events this doesn't read".to_owned())
            }
            Some(Kind::FinishedRound) => {
                close(&mut walked.rounds, &mut round, at + size as u64);
                Ok(())
            }
            _ => Ok(()),
        };
        read.map_err(|e| format!("the record at {at}: {e}"))?;
        start += size;
        at += size as u64;
    }
    if at != to {
        return Err(format!(
            "the records from {from} run to {at}, past the next split at {to}"
        ));
    }
    close(&mut walked.rounds, &mut round, to);
    Ok(walked)
}

/// the attribute a record's event id names. id 0 is the first event's, as perf reads it
/// (`evlist__id2evsel` in tools/perf/util/evlist.c at linux-7.3): the records perf writes itself
/// from /proc when a capture starts leave their id fields 0.
fn attr_of(attrs: &[Attr], id: Option<u64>) -> Result<&Attr, String> {
    match id {
        Some(0) => Ok(&attrs[0]),
        Some(id) => attrs
            .iter()
            .find(|attr| attr.ids.contains(&id))
            .ok_or_else(|| format!("a record names event id {id}, which no attribute has")),
        None if attrs.len() == 1 => Ok(&attrs[0]),
        None => Err("several events and records that don't say which they are".to_owned()),
    }
}

/// the u64 at `at` in a record's bytes after its header, or why the record ends before it.
fn field(record: &[u8], at: usize) -> Result<u64, String> {
    at.checked_add(8)
        .and_then(|end| record.get(at..end))
        .map(|bytes| u64::from_le_bytes(bytes.try_into().expect("eight bytes")))
        .ok_or_else(|| {
            format!(
                "a record of {} bytes ends before its field at {}",
                record.len() + 8,
                at + 8
            )
        })
}

/// a pid and tid field, which the kernel writes as two u32s in one u64.
fn ids(record: &[u8], at: usize) -> Result<(i64, i64), String> {
    let both = field(record, at)?;
    Ok((
        i64::from(both as u32 as i32),
        i64::from((both >> 32) as u32 as i32),
    ))
}

/// a record's trailing sample id fields, which an event with `sample_id_all` set adds to every
/// record but its samples: when and on which CPU the kernel wrote it, and how many bytes they take.
#[derive(Debug, Clone, Copy)]
struct SampleId {
    time: Option<u64>,
    cpu: Option<u32>,
    len: usize,
}

/// whether `record`, of type `kind`, names one of `attrs`' events: a sample by the identifier it
/// opens with, and any other record the kernel wrote (a type under perf's own, which start at 64)
/// by the identifier at its end. a record that names none of them is refused.
fn names_its_event(kind: u32, record: &[u8], attrs: &[Attr]) -> Result<(), String> {
    const PERF_OWN: u32 = 64;
    if kind == Kind::Sample.number() {
        attr_of(attrs, event_id(true, record, attrs)?).map(|_| ())
    } else if kind < PERF_OWN {
        sample_id(record, attrs).map(|_| ())
    } else {
        Ok(())
    }
}

/// the event id `record` carries, a sample's or another record's sample id fields'. it sits at a
/// fixed place when the events carry `IDENTIFIER`, its first field for a sample and its last for
/// another record. otherwise it's where `ID` falls in the layout every event shares, as perf
/// records a `-d` capture and its dummy, with `ID` and no `IDENTIFIER`. none when the events carry
/// neither, or differ in layout.
fn event_id(sample: bool, record: &[u8], attrs: &[Attr]) -> Result<Option<u64>, String> {
    let kind = attrs[0].sample_type;
    if kind & IDENTIFIER != 0 {
        let at = match sample {
            true => 0,
            false => record.len().saturating_sub(8),
        };
        return field(record, at).map(Some);
    }
    if kind & ID == 0 || attrs.iter().any(|attr| attr.sample_type != kind) {
        return Ok(None);
    }
    let before = |bits: &[u64]| 8 * bits.iter().filter(|bit| kind & **bit != 0).count();
    let at = match sample {
        true => before(&[IP, TID, TIME, ADDR]),
        false => {
            let len = before(&[TID, TIME, ID, STREAM_ID, CPU]);
            record
                .len()
                .checked_sub(len)
                .ok_or("a record shorter than its sample id fields")?
                + before(&[TID, TIME])
        }
    };
    field(record, at).map(Some)
}

/// `record`'s sample id fields, or none when its event doesn't add them. the identifier, whose
/// place is fixed at the record's end, says which event's fields they are.
fn sample_id(record: &[u8], attrs: &[Attr]) -> Result<Option<SampleId>, String> {
    if !attrs[0].sample_id_all {
        return Ok(None);
    }
    let attr = attr_of(attrs, event_id(false, record, attrs)?)?;
    if !attr.sample_id_all {
        return Ok(None);
    }
    // in the kernel's order: tid, time, id, stream id, cpu, identifier.
    let fields = [TID, TIME, ID, STREAM_ID, CPU, IDENTIFIER]
        .into_iter()
        .filter(|bit| attr.sample_type & bit != 0);
    let len = 8 * fields.clone().count();
    let mut at = record.len().checked_sub(len).ok_or_else(|| {
        format!(
            "a record of {} bytes is shorter than its {len} bytes of sample id fields",
            record.len() + 8
        )
    })?;
    let mut sample_id = SampleId {
        time: None,
        cpu: None,
        len,
    };
    for bit in fields {
        let value = field(record, at)?;
        match bit {
            TIME => sample_id.time = Some(value),
            CPU => sample_id.cpu = Some(value as u32),
            _ => {}
        }
        at += 8;
    }
    Ok(Some(sample_id))
}

/// a sample's fields, in the order the kernel writes them (perf_event.h's PERF_RECORD_SAMPLE), of
/// those a context-switch or wakeup capture has. a field this doesn't read before the callchain
/// refuses it. a context-switch sample is kept with its kernel frames, and a wakeup with them and
/// the task it woke, from its raw record. it gives the time and CPU of every sample, kept or not,
/// inside the windows or not, since a round's span of times is made from them and a loss is
/// placed after them.
fn sample(
    record: &[u8],
    attrs: &[Attr],
    windows: &[(u64, u64)],
    walked: &mut Walked,
) -> Result<Option<(u64, u32)>, String> {
    let attr = attr_of(attrs, event_id(true, record, attrs)?)?;
    let kind = attr.sample_type;
    // perf's dummy event only carries the side records. a sample of it says nothing.
    if attr.dummy {
        return Ok(None);
    }
    if kind & READ != 0 {
        return Err("samples that carry a read group, which this doesn't read".to_owned());
    }
    let mut at = 0;
    let skip = |bit: u64, at: &mut usize| {
        if kind & bit != 0 {
            *at += 8;
        }
    };
    skip(IDENTIFIER, &mut at);
    skip(IP, &mut at);
    let (pid, tid) = if kind & TID != 0 {
        let both = ids(record, at)?;
        at += 8;
        both
    } else {
        (-1, -1)
    };
    if kind & TIME == 0 {
        return Err("samples with no time".to_owned());
    }
    let at_ns = field(record, at)?;
    at += 8;
    let addr = match kind & ADDR != 0 {
        true => {
            at += 8;
            Some(field(record, at - 8)?)
        }
        false => None,
    };
    skip(ID, &mut at);
    skip(STREAM_ID, &mut at);
    if kind & CPU == 0 {
        return Err("samples with no CPU, which a system-wide capture always has".to_owned());
    }
    let cpu = field(record, at)? as u32;
    at += 8;
    let inside = {
        let k = windows.partition_point(|(from, _)| *from <= at_ns);
        k > 0 && at_ns <= windows[k - 1].1
    };
    if !inside {
        return Ok(Some((at_ns, cpu)));
    }
    skip(PERIOD, &mut at);
    let (mut kernel, mut user) = (Vec::new(), Vec::new());
    if kind & CALLCHAIN != 0 {
        let frames = field(record, at)?;
        at += 8;
        let fits = usize::try_from(frames)
            .ok()
            .and_then(|frames| frames.checked_mul(8))
            .and_then(|bytes| bytes.checked_add(at))
            .is_some_and(|end| end <= record.len());
        if !fits {
            return Err(format!(
                "a callchain of {frames} frames that doesn't fit its sample"
            ));
        }
        // each marker says whose frames follow it, until the next: the kernel's, the user's, or
        // a context neither names, such as a guest's.
        let mut context = 0;
        for ip in record[at..at + frames as usize * 8].as_chunks::<8>().0 {
            let ip = u64::from_le_bytes(*ip);
            if ip >= CONTEXT_MAX {
                context = ip;
                continue;
            }
            match context {
                CONTEXT_KERNEL => kernel.push(ip),
                CONTEXT_USER => user.push(ip),
                _ => {}
            }
        }
        at += frames as usize * 8;
    }
    let Some(pid_at) = attr.waking else {
        walked.samples.push(Sample {
            pid,
            tid,
            cpu,
            at_ns,
            kernel,
            user,
            addr,
        });
        return Ok(Some((at_ns, cpu)));
    };
    if kind & RAW == 0 {
        return Err("a wakeup sample with no raw record, which names the task it woke".to_owned());
    }
    // the raw record is its size as a u32, then the tracepoint's own record, whose fields are at
    // the offsets its format gives.
    let size = field(record, at)? as u32 as usize;
    let raw = record
        .get(at + 4..at + 4 + size)
        .ok_or_else(|| format!("a raw record of {size} bytes that doesn't fit its sample"))?;
    let wakee = raw
        .get(pid_at..pid_at + 4)
        .map(|bytes| i64::from(i32::from_le_bytes(bytes.try_into().expect("four bytes"))))
        .ok_or_else(|| format!("a raw record of {size} bytes ends before its pid at {pid_at}"))?;
    walked.wakes.push(Wake {
        pid,
        tid,
        cpu,
        at_ns,
        wakee,
        kernel,
    });
    Ok(Some((at_ns, cpu)))
}

/// a COMM record of any thread, since a runtime's workers and a wakeup's waker are threads that
/// aren't their process's main one, with its time from the sample id fields at its end. one whose
/// event adds no time is passed over.
fn comm(record: &[u8], attrs: &[Attr], out: &mut Vec<Comm>) -> Result<(), String> {
    let (pid, tid) = ids(record, 0)?;
    let Some(SampleId {
        time: Some(at_ns),
        len,
        ..
    }) = sample_id(record, attrs)?
    else {
        return Ok(());
    };
    let name = record
        .get(8..record.len() - len)
        .ok_or("a COMM record with its sample id fields over its ids")?;
    let name = &name[..name.iter().position(|b| *b == 0).unwrap_or(name.len())];
    out.push(Comm {
        pid,
        tid,
        at_ns,
        comm: String::from_utf8_lossy(name).into_owned(),
    });
    Ok(())
}

/// a LOST or LOST_SAMPLES record. one stamped with a time and a CPU is a loss placed after the
/// last switch sample on that CPU the walk has seen. one with no time is a count perf wrote as the
/// capture ended, which places nothing.
fn lost(record: &[u8], kind: Kind, attrs: &[Attr], walked: &mut Walked) -> Result<(), String> {
    // LOST is the event's id then the count. LOST_SAMPLES is the count alone.
    let lost = field(record, if kind == Kind::Lost { 8 } else { 0 })?;
    match sample_id(record, attrs)? {
        Some(SampleId {
            time: Some(at_ns),
            cpu: Some(cpu),
            ..
        }) if at_ns != 0 => {
            walked.places.push(Loss {
                cpu,
                after_ns: walked.last.get(&cpu).copied(),
                at_ns,
                lost,
            });
            Ok(())
        }
        _ if kind == Kind::LostSamples => {
            walked.counted += lost;
            Ok(())
        }
        _ => Err(
            "a LOST record that says neither when nor on which CPU, so where its records were \
             lost is unknown"
                .to_owned(),
        ),
    }
}

/// the kernel image's `_text`, from the MMAP2 record perf writes for it: its page offset is the
/// address its name's relocation symbol had.
fn kernel_text(record: &[u8], out: &mut Option<u64>) {
    // pid, tid, addr, len, pgoff, then 24 bytes of device or build id, prot and flags.
    const NAME: usize = 4 + 4 + 8 + 8 + 8 + 24 + 4 + 4;
    if record.len() <= NAME {
        return;
    }
    let name = &record[NAME..];
    if name.starts_with(b"[kernel.kallsyms]_text") {
        *out = Some(u64_at(record, 24));
    }
}

/// an MMAP or MMAP2 record as a [`Mapping`], timed from the sample id fields at its end, or 0
/// for one perf wrote for what was mapped before it began, which carries no time.
fn mapping(
    record: &[u8],
    (kind, misc): (Kind, u16),
    attrs: &[Attr],
    out: &mut Vec<Mapping>,
) -> Result<(), String> {
    // pid, tid, addr, len, pgoff. MMAP2 then has 24 bytes of device or build id, prot and flags.
    let name_at = match kind {
        Kind::Mmap2 => 32 + 24 + 4 + 4,
        _ => 32,
    };
    // the device is its major and minor at 32 and 36 and the inode at 40, unless the record
    // carries a build id there (include/uapi/linux/perf_event.h at linux-7.3.1,
    // PERF_RECORD_MISC_MMAP_BUILD_ID).
    let id = match kind == Kind::Mmap2 && misc & MMAP_BUILD_ID == 0 {
        true => Some(FileId {
            dev: (u32_at(record, 32), u32_at(record, 36)),
            ino: field(record, 40)?,
        }),
        false => None,
    };
    let (pid, _) = ids(record, 0)?;
    let (at_ns, len) = match sample_id(record, attrs)? {
        Some(SampleId { time, len, .. }) => (time.unwrap_or(0), len),
        None => (0, 0),
    };
    let name = record
        .get(name_at..record.len() - len)
        .ok_or("a mapping record with its sample id fields over its name")?;
    let name = &name[..name.iter().position(|b| *b == 0).unwrap_or(name.len())];
    out.push(Mapping {
        pid,
        at_ns,
        start: field(record, 8)?,
        len: field(record, 16)?,
        pgoff: field(record, 24)?,
        file: String::from_utf8_lossy(name).into_owned(),
        id,
    });
    Ok(())
}

/// the stretch of `items`, sorted by `at`, inside the window from `from` to `to`: from its start
/// up to but not including its end, so windows that meet never count an item twice.
pub fn within<T>(items: &[T], at: impl Fn(&T) -> u64, (from, to): (u64, u64)) -> &[T] {
    let first = items.partition_point(|item| at(item) < from);
    let last = first + items[first..].partition_point(|item| at(item) < to);
    &items[first..last]
}

/// the kernel's text symbols, from `/proc/kallsyms`, to name a sample's kernel addresses with.
#[derive(Debug, Clone, Default)]
pub struct Symbols {
    sorted: Vec<(u64, String)>,
    text: Option<u64>,
}

impl Symbols {
    /// `/proc/kallsyms`'s text, its text symbols sorted. addresses all zero mean the kernel hid
    /// them (kptr_restrict), which names nothing.
    pub fn of(kallsyms: &str) -> Result<Self, String> {
        let mut sorted = Vec::new();
        let mut text = None;
        for line in kallsyms.lines() {
            let mut fields = line.split_whitespace();
            let (Some(address), Some(kind), Some(name)) =
                (fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            let Ok(address) = u64::from_str_radix(address, 16) else {
                continue;
            };
            if name == "_text" {
                text = Some(address);
            }
            if matches!(kind, "t" | "T" | "w" | "W") {
                sorted.push((address, name.to_owned()));
            }
        }
        if sorted.iter().all(|(address, _)| *address == 0) {
            return Err("the kernel hides its symbols' addresses (kptr_restrict)".to_owned());
        }
        sorted.sort_unstable();
        Ok(Self { sorted, text })
    }

    /// whether these symbols are the boot's that recorded a capture whose kernel image was at
    /// `capture_text`. a boot moves the kernel, and another boot's symbols would name the wrong
    /// functions.
    pub fn check(&self, capture_text: Option<u64>) -> Result<(), String> {
        match (capture_text, self.text) {
            (Some(captured), Some(now)) if captured == now => Ok(()),
            (Some(captured), Some(now)) => Err(format!(
                "the capture's kernel text was at {captured:#x} and this boot's is at {now:#x}: \
                 it's another boot's"
            )),
            (None, _) => Err("the capture records no kernel map".to_owned()),
            (_, None) => Err("this kernel's symbols have no _text".to_owned()),
        }
    }

    /// the function `address` falls in.
    pub fn name(&self, address: u64) -> Option<&str> {
        let k = self.sorted.partition_point(|(start, _)| *start <= address);
        (k > 0).then(|| self.sorted[k - 1].1.as_str())
    }

    /// [`Symbols::name`] as a chain prints it: `[unknown]` where no symbol starts below it.
    pub fn named(&self, address: u64) -> &str {
        self.name(address).unwrap_or("[unknown]")
    }

    /// a kernel chain's first `frames` addresses, innermost first, named and joined as every
    /// reading prints a chain.
    pub fn chain(&self, addresses: &[u64], frames: usize) -> String {
        addresses
            .iter()
            .take(frames)
            .map(|address| self.named(*address))
            .collect::<Vec<_>>()
            .join(" <- ")
    }

    /// the symbols the file at `kallsyms` lists, as [`Symbols::of`] reads its text.
    pub fn read(kallsyms: &std::path::Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(kallsyms)
            .map_err(|e| format!("reading {}: {e}", kallsyms.display()))?;
        Self::of(&text)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// how a planted capture's events were recorded: the clock perf was given, none for its
    /// default, and whether every record carries sample id fields.
    #[derive(Debug, Clone, Copy)]
    pub(crate) struct Recorded {
        pub(crate) clock: Option<i32>,
        pub(crate) sample_id_all: bool,
    }

    /// how the captures the bar's jobs keep are recorded, with -k CLOCK_MONOTONIC.
    pub(crate) const AS_KEPT: Recorded = Recorded {
        clock: Some(CLOCK_MONOTONIC),
        sample_id_all: true,
    };

    /// a perf.data file of one context-switch event and its tracking event, as perf writes them
    /// with -k CLOCK_MONOTONIC: its header, two attributes with their ids, and the data section's
    /// `records`, each a type and its bytes after the 8-byte record header.
    pub(crate) fn file(records: &[(u32, Vec<u8>)]) -> Vec<u8> {
        file_as(records, AS_KEPT)
    }

    /// the sample types perf 7.3.1 gives `perf record -a -e context-switches -c 1 -g
    /// --kernel-callchains`, as `perf evlist -v` prints them: the switches
    /// IP|TID|TIME|CALLCHAIN|CPU|IDENTIFIER, the dummy IP|TID|TIME|CPU|IDENTIFIER. a cpu-clock
    /// capture with chains gets the same.
    const SWITCHES: u64 = IP | TID | TIME | CALLCHAIN | CPU | IDENTIFIER;
    const TRACKING: u64 = IP | TID | TIME | CPU | IDENTIFIER;

    pub(crate) fn file_as(records: &[(u32, Vec<u8>)], recorded: Recorded) -> Vec<u8> {
        file_of(
            records,
            recorded,
            &[(SOFTWARE, 3, SWITCHES), (SOFTWARE, SW_DUMMY, TRACKING)],
            None,
        )
    }

    /// the sample type perf 7.3.1 gives both events of `perf record -a -e major-faults -c 1 -d`,
    /// as `perf evlist -v` prints it: IP|TID|TIME|ADDR|ID|CPU|DATA_SRC, with `ID` and no
    /// `IDENTIFIER`.
    const FAULTS: u64 = IP | TID | TIME | ADDR | ID | CPU | (1 << 15);

    /// a capture of major faults with their addresses and its dummy tracking event, as perf
    /// records them.
    pub(crate) fn faults_file(records: &[(u32, Vec<u8>)]) -> Vec<u8> {
        file_of(
            records,
            AS_KEPT,
            &[(SOFTWARE, 6, FAULTS), (SOFTWARE, SW_DUMMY, FAULTS)],
            None,
        )
    }

    /// a sample of event `id` in the faults layout: ip, pid and tid, time, address, id, cpu and
    /// data source.
    fn faults_sample(id: u64, tid: u32, cpu: u32, at_ns: u64, addr: u64) -> (u32, Vec<u8>) {
        let mut body = Vec::new();
        body.extend(0u64.to_le_bytes());
        body.extend(tid.to_le_bytes());
        body.extend(tid.to_le_bytes());
        body.extend(at_ns.to_le_bytes());
        body.extend(addr.to_le_bytes());
        body.extend(id.to_le_bytes());
        body.extend(cpu.to_le_bytes());
        body.extend(0u32.to_le_bytes());
        body.extend(0u64.to_le_bytes());
        (Kind::Sample.number(), body)
    }

    /// a major fault's sample: `tid`, its own process's main thread, faulted at `addr` and the
    /// fault ended at `at_ns` on `cpu`.
    pub(crate) fn fault(tid: u32, cpu: u32, at_ns: u64, addr: u64) -> (u32, Vec<u8>) {
        faults_sample(1, tid, cpu, at_ns, addr)
    }

    /// a sample of the tracking event, perf's dummy.
    pub(crate) fn tracked(tid: u32, cpu: u32, at_ns: u64) -> (u32, Vec<u8>) {
        faults_sample(2, tid, cpu, at_ns, 0)
    }

    /// the sample type perf 7.3.1 gives both events of `perf record -a -e context-switches -c 1`,
    /// the switch capture `bar faults` reads, as `perf evlist -v` prints it for one:
    /// IP|TID|TIME|ID|CPU, with `ID` and no `IDENTIFIER`.
    const BARE_SWITCHES: u64 = IP | TID | TIME | ID | CPU;

    /// a capture of context switches without chains and its dummy tracking event, as perf
    /// records them.
    pub(crate) fn bare_switches_file(records: &[(u32, Vec<u8>)]) -> Vec<u8> {
        file_of(
            records,
            AS_KEPT,
            &[
                (SOFTWARE, 3, BARE_SWITCHES),
                (SOFTWARE, SW_DUMMY, BARE_SWITCHES),
            ],
            None,
        )
    }

    /// a sample of event `id` in the chainless switch layout: ip, pid and tid, time, id and cpu.
    pub(crate) fn bare_switch(id: u64, tid: u32, cpu: u32, at_ns: u64) -> (u32, Vec<u8>) {
        let mut body = Vec::new();
        body.extend(0u64.to_le_bytes());
        body.extend(tid.to_le_bytes());
        body.extend(tid.to_le_bytes());
        body.extend(at_ns.to_le_bytes());
        body.extend(id.to_le_bytes());
        body.extend(cpu.to_le_bytes());
        body.extend(0u32.to_le_bytes());
        (Kind::Sample.number(), body)
    }

    /// the MMAP2 record of `pid` mapping `file` at `start` for `len` bytes from `pgoff`, at
    /// `at_ns`, with its trailing sample id fields.
    pub(crate) fn region(
        pid: u32,
        at_ns: u64,
        (start, len, pgoff): (u64, u64, u64),
        file: &str,
    ) -> (u32, Vec<u8>) {
        // a device as a capture's MMAP2 records name it, major 0 and minor 37.
        let id = FileId {
            dev: (0, 37),
            ino: 0,
        };
        let mut body = mmap2(pid, (start, len, pgoff), id, file);
        // the faults layout's sample id fields: tid, time, id (the dummy's) and cpu.
        body.extend(pid.to_le_bytes());
        body.extend(pid.to_le_bytes());
        body.extend(at_ns.to_le_bytes());
        body.extend(2u64.to_le_bytes());
        body.extend(0u64.to_le_bytes());
        (Kind::Mmap2.number(), body)
    }

    /// an MMAP2 record of process `pid` mapping the file `id` names, as a switch capture's dummy
    /// event writes it, its sample id fields tid, time, cpu and identifier.
    pub(crate) fn switch_region(
        pid: u32,
        at_ns: u64,
        (start, len, pgoff): (u64, u64, u64),
        id: FileId,
        file: &str,
    ) -> (u32, Vec<u8>) {
        let mut body = mmap2(pid, (start, len, pgoff), id, file);
        body.extend(pid.to_le_bytes());
        body.extend(pid.to_le_bytes());
        body.extend(at_ns.to_le_bytes());
        body.extend(0u32.to_le_bytes());
        body.extend(0u32.to_le_bytes());
        body.extend(2u64.to_le_bytes());
        (Kind::Mmap2.number(), body)
    }

    /// an MMAP2 record's fields before its sample id fields: the region, the file's device, major
    /// then minor, its inode, the inode's generation, prot, flags and the file's name.
    fn mmap2(pid: u32, (start, len, pgoff): (u64, u64, u64), id: FileId, file: &str) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend(pid.to_le_bytes());
        body.extend(pid.to_le_bytes());
        body.extend(start.to_le_bytes());
        body.extend(len.to_le_bytes());
        body.extend(pgoff.to_le_bytes());
        body.extend(id.dev.0.to_le_bytes());
        body.extend(id.dev.1.to_le_bytes());
        body.extend(id.ino.to_le_bytes());
        body.extend([0u8; 8 + 4 + 4]);
        let mut name = file.as_bytes().to_vec();
        name.resize((file.len() + 1).div_ceil(8) * 8, 0);
        body.extend(name);
        body
    }

    /// a perf.data file of `events`, each its type, config and sample type, with ids 1, 2 and on in
    /// order, the data section's `records`, and `tracing` as its tracing data feature where given.
    fn file_of(
        records: &[(u32, Vec<u8>)],
        recorded: Recorded,
        events: &[(u32, u64, u64)],
        tracing: Option<&[u8]>,
    ) -> Vec<u8> {
        const ATTR_SIZE: usize = 136;
        let mut out = vec![0u8; 104];
        out[0..8].copy_from_slice(b"PERFILE2");
        out[8..16].copy_from_slice(&104u64.to_le_bytes());
        out[16..24].copy_from_slice(&(ATTR_SIZE as u64 + 16).to_le_bytes());
        let ids_at = out.len() as u64;
        for k in 0..events.len() as u64 {
            out.extend((k + 1).to_le_bytes());
        }
        let attrs_at = out.len() as u64;
        for (k, (kind, config, sample_type)) in events.iter().enumerate() {
            let mut attr = vec![0u8; ATTR_SIZE];
            attr[0..4].copy_from_slice(&kind.to_le_bytes());
            attr[8..16].copy_from_slice(&config.to_le_bytes());
            attr[24..32].copy_from_slice(&sample_type.to_le_bytes());
            let mut flags = 0;
            if recorded.sample_id_all {
                flags |= SAMPLE_ID_ALL;
            }
            if let Some(clock) = recorded.clock {
                flags |= USE_CLOCKID;
                attr[92..96].copy_from_slice(&clock.to_le_bytes());
            }
            attr[40..48].copy_from_slice(&flags.to_le_bytes());
            out.extend(attr);
            out.extend((ids_at + 8 * k as u64).to_le_bytes());
            out.extend(8u64.to_le_bytes());
        }
        let attrs_len = out.len() as u64 - attrs_at;
        let data_at = out.len() as u64;
        for (kind, body) in records {
            out.extend(kind.to_le_bytes());
            out.extend(0u16.to_le_bytes());
            out.extend(u16::try_from(body.len() + 8).unwrap().to_le_bytes());
            out.extend(body);
        }
        let data_len = out.len() as u64 - data_at;
        out[24..32].copy_from_slice(&attrs_at.to_le_bytes());
        out[32..40].copy_from_slice(&attrs_len.to_le_bytes());
        out[40..48].copy_from_slice(&data_at.to_le_bytes());
        out[48..56].copy_from_slice(&data_len.to_le_bytes());
        if let Some(tracing) = tracing {
            out[72..80].copy_from_slice(&(1u64 << TRACING_DATA).to_le_bytes());
            let at = out.len() as u64 + 16;
            out.extend(at.to_le_bytes());
            out.extend((tracing.len() as u64).to_le_bytes());
            out.extend(tracing);
        }
        out
    }

    /// the tracepoint id the planted wakeup captures give sched_waking.
    const WAKING_ID: u64 = 316;

    /// tracing data as perf writes it for one sched_waking event of `format`'s text.
    fn tracing_data(format: &str) -> Vec<u8> {
        let mut out = b"\x17\x08\x44tracing0.6\0".to_vec();
        out.push(0);
        out.push(8);
        out.extend(4096u32.to_le_bytes());
        for (name, text) in [("header_page", "page"), ("header_event", "event")] {
            out.extend(name.as_bytes());
            out.push(0);
            out.extend((text.len() as u64).to_le_bytes());
            out.extend(text.as_bytes());
        }
        out.extend(0u32.to_le_bytes());
        out.extend(1u32.to_le_bytes());
        out.extend(b"sched\0");
        out.extend(1u32.to_le_bytes());
        out.extend((format.len() as u64).to_le_bytes());
        out.extend(format.as_bytes());
        out.extend(0u32.to_le_bytes());
        out
    }

    /// sched_waking's format as linux-7.3's tracefs prints it, the woken task's pid at 24.
    pub(crate) fn waking_format() -> String {
        format!(
            "name: sched_waking\nID: {WAKING_ID}\nformat:\n\
             \tfield:unsigned short common_type;\toffset:0;\tsize:2;\tsigned:0;\n\
             \tfield:unsigned char common_flags;\toffset:2;\tsize:1;\tsigned:0;\n\
             \tfield:unsigned char common_preempt_count;\toffset:3;\tsize:1;\tsigned:0;\n\
             \tfield:int common_pid;\toffset:4;\tsize:4;\tsigned:1;\n\n\
             \tfield:char comm[16];\toffset:8;\tsize:16;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:24;\tsize:4;\tsigned:1;\n\
             \tfield:int prio;\toffset:28;\tsize:4;\tsigned:1;\n\
             \tfield:int target_cpu;\toffset:32;\tsize:4;\tsigned:1;\n\n\
             print fmt: \"comm=%s pid=%d prio=%d target_cpu=%03d\"\n"
        )
    }

    /// a capture of sched_waking with kernel chains and its tracking event, as the bar's jobs
    /// record it, holding `records`. its sample types aren't taken from a capture here: a
    /// tracepoint opens only through the tracing directory, which is root's on this machine, so no
    /// `perf evlist -v` of one could be read. the tracking event's is the dummy's above, which a
    /// capture with chains gets.
    pub(crate) fn wakes_file(records: &[(u32, Vec<u8>)]) -> Vec<u8> {
        file_of(
            records,
            AS_KEPT,
            &[
                (TRACEPOINT, WAKING_ID, 0x105a7),
                (SOFTWARE, SW_DUMMY, 0x10087),
            ],
            Some(&tracing_data(&waking_format())),
        )
    }

    /// a sched_waking sample's bytes: `pid`'s thread `tid` woke `wakee` on `cpu` at `at_ns`,
    /// through `kernel`.
    pub(crate) fn waking(
        (pid, tid): (u32, u32),
        wakee: u32,
        cpu: u32,
        at_ns: u64,
        kernel: &[u64],
    ) -> (u32, Vec<u8>) {
        let mut body = Vec::new();
        body.extend(1u64.to_le_bytes());
        body.extend(0u64.to_le_bytes());
        body.extend(pid.to_le_bytes());
        body.extend(tid.to_le_bytes());
        body.extend(at_ns.to_le_bytes());
        body.extend(cpu.to_le_bytes());
        body.extend(0u32.to_le_bytes());
        body.extend(1u64.to_le_bytes());
        body.extend(((kernel.len() + 1) as u64).to_le_bytes());
        body.extend(CONTEXT_KERNEL.to_le_bytes());
        for ip in kernel {
            body.extend(ip.to_le_bytes());
        }
        let mut raw = vec![0u8; 36];
        raw[24..28].copy_from_slice(&wakee.to_le_bytes());
        body.extend((raw.len() as u32).to_le_bytes());
        body.extend(raw);
        (Kind::Sample.number(), body)
    }

    /// a thread's COMM record, with its trailing pid and tid, time, cpu and identifier: the process
    /// `pid` in both places, as perf writes a thread's rename.
    pub(crate) fn thread_named(pid: u32, tid: u32, at_ns: u64, name: &str) -> (u32, Vec<u8>) {
        let (kind, mut body) = named_as(tid, at_ns, name, 2);
        body[0..4].copy_from_slice(&pid.to_le_bytes());
        let trailing = body.len() - 32;
        body[trailing..trailing + 4].copy_from_slice(&pid.to_le_bytes());
        (kind, body)
    }

    /// a main thread's context-switch sample's bytes: identifier, ip, pid and tid, time, cpu,
    /// callchain.
    pub(crate) fn switch(tid: u32, cpu: u32, at_ns: u64, kernel: &[u64]) -> (u32, Vec<u8>) {
        thread_switch(tid, tid, cpu, at_ns, (kernel, &[]))
    }

    /// [`switch`] of thread `tid` of process `pid`, with `user` frames after the kernel's, each
    /// run of frames led by its context's marker, as a capture recorded without
    /// `--kernel-callchains` writes them.
    pub(crate) fn thread_switch(
        pid: u32,
        tid: u32,
        cpu: u32,
        at_ns: u64,
        (kernel, user): (&[u64], &[u64]),
    ) -> (u32, Vec<u8>) {
        let mut body = Vec::new();
        body.extend(1u64.to_le_bytes());
        body.extend(0u64.to_le_bytes());
        body.extend(pid.to_le_bytes());
        body.extend(tid.to_le_bytes());
        body.extend(at_ns.to_le_bytes());
        body.extend(cpu.to_le_bytes());
        body.extend(0u32.to_le_bytes());
        let mut chain = vec![CONTEXT_KERNEL];
        chain.extend(kernel);
        if !user.is_empty() {
            chain.push(CONTEXT_USER);
            chain.extend(user);
        }
        body.extend((chain.len() as u64).to_le_bytes());
        for ip in chain {
            body.extend(ip.to_le_bytes());
        }
        (Kind::Sample.number(), body)
    }

    /// a main thread's COMM record, with its trailing tid, time, cpu and identifier.
    pub(crate) fn named(tid: u32, at_ns: u64, name: &str) -> (u32, Vec<u8>) {
        named_as(tid, at_ns, name, 2)
    }

    /// [`named`] with the event id its trailing fields give, which perf leaves 0 in the records it
    /// writes itself from /proc when the capture starts.
    fn named_as(tid: u32, at_ns: u64, name: &str, id: u64) -> (u32, Vec<u8>) {
        let mut body = Vec::new();
        body.extend(tid.to_le_bytes());
        body.extend(tid.to_le_bytes());
        let mut text = name.as_bytes().to_vec();
        text.resize((name.len() + 1).div_ceil(8) * 8, 0);
        body.extend(text);
        body.extend(tid.to_le_bytes());
        body.extend(tid.to_le_bytes());
        body.extend(at_ns.to_le_bytes());
        body.extend(0u32.to_le_bytes());
        body.extend(0u32.to_le_bytes());
        body.extend(id.to_le_bytes());
        (Kind::Comm.number(), body)
    }

    /// the MMAP2 record perf writes for the kernel's image, its page offset the kernel's `_text`.
    pub(crate) fn mapped(text: u64) -> (u32, Vec<u8>) {
        let mut body = vec![0u8; 64];
        body[0..4].copy_from_slice(&(-1i32).to_le_bytes());
        body[24..32].copy_from_slice(&text.to_le_bytes());
        let mut name = b"[kernel.kallsyms]_text".to_vec();
        name.resize(name.len().div_ceil(8) * 8 + 8, 0);
        body.extend(name);
        (Kind::Mmap2.number(), body)
    }

    pub(crate) fn round() -> (u32, Vec<u8>) {
        (Kind::FinishedRound.number(), Vec::new())
    }

    /// the sample id fields the switch event adds to a record it writes at `at_ns` on `cpu`:
    /// tid, time, cpu and identifier.
    fn trailer(at_ns: u64, cpu: u32) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend(0u64.to_le_bytes());
        body.extend(at_ns.to_le_bytes());
        body.extend(cpu.to_le_bytes());
        body.extend(0u32.to_le_bytes());
        body.extend(1u64.to_le_bytes());
        body
    }

    /// the LOST record the kernel writes on `cpu` just before the record stamped `at_ns`, for
    /// `lost` records it had no room for.
    pub(crate) fn lost(cpu: u32, at_ns: u64, lost: u64) -> (u32, Vec<u8>) {
        let mut body = Vec::new();
        body.extend(1u64.to_le_bytes());
        body.extend(lost.to_le_bytes());
        body.extend(trailer(at_ns, cpu));
        (Kind::Lost.number(), body)
    }

    /// the LOST_SAMPLES record perf writes as a capture ends, its sample id fields zero but for
    /// the event's identifier.
    fn counted_lost(lost: u64) -> (u32, Vec<u8>) {
        let mut body = Vec::new();
        body.extend(lost.to_le_bytes());
        body.extend(trailer(0, 0));
        (Kind::LostSamples.number(), body)
    }

    fn written(records: &[(u32, Vec<u8>)]) -> (tempfile::TempDir, std::path::PathBuf) {
        written_as(records, AS_KEPT)
    }

    fn written_as(
        records: &[(u32, Vec<u8>)],
        recorded: Recorded,
    ) -> (tempfile::TempDir, std::path::PathBuf) {
        bytes_written(&file_as(records, recorded))
    }

    /// `bytes` as a capture in a directory of its own.
    pub(crate) fn bytes_written(bytes: &[u8]) -> (tempfile::TempDir, std::path::PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("system.data");
        std::fs::write(&path, bytes).unwrap();
        (directory, path)
    }

    /// `bytes`, a capture, with its data section's size cut 4 bytes short, so its last record runs
    /// past the section's end as a capture cut off mid-record does.
    fn cut_mid_record(bytes: &[u8]) -> Vec<u8> {
        let mut cut = bytes.to_vec();
        let size = u64_at(&cut, 48) - 4;
        cut[48..56].copy_from_slice(&size.to_le_bytes());
        cut
    }

    // a capture on perf's default clock, or on a clock other than the monotonic one, is refused
    // by name, whether it's read here or decoded by another program. one on the monotonic clock
    // reads.
    #[test]
    fn a_capture_on_a_clock_other_than_the_monotonic_one_is_refused() {
        let records = [switch(7, 0, 10, &[0xffff_0010])];
        let (_kept, path) = written(&records);
        assert_eq!(read_split(&path, &[(0, 50)], 1).unwrap().0.samples.len(), 1);
        check_clock(&path).unwrap();
        for clock in [None, Some(0)] {
            let (_directory, path) = written_as(&records, Recorded { clock, ..AS_KEPT });
            let error = read_split(&path, &[(0, 50)], 1).unwrap_err();
            assert!(
                error.contains("not the monotonic one"),
                "{clock:?}: {error}"
            );
            let error = check_clock(&path).unwrap_err();
            assert!(
                error.contains("not the monotonic one"),
                "{clock:?}: {error}"
            );
        }
    }

    // a capture sampled at a fixed period gives that period, the time each of its samples stands
    // for. one sampled at a frequency is refused by name, since its samples each stand for a
    // different time.
    #[test]
    fn a_fixed_period_is_read_and_a_frequency_refused() {
        // the first event's attribute, after the 104-byte header and the two events' ids.
        const ATTR: usize = 104 + 2 * 8;
        let mut bytes = file(&[switch(7, 0, 10, &[0xffff_0010])]);
        bytes[ATTR + 16..ATTR + 24].copy_from_slice(&1_000_000u64.to_le_bytes());
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cpu.data");
        std::fs::write(&path, &bytes).unwrap();
        assert_eq!(sample_period(&path), Ok(1_000_000));
        let flags = u64_at(&bytes, ATTR + 40) | FREQ;
        bytes[ATTR + 40..ATTR + 48].copy_from_slice(&flags.to_le_bytes());
        std::fs::write(&path, &bytes).unwrap();
        let error = sample_period(&path).unwrap_err();
        assert!(error.contains("record it with -c"), "{error}");
    }

    // a compressed record holds events a read would otherwise pass over, so a read refuses it as
    // the count does.
    #[test]
    fn a_compressed_record_is_refused_by_a_read() {
        for kind in [Kind::Compressed, Kind::Compressed2] {
            let (_directory, path) = written(&[
                switch(7, 0, 10, &[0xffff_0010]),
                (kind.number(), vec![0u8; 8]),
            ]);
            let error = read_split(&path, &[(0, 50)], 1).unwrap_err();
            assert!(error.contains("compressed record"), "{kind:?}: {error}");
        }
    }

    // a data section that ends a few bytes into a record header is an error from the count and
    // the read, not a hang.
    #[test]
    fn a_record_header_cut_short_is_an_error_not_a_hang() {
        let mut bytes = file(&[switch(7, 0, 10, &[0xffff_0010])]);
        bytes.extend([0u8; 4]);
        let data_len = u64_at(&bytes, 48) + 4;
        bytes[48..56].copy_from_slice(&data_len.to_le_bytes());
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("system.data");
        std::fs::write(&path, bytes).unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        let counting = path.clone();
        std::thread::spawn(move || sender.send(record_counts(&counting)).unwrap());
        // the deadline only turns a count that never returns into a failure that says so.
        let counted = receiver
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("counting a capture cut short inside a record header never returned");
        assert!(counted.unwrap_err().contains("runs past"));
        assert!(
            read_split(&path, &[(0, 50)], 1)
                .unwrap_err()
                .contains("runs past")
        );
    }

    // a record too short for the fields its event says it carries, or a callchain longer than its
    // sample, is an error naming the record, not a panic.
    #[test]
    fn a_record_too_short_for_its_fields_is_an_error_not_a_panic() {
        let mut endless = switch(7, 0, 10, &[]);
        let frames_at = endless.1.len() - 16;
        endless.1[frames_at..frames_at + 8].copy_from_slice(&u64::MAX.to_le_bytes());
        for (name, record) in [
            (
                "a sample cut after its identifier",
                (Kind::Sample.number(), 1u64.to_le_bytes().to_vec()),
            ),
            ("a callchain of u64::MAX frames", endless),
            (
                "a COMM record of half its ids",
                (Kind::Comm.number(), 7u32.to_le_bytes().to_vec()),
            ),
            (
                "a COMM record shorter than its sample id fields",
                (Kind::Comm.number(), {
                    let mut body = Vec::new();
                    body.extend(7u32.to_le_bytes());
                    body.extend(7u32.to_le_bytes());
                    body.extend(2u64.to_le_bytes());
                    body
                }),
            ),
            (
                "a LOST record of its id alone",
                (Kind::Lost.number(), 1u64.to_le_bytes().to_vec()),
            ),
        ] {
            let (_directory, path) = written(&[record]);
            let read = std::panic::catch_unwind(|| read_split(&path, &[(0, 50)], 1));
            match read {
                Ok(Err(error)) => assert!(error.contains("the record at"), "{name}: {error}"),
                Ok(Ok(read)) => panic!("{name} read as {read:?}"),
                Err(_) => panic!("{name} panicked the read"),
            }
        }
    }

    // a capture whose events add no sample id fields to their other records gives a COMM record
    // no time, so it's passed over rather than its name's bytes read as an identifier and a time,
    // and a LOST record says nowhere its records were lost, so it's refused.
    #[test]
    fn records_without_sample_id_fields_are_read_as_having_none() {
        let bare = Recorded {
            sample_id_all: false,
            ..AS_KEPT
        };
        let mut comm = Vec::new();
        comm.extend(7u32.to_le_bytes());
        comm.extend(7u32.to_le_bytes());
        comm.extend(*b"shikumi\0");
        let (_directory, path) = written_as(
            &[
                (Kind::Comm.number(), comm),
                switch(7, 0, 10, &[0xffff_0010]),
            ],
            bare,
        );
        let read = read_split(&path, &[(0, 50)], 1).unwrap().0;
        assert_eq!(read.comms, []);
        assert_eq!(read.samples.len(), 1);
        let mut lost = Vec::new();
        lost.extend(1u64.to_le_bytes());
        lost.extend(3u64.to_le_bytes());
        let (_directory, path) = written_as(&[(Kind::Lost.number(), lost)], bare);
        let error = read_split(&path, &[(0, 50)], 1).unwrap_err();
        assert!(error.contains("neither when nor on which CPU"), "{error}");
    }

    // a loss is placed after the last switch sample on its CPU before it, read from an earlier
    // piece when the cut falls between them, and before the record stamped with its time. perf's
    // count as the capture ends places nothing. whether a stretch could hold it follows from that
    // place and its CPU.
    #[test]
    fn a_loss_is_placed_after_its_cpu_s_last_sample_however_the_capture_is_cut() {
        let (_directory, path) = written(&[
            switch(7, 0, 10, &[0xffff_0010]),
            switch(9, 1, 15, &[0xffff_0010]),
            round(),
            switch(9, 1, 20, &[0xffff_0010]),
            round(),
            lost(0, 30, 2),
            switch(9, 0, 30, &[0xffff_0010]),
            round(),
            counted_lost(5),
        ]);
        let whole = read_split(&path, &[(0, 50)], 1).unwrap().0;
        assert_eq!(
            whole.losses.places(),
            [Loss {
                cpu: 0,
                after_ns: Some(10),
                at_ns: 30,
                lost: 2
            }]
        );
        assert_eq!(whole.losses.counted(), 5);
        for pieces in [2, 3, 8] {
            assert_eq!(
                read_split(&path, &[(0, 50)], pieces).unwrap().0,
                whole,
                "{pieces} pieces"
            );
        }
        let losses = &whole.losses;
        assert!(losses.over(Some(0), 10, 30), "the stretch it was lost in");
        assert!(losses.over(Some(0), 0, 40), "a stretch around it");
        assert!(
            losses.over(None, 15, 20),
            "any CPU's stretch over its place"
        );
        assert!(
            !losses.over(Some(0), 0, 10),
            "a stretch before the sample it follows"
        );
        assert!(
            !losses.over(Some(0), 30, 40),
            "a stretch from its follower on"
        );
        assert!(!losses.over(Some(1), 10, 30), "another CPU's stretch");
    }

    // a switch capture without chains, perf's shape for `bar faults`, has its switches read by
    // where `ID` falls in the layout both events share, with their thread, CPU and time. the
    // dummy's samples aren't read.
    #[test]
    fn a_switch_capture_without_chains_is_read_by_its_id() {
        let (_directory, path) = bytes_written(&bare_switches_file(&[
            bare_switch(2, 7, 0, 8),
            bare_switch(1, 7, 3, 10),
            round(),
        ]));
        let read = read_split(&path, &[(0, 50)], 1).unwrap().0;
        assert_eq!(
            read.samples,
            [Sample {
                pid: 7,
                tid: 7,
                cpu: 3,
                at_ns: 10,
                kernel: Vec::new(),
                user: Vec::new(),
                addr: None,
            }]
        );
    }

    // a planted capture's samples come back with their thread, CPU, time and kernel frames, and
    // a fault recorded with its address keeps it, with no callchain, and each mapping record
    // comes back whole with its time, whichever window it's in. the tracking event's samples, the
    // dummy's, aren't read.
    #[test]
    fn a_fault_keeps_its_address_and_a_mapping_its_file() {
        let (_directory, path) = bytes_written(&faults_file(&[
            region(
                7,
                5,
                (0x1000, 0x2000, 0x3000),
                "/nix/store/x-shikumi/bin/shikumi",
            ),
            tracked(7, 0, 8),
            fault(7, 0, 10, 0x1800),
            round(),
        ]));
        let read = read_split(&path, &[(9, 50)], 1).unwrap().0;
        assert_eq!(
            read.samples,
            [Sample {
                pid: 7,
                tid: 7,
                cpu: 0,
                at_ns: 10,
                kernel: Vec::new(),
                user: Vec::new(),
                addr: Some(0x1800),
            }]
        );
        assert_eq!(
            read.mappings,
            [Mapping {
                pid: 7,
                at_ns: 5,
                start: 0x1000,
                len: 0x2000,
                pgoff: 0x3000,
                file: "/nix/store/x-shikumi/bin/shikumi".to_owned(),
                id: Some(FileId {
                    dev: (0, 37),
                    ino: 0
                }),
            }]
        );
    }

    // a planted capture's samples come back only inside the windows, and a main thread's COMM
    // comes back with its time.
    #[test]
    fn a_planted_capture_reads_as_its_samples_inside_the_windows() {
        let (_directory, path) = written(&[
            named(7, 5, "shikumi"),
            switch(7, 0, 10, &[0xffff_0010, 0xffff_0020]),
            round(),
            switch(9, 1, 20, &[0xffff_0030]),
            switch(7, 1, 90, &[0xffff_0010]),
        ]);
        let read = read_split(&path, &[(0, 50)], 1).unwrap().0;
        assert_eq!(
            read.samples,
            [
                Sample {
                    pid: 7,
                    tid: 7,
                    cpu: 0,
                    at_ns: 10,
                    kernel: vec![0xffff_0010, 0xffff_0020],
                    user: Vec::new(),
                    addr: None,
                },
                Sample {
                    pid: 9,
                    tid: 9,
                    cpu: 1,
                    at_ns: 20,
                    kernel: vec![0xffff_0030],
                    user: Vec::new(),
                    addr: None,
                },
            ]
        );
        assert_eq!(
            read.comms,
            [Comm {
                pid: 7,
                tid: 7,
                at_ns: 5,
                comm: "shikumi".to_owned()
            }]
        );
    }

    // the data section cut at its rounds into any number of pieces reads as it does whole, in the
    // same order.
    #[test]
    fn a_capture_cut_into_pieces_reads_as_it_does_whole() {
        let mut records = vec![named(7, 1, "shikumi")];
        for k in 0..400u64 {
            records.push(switch(
                if k % 3 == 0 { 7 } else { 9 },
                (k % 4) as u32,
                10 + k,
                &[0xffff_0000 + k],
            ));
            if k % 7 == 0 {
                records.push(round());
            }
        }
        let (_directory, path) = written(&records);
        let whole = read_split(&path, &[(0, 1_000)], 1).unwrap().0;
        assert_eq!(whole.samples.len(), 400);
        for pieces in [2, 5, 16, 64] {
            assert_eq!(
                read_split(&path, &[(0, 1_000)], pieces).unwrap().0,
                whole,
                "{pieces} pieces"
            );
        }
    }

    // a COMM record perf wrote itself at the capture's start names event id 0, which perf reads as
    // its first event's: it's read, not refused as an id no attribute has.
    #[test]
    fn a_record_perf_wrote_itself_reads_as_its_first_event_s() {
        let (_directory, path) = written(&[
            named_as(7, 3, "shikumi", 0),
            switch(7, 0, 10, &[0xffff_0010]),
        ]);
        let read = read_split(&path, &[(0, 50)], 1).unwrap().0;
        assert_eq!(read.comms.len(), 1, "{read:?}");
        assert_eq!(read.comms[0].at_ns, 3);
        assert_eq!(read.samples.len(), 1);
    }

    // windows read again from the rounds a first read indexed give exactly what a read of the whole
    // file within them gives, whether a window falls in one round, spans several, or reaches a
    // round whose samples came out of time order with the round before it.
    #[test]
    fn windows_read_from_the_indexed_rounds_read_as_the_whole_file_does() {
        let mut records = vec![named(7, 1, "shikumi")];
        for k in 0..200u64 {
            // every tenth sample is written late, its time inside the round before its own.
            let at = if k % 10 == 9 { 10 * k - 35 } else { 10 * k };
            records.push(switch(7, (k % 3) as u32, at, &[0xffff_0000 + k]));
            if k % 4 == 3 {
                records.push(round());
            }
        }
        let (_directory, path) = written(&records);
        let (first, rounds) = read_split(&path, &[(0, 5)], 3).unwrap();
        assert_eq!(first.samples.len(), 1);
        assert_eq!(rounds.span(), Some((0, 1_980)));
        for windows in [
            vec![(100, 105)],
            vec![(52, 58)],
            vec![(300, 700)],
            vec![(80, 90), (85, 120), (1_500, 1_600)],
            vec![(1_980, 5_000)],
        ] {
            let again = rounds.read(&windows).unwrap();
            let whole = read_split(&path, &windows, 1).unwrap().0;
            assert!(!whole.samples.is_empty(), "{windows:?} planted no sample");
            assert_eq!(again.samples, whole.samples, "{windows:?}");
        }
    }

    // a capture's records come back counted by type, every record once, and print as perf's
    // `report --stats` prints them. one holding compressed records is refused, since its events
    // aren't counted.
    #[test]
    fn a_capture_s_records_are_counted_by_type_as_perf_counts_them() {
        let mut records = vec![mapped(0x1000), named(7, 1, "shikumi"), named(9, 1, "other")];
        for k in 0..5u64 {
            records.push(switch(7, 0, 10 + k, &[0xffff_0000]));
            if k % 2 == 1 {
                records.push(round());
            }
        }
        let (_directory, path) = written(&records);
        let counts = record_counts(&path).unwrap();
        assert_eq!(
            counts.into_iter().collect::<Vec<_>>(),
            [
                (Kind::Comm.number(), 2),
                (Kind::Sample.number(), 5),
                (Kind::Mmap2.number(), 1),
                (Kind::FinishedRound.number(), 2)
            ]
        );
        assert_eq!(
            render_stats(&record_counts(&path).unwrap()),
            "Aggregated stats:\n               TOTAL events:         10\n                COMM events:          2  (20.0%)\n              SAMPLE events:          5  (50.0%)\n               MMAP2 events:          1  (10.0%)\n      FINISHED_ROUND events:          2  (20.0%)\n"
        );
        records.push((Kind::Compressed.number(), vec![0u8; 8]));
        let (_directory, compressed) = written(&records);
        let error = record_counts(&compressed).unwrap_err();
        assert!(error.contains("compressed records"), "{error}");
    }

    // a sample naming an event its own capture doesn't have, such as a per-thread capture's in a
    // system-wide one, is refused where it lies, as is a capture cut off inside a record.
    #[test]
    fn a_capture_holding_another_capture_s_record_or_cut_mid_record_is_refused() {
        let mut stray = switch(7, 0, 12, &[0xffff_0000]);
        stray.1[..8].copy_from_slice(&39_660_600u64.to_le_bytes());
        let records = vec![
            mapped(0x1000),
            switch(7, 0, 10, &[0xffff_0000]),
            round(),
            switch(7, 0, 11, &[0xffff_0000]),
            stray,
            switch(7, 0, 13, &[0xffff_0000]),
            round(),
        ];
        let (_directory, path) = written(&records);
        let error = record_counts(&path).unwrap_err();
        assert!(
            error.contains("the record at") && error.contains("39660600"),
            "{error}"
        );
        let whole: Vec<(u32, Vec<u8>)> = records
            .iter()
            .enumerate()
            .filter(|(at, _)| *at != 4)
            .map(|(_, record)| record.clone())
            .collect();
        let (_directory, kept) = written(&whole);
        let bytes = std::fs::read(&kept).unwrap();
        assert!(record_counts(&kept).is_ok());
        let cut = kept.with_extension("cut");
        std::fs::write(&cut, cut_mid_record(&bytes)).unwrap();
        let error = record_counts(&cut).unwrap_err();
        assert!(
            error.contains("doesn't fit") || error.contains("runs past"),
            "{error}"
        );
    }

    // a file perf never finished, with an empty data section, is refused by name, not read as an
    // empty capture.
    #[test]
    fn a_capture_perf_never_finished_is_refused() {
        let (_directory, path) = written(&[]);
        let error = read_split(&path, &[(0, 10)], 1).unwrap_err();
        assert!(error.contains("perf didn't finish writing it"), "{error}");
    }

    // a planted capture of wakeups reads as the task that woke each, the task it woke, when and
    // where, with its kernel frames, every thread's COMM kept, since a waker is any thread. a
    // context-switch capture's samples aren't wakeups.
    #[test]
    fn a_planted_capture_of_wakeups_reads_as_its_wakers_and_wakees() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("wakes.data");
        std::fs::write(
            &path,
            wakes_file(&[
                thread_named(7, 9, 5, "tokio-rt-worker"),
                waking((9, 9), 7, 3, 10, &[0xffff_0010, 0xffff_0020]),
                round(),
                waking((9, 9), 7, 3, 90, &[0xffff_0010]),
            ]),
        )
        .unwrap();
        let read = read_split(&path, &[(0, 50)], 1).unwrap().0;
        assert_eq!(
            read.wakes,
            [Wake {
                pid: 9,
                tid: 9,
                cpu: 3,
                at_ns: 10,
                wakee: 7,
                kernel: vec![0xffff_0010, 0xffff_0020],
            }]
        );
        assert_eq!(read.samples, []);
        assert_eq!(read.comms.len(), 1, "the worker thread's name is kept");
        assert_eq!(read.comms[0].comm, "tokio-rt-worker");
        let (_switches, path) = written(&[switch(7, 0, 10, &[0xffff_0010])]);
        assert_eq!(read_split(&path, &[(0, 50)], 1).unwrap().0.wakes, []);
    }

    // tracing data that isn't perf's, or a wakeup format with no pid field, is refused by name,
    // not read as wakeups of whatever its bytes say.
    #[test]
    fn a_wakeup_capture_whose_format_can_t_be_read_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("wakes.data");
        let mut bytes = wakes_file(&[waking((9, 9), 7, 3, 10, &[])]);
        let magic = bytes.len() - tracing_data(&waking_format()).len();
        bytes[magic] = 0;
        std::fs::write(&path, &bytes).unwrap();
        let error = read_split(&path, &[(0, 50)], 1).unwrap_err();
        assert!(error.contains("tracing magic"), "{error}");
        let format = waking_format().replace("pid_t pid;", "pid_t who;");
        let bytes = file_of(
            &[waking((9, 9), 7, 3, 10, &[])],
            AS_KEPT,
            &[
                (TRACEPOINT, WAKING_ID, 0x105a7),
                (SOFTWARE, SW_DUMMY, 0x10087),
            ],
            Some(&tracing_data(&format)),
        );
        std::fs::write(&path, bytes).unwrap();
        let error = read_split(&path, &[(0, 50)], 1).unwrap_err();
        assert!(error.contains("no 4-byte pid field"), "{error}");
    }

    // a window takes the items from its start up to but not including its end, so of two windows
    // that meet at 20, the item at 20 is the second's alone.
    #[test]
    fn a_window_takes_its_start_and_leaves_its_end_to_the_next() {
        let at = [0u64, 10, 20, 30];
        assert_eq!(within(&at, |at| *at, (10, 20)), [10]);
        assert_eq!(within(&at, |at| *at, (20, 30)), [20]);
        assert_eq!(within(&at, |at| *at, (31, 40)), [] as [u64; 0]);
    }

    // kernel symbols name an address by the function it falls in, and only for the boot whose
    // kernel image the capture records.
    #[test]
    fn kernel_symbols_name_addresses_only_for_the_capture_s_boot() {
        let symbols = Symbols::of(
            "ffff0000 T _text\nffff0010 t schedule\nffff0020 T do_epoll_wait\nffff0030 d data\n",
        )
        .unwrap();
        assert_eq!(symbols.name(0xffff_0015), Some("schedule"));
        assert_eq!(symbols.name(0xffff_0025), Some("do_epoll_wait"));
        assert!(symbols.check(Some(0xffff_0000)).is_ok());
        assert!(
            symbols
                .check(Some(0xfffe_0000))
                .unwrap_err()
                .contains("another boot")
        );
        assert!(Symbols::of("0000000000000000 T _text\n0000000000000000 t schedule\n").is_err());
    }
}
