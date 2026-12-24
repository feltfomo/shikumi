//! the result record: one measured build, written as one JSON line. every executor's measurements
//! use this type, so comparing a candidate with the Cargo baseline is a join on these fields.
//!
//! a record that breaks a rule of its scenario's, for its buckets or its outcome, can't be made, by
//! a writer or by a reader.

use std::collections::HashMap;
use std::fmt;
use std::num::NonZeroU32;
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

use schemars::{JsonSchema, Schema};
use serde::{Deserialize, Serialize};
use shikumi_contract::{ContractError, Identifier, Sha256, Text, Trust, contract_version};
pub use shikumi_rust::Selection;

use crate::fixture::checkout::Checkouts;
use crate::fixture::overhead::{self, Shape, UnitGraph};
use crate::steps::{Bucket, Step};
use shikumi_fixtures::rust_workspace::{Edit, RustWorkspace, RustWorkspaceParams};

contract_version!(RecordVersion, 18, 8);

shikumi_contract::closed_set! {
    /// a record's version the bench reads, named `major.minor` as its `schema_version` has it.
    /// later minors add fields and rows, a major changes what a critical path's waits mean, and a
    /// record before 17.0 may name steps and a resource the trace no longer has,
    /// [`crate::retired`]'s.
    ReadRecord {
        Fourteen = "14.0": "each wait for queued resources on the critical path is charged whole, from what released its step, to the resource granted last",
        Fifteen = "15.0": "each wait for a queued resource is charged from its own ask, or the grant before it, to its grant, and a step's time asking for nothing is unasked",
        Sixteen = "16.0": "a wait behind a hold its trace's queues name, as a batch's for the write lock, is charged to what that holding step did, where 15.0 charged it to the resource with no holder",
        SixteenOne = "16.1": "as 16.0, with each step past the late bound saying its runtime thread's wait for a CPU across its lateness, which the late rule takes off it",
        Seventeen = "17.0": "each wait for a queued resource is charged from its own ask, or the grant before it, to its grant, a wait behind a hold its trace's queues name to what that holding step did, and each late step says its runtime thread's wait for a CPU, with no output room among a build's resources or steps",
        SeventeenOne = "17.1": "as 17.0, with the rows a build in a copy of its own times, and the machine's memory, swap and stalls at each build",
        SeventeenTwo = "17.2": "as 17.1, with an identity saying how much of a build's actions it compared, when it leaves out derivations whose builds give different bytes",
        SeventeenThree = "17.3": "as 17.2, with the least memory available while each build ran",
        SeventeenFour = "17.4": "as 17.3, with the load a row near the reserve held on the machine's memory",
        Eighteen = "18.0": "as 17.4, with a short-memory row's sessions read as what they take at rest on disk and in the memory root, where a link to them and the root's record of them were",
        EighteenOne = "18.1": "as 18.0, with a record able to name trace 14.1, whose late steps take their wait for a CPU from the worker that started them",
        EighteenTwo = "18.2": "as 18.1, with a record able to name trace 15.0, whose sessions are kept where their runs work, and with a short-memory row's sessions read at rest alone",
        EighteenThree = "18.3": "as 18.2, with a record able to name trace 15.2, and each poll of a build's that held its worker past the late bound",
        EighteenFour = "18.4": "as 18.3, with a record able to name trace 15.3, whose unit lines say the heights their claims were ordered by",
        EighteenFive = "18.5": "as 18.4, with a record able to name trace 15.4, whose held wait lines say their worker's faults and switches over the poll",
        EighteenSix = "18.6": "as 18.5, with a record able to name traces 15.5 to 15.8, and a critical path's polled stretch: a busy poll's time past what its readings show its own work ran on its CPU",
        EighteenSeven = "18.7": "as 18.6, with a record able to name traces 15.9 and 15.10, and an owned build's that asked no daemon, whose steps of the store's have no bucket",
        EighteenEight = "18.8": "as 18.7, with a record able to name trace 15.11, and each held poll still under way as its trace ended saying the most its worker may have been waiting for a CPU then, an overhead build naming the program its engine ran in with that program's own CPU time, and units that print lines",
    }
}

impl ReadRecord {
    /// the version the bench writes.
    pub const CURRENT: Self = Self::EighteenEight;

    /// the version's major and minor numbers, read from its name in the set.
    pub fn numbers(self) -> (u32, u32) {
        let (major, minor) = self
            .as_str()
            .split_once('.')
            .expect("a version in the set is named major.minor");
        (
            major.parse().expect("a version's major is a number"),
            minor.parse().expect("a version's minor is a number"),
        )
    }

    /// the version a record's `schema_version` names, if the bench reads it.
    fn of(major: u64, minor: u64) -> Option<Self> {
        Self::ALL.iter().copied().find(|version| {
            let (a, b) = version.numbers();
            (u64::from(a), u64::from(b)) == (major, minor)
        })
    }
}

/// one measured build whose buckets, outcome and fixture agree with each other. it holds the
/// record as written, checked, so writing it out never regenerates or re-checks anything.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawRecord", into = "RawRecord")]
pub struct Record {
    raw: RawRecord,
    /// the version the record was read at, which a record the bench makes is the current one.
    /// it's no field of the line: serde reads and writes a record through [`RawRecord`].
    read: ReadRecord,
}

/// what a writer fills to make a record. the unit count and graph depth aren't here. they come
/// from the fixture, so a record built in code can't claim a different graph than it names.
#[derive(Debug, Clone)]
pub struct RecordParts {
    pub started_at_unix_ms: u64,
    pub machine: Machine,
    pub nix: Option<NixImplementation>,
    pub candidate: Candidate,
    pub run: RunIdentity,
    pub transport: Option<Transport>,
    pub fixture: Fixture,
    pub scenario: Scenario,
    pub selection: Option<Selection>,
    pub incremental: Option<bool>,
    pub iteration: u32,
    pub slots: Option<NonZeroU32>,
    pub wall_time_ns: u64,
    pub cpu: Cpu,
    pub buckets: Vec<Bucket>,
    pub covered_ns: u64,
    pub outcome: Outcome,
    pub store_valid_paths: Option<u64>,
    pub peak_memory_bytes: Option<u64>,
    pub conditions: Option<Conditions>,
    pub short_memory: Option<ShortMemory>,
    pub beside_owner: Option<bool>,
    pub load: Option<crate::load::HeldLoad>,
    pub in_process: Option<InProcess>,
}

/// what the measuring program was and spent, for a build whose engine runs inside it rather than in
/// a `shikumi` it starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InProcess {
    /// the digest of the program that ran, which tells two checkouts' builds apart whatever commit
    /// the run was given.
    pub program: Sha256,
    /// the CPU time its own threads spent over the build. the daemon's work and the builders' are
    /// no part of it, so what else the daemon was busy with doesn't move it.
    pub cpu: CpuTime,
}

/// the record as written. it owns the published schema and its field descriptions; [`Record`]
/// adds the rules that span fields.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(
    title = "Shikumi benchmark record",
    transform = shikumi_contract::require_all_properties
)]
struct RawRecord {
    schema_version: RecordVersion,
    /// when the measured build started, in milliseconds since the Unix epoch.
    started_at_unix_ms: u64,
    machine: Machine,
    /// the Nix implementation the candidate ran against. null when no Nix is in play, as for the
    /// Cargo baseline.
    #[serde(deserialize_with = "Option::deserialize")]
    nix: Option<NixImplementation>,
    candidate: Candidate,
    /// the Shikumi commit whose code took the measurement: the candidate's, or the harness's own
    /// for a baseline it ran.
    commit: Commit,
    /// how work and outputs move between the candidate and the store. null when the candidate
    /// has no store transport.
    #[serde(deserialize_with = "Option::deserialize")]
    transport: Option<Transport>,
    fixture: Fixture,
    scenario: Scenario,
    /// which of the workspace's targets the build made, by the name `shikumi build` and Cargo
    /// select them by. null for a scenario that builds no workspace. a baseline row ran Cargo's
    /// command for the same selection, so rows compare only within one.
    #[serde(deserialize_with = "Option::deserialize")]
    selection: Option<Selection>,
    /// whether rustc's incremental compilation was on. null for fixtures that run no compiler.
    #[serde(deserialize_with = "Option::deserialize")]
    incremental: Option<bool>,
    /// the units the fixture holds: crates for a Rust workspace, units for an overhead graph. it
    /// must match the fixture.
    unit_count: u32,
    /// the fixture's longest dependency chain, in edges. it must match the fixture.
    graph_depth: u32,
    /// which run of its campaign the record came from, from 0. a campaign that runs a command
    /// again numbers each run, so records of one campaign can be grouped by run and compared as
    /// a spread rather than one figure.
    repetition: u32,
    /// which build of the scenario this is within its run, from 0.
    iteration: u32,
    /// how many units the candidate let run at once. null for a candidate without build slots,
    /// which Cargo and the store's own operations are.
    #[serde(deserialize_with = "Option::deserialize")]
    slots: Option<NonZeroU32>,
    /// elapsed wall-clock time of the measured build, in nanoseconds.
    wall_time_ns: u64,
    cpu: Cpu,
    /// where the wall time went, one bucket per kind of step, in step order. every step the
    /// candidate's mechanism pays in the scenario has a bucket.
    buckets: Vec<Bucket>,
    /// the wall time at least one bucket's run covered, in nanoseconds. the rest went to work no
    /// bucket names, such as scheduling and waiting.
    covered_ns: u64,
    outcome: Outcome,
    /// how many valid paths the store held when the build started. null when it wasn't read.
    #[serde(deserialize_with = "Option::deserialize")]
    store_valid_paths: Option<u64>,
    /// the most memory the job's cgroup under a recorder, and else the measuring process's own,
    /// held at once over the build, the build's own processes and the page cache and memory
    /// filesystem pages they made, in bytes. null where the cgroup's `memory.peak` can't be read
    /// and reset.
    #[serde(deserialize_with = "Option::deserialize")]
    peak_memory_bytes: Option<u64>,
    /// the shikumi package, toolchain and builder the measured checkout builds, and its tree's
    /// diff, which the bench refused any other binary or toolchain against. the package builds
    /// with the flake's release profile. null for a run that measured no checkout's shikumi, and
    /// absent from every record written before it was recorded.
    #[serde(default)]
    built: Option<crate::identity::Built>,
    /// where a diagnostic run placed Shikumi's own directories, by the directory each was given.
    /// null for the layout Shikumi makes, which every campaign measures, and absent from every
    /// record written before it was recorded. the verdict shows a row
    /// of a placed run only as a diagnostic.
    #[serde(default)]
    placement: Option<crate::placement::Placement>,
    /// the machine around the build: its memory and swap as the build started, and its stalls
    /// and swapping over it. null where the bench didn't read them, as for the store's own
    /// operations, and absent from a record before 17.1.
    #[serde(default)]
    conditions: Option<Conditions>,
    /// the memory filesystem a short-memory row's Shikumi build ran on. null for every other
    /// record, and absent from a record before 17.1.
    #[serde(default)]
    short_memory: Option<ShortMemory>,
    /// whether an owner of the worktree was at work as the timed build started, as the
    /// worktree's running lock said: read for a Shikumi build of a row whose untimed builds came
    /// first, and null for every other record. absent from a record before 17.1.
    #[serde(default)]
    beside_owner: Option<bool>,
    /// the load a row held on the machine's memory across its Shikumi build, so the build started
    /// near the reserve: what it held, what it was sized from, how it ended and what else held
    /// the machine's memory. null for every other record, and absent from a record before 17.4.
    #[serde(default)]
    load: Option<crate::load::HeldLoad>,
    /// the measuring program, for a build whose engine ran inside it, as an overhead fixture's
    /// does. null for every other record, and absent from a record before 18.8.
    #[serde(default)]
    in_process: Option<InProcess>,
}

/// the machine around one build, read by [`crate::measure::ConditionsReading`]. the load the
/// rest of the machine put on it is the record's CPU, [`Cpu::outside`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub struct Conditions {
    /// /proc/meminfo's `MemAvailable` and `MemFree` as the build started, in bytes.
    pub memory_available_bytes: u64,
    pub memory_free_bytes: u64,
    /// the least `MemAvailable` read while the build ran, every 100 ms from its start to its end,
    /// in bytes: a dip between the two readings above shows only here. null where nothing could
    /// be read, and absent from a record before 17.3.
    #[serde(default)]
    pub memory_available_least_bytes: Option<u64>,
    /// /proc/meminfo's `SwapTotal` and `SwapFree` as the build started, in bytes.
    pub swap_total_bytes: u64,
    pub swap_free_bytes: u64,
    /// pages swapped in and out over the build, /proc/vmstat's `pswpin` and `pswpout`.
    pub swapped_in_pages: u64,
    pub swapped_out_pages: u64,
    /// the machine's stall on memory over the build, from /proc/pressure/memory. null where the
    /// kernel keeps no pressure.
    #[serde(deserialize_with = "Option::deserialize")]
    pub memory_stall: Option<Stall>,
    /// the same for storage I/O, from /proc/pressure/io.
    #[serde(deserialize_with = "Option::deserialize")]
    pub io_stall: Option<Stall>,
}

/// a pressure file's two totals, or their growth over a window: how long some task, and every
/// task that could run at once, waited on the resource, in microseconds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Stall {
    pub some_us: u64,
    pub full_us: u64,
}

impl Stall {
    /// what grew from `earlier` to this reading, none of it below zero.
    pub fn since(self, earlier: Self) -> Self {
        Self {
            some_us: self.some_us.saturating_sub(earlier.some_us),
            full_us: self.full_us.saturating_sub(earlier.full_us),
        }
    }

    /// a reading's `some/full`, in `unit`, or that it wasn't read.
    pub fn shown(stall: Option<Self>, unit: StallUnit) -> String {
        stall.map_or_else(
            || "not read".to_owned(),
            |stall| {
                let (per_us, places) = match unit {
                    StallUnit::Milliseconds => (1e3, 1),
                    StallUnit::Seconds => (1e6, 2),
                };
                format!(
                    "{:.places$}/{:.places$}",
                    stall.some_us as f64 / per_us,
                    stall.full_us as f64 / per_us
                )
            },
        )
    }
}

/// how a reading shows a stall's two times: milliseconds to a tenth, for a wait's, or seconds to
/// a hundredth, for a step's or a timer's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StallUnit {
    Milliseconds,
    Seconds,
}

/// the private memory filesystem a short-memory row's Shikumi build ran on, sized from the sessions
/// of the round's control so its reserve held as the lead build started and didn't as the timed one
/// did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShortMemory {
    /// the filesystem's size, in bytes: the edited sessions and the reserve, and a tenth more.
    pub size_bytes: u64,
    /// the edited sessions it was sized from: the round's control's, as the bench measured them.
    pub edited_sessions_bytes: u64,
    /// the file the bench filled the filesystem with before the timed build, in bytes, so the
    /// reserve fails as something else holding memory makes it fail.
    pub filler_bytes: u64,
    /// what it had free as the timed build started, under the reserve.
    pub free_at_start_bytes: u64,
    /// the worktree's sessions as the namespace saw them as the timed build returned, before its
    /// owner's upkeep could move them, and once its owner was done.
    pub at_return: SessionsAfter,
    pub after: SessionsAfter,
}

/// a short-memory row's worktree's sessions: what they take at rest on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub struct SessionsAfter {
    /// the blocks the worktree's sessions take in the user's memory root, in bytes: none, since a
    /// build works on its sessions at rest. records of 18.0 and 18.1 read them where an owner
    /// hadn't written them back yet, and every record shares this shape.
    pub in_memory_bytes: u64,
    /// the blocks the sessions' files take at rest on disk, in bytes, counted at every path, as a
    /// hard-linked file is counted once for each of its names, and at every file once.
    pub blocks_per_path_bytes: u64,
    pub blocks_per_file_bytes: u64,
}

impl SessionsAfter {
    /// whether the sessions were all at rest on disk, nothing of them left in memory.
    pub fn at_rest(&self) -> bool {
        self.in_memory_bytes == 0 && self.blocks_per_file_bytes > 0
    }
}

/// what a short-memory row's filesystem had as its timed build started, which the build's
/// [`ShortMemory`] says beside what its sessions did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShortStart {
    pub size_bytes: u64,
    pub edited_sessions_bytes: u64,
    pub filler_bytes: u64,
    pub free_at_start_bytes: u64,
}

impl ShortStart {
    /// the build's reading, with its sessions as the namespace read them as it returned and after
    /// its owner.
    pub fn after(self, at_return: SessionsAfter, after: SessionsAfter) -> ShortMemory {
        ShortMemory {
            size_bytes: self.size_bytes,
            edited_sessions_bytes: self.edited_sessions_bytes,
            filler_bytes: self.filler_bytes,
            free_at_start_bytes: self.free_at_start_bytes,
            at_return,
            after,
        }
    }
}

impl TryFrom<RawRecord> for Record {
    type Error = ContractError;

    fn try_from(raw: RawRecord) -> Result<Self, Self::Error> {
        let model = raw.fixture.model()?;
        if raw.unit_count != model.graph.units {
            return Err(ContractError::new(format!(
                "unit_count {} doesn't match the fixture's {} units",
                raw.unit_count, model.graph.units
            )));
        }
        if raw.graph_depth != model.graph.depth {
            return Err(ContractError::new(format!(
                "graph_depth {} doesn't match the fixture's depth {}",
                raw.graph_depth, model.graph.depth
            )));
        }
        check(&raw, &model)?;
        Ok(Self {
            raw,
            read: ReadRecord::CURRENT,
        })
    }
}

impl From<Record> for RawRecord {
    fn from(record: Record) -> Self {
        record.raw
    }
}

/// every rule a record holds, against its fixture's model, generated once.
fn check(raw: &RawRecord, model: &FixtureModel) -> Result<(), ContractError> {
    raw.scenario.fits(&raw.fixture)?;
    check_context(raw)?;
    check_buckets(raw)?;
    raw.outcome.check(raw, model)
}

/// the wording every rule a record breaks is reported in.
pub fn unmet(scenario: Scenario, detail: impl fmt::Display) -> String {
    format!("the {scenario:?} scenario didn't measure what it claims: {detail}")
}

fn refuse(scenario: Scenario, detail: impl fmt::Display) -> ContractError {
    ContractError::new(unmet(scenario, detail))
}

/// each step at most once, every one inside the timer, and every step the mechanism pays in the
/// scenario present. a missing bucket is a step the record's timer didn't measure.
fn check_buckets(raw: &RawRecord) -> Result<(), ContractError> {
    // a step's index is a bit, so a record's buckets are checked without allocating.
    const _: () = assert!(crate::retired::RecordedStep::COUNT <= u64::BITS as usize);
    let mut seen = 0u64;
    for bucket in &raw.buckets {
        let bit = 1u64 << bucket.step.index();
        if seen & bit != 0 {
            return Err(refuse(
                raw.scenario,
                format!("bucket {:?} appears twice", bucket.step),
            ));
        }
        seen |= bit;
        bucket.check(raw.wall_time_ns)?;
    }
    let mechanism = raw.candidate.mechanism;
    let required = mechanism.required_steps(raw.scenario).ok_or_else(|| {
        refuse(
            raw.scenario,
            format!("mechanism {mechanism:?} has no such scenario"),
        )
    })?;
    let missing: Vec<&Step> = required
        .iter()
        .filter(|s| seen & (1u64 << s.index()) == 0)
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(refuse(
            raw.scenario,
            format!(
                "{mechanism:?} pays for {missing:?}, which have no bucket: the timer didn't measure them"
            ),
        ))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub struct Machine {
    /// the host's name, or the name given on the command line.
    pub name: Text,
    /// the CPU model string. null where the platform doesn't report one.
    #[serde(deserialize_with = "Option::deserialize")]
    pub cpu_model: Option<Text>,
    pub logical_cpus: u32,
    /// Rust's name for the operating system, such as `linux` or `macos`.
    pub os: Text,
    /// Rust's name for the CPU architecture, such as `x86_64` or `aarch64`.
    pub arch: Text,
}

/// the Nix a candidate ran against, with what distinguishes two runs of the same version: where it
/// ran, the settings that change what a build costs, and whether the daemon trusted the client.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NixImplementation {
    pub implementation: NixFlavor,
    /// the version the implementation reports, such as `2.95.4`.
    pub version: Text,
    pub environment: NixEnvironment,
    pub settings: NixSettings,
    pub client_trust: Trust,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum NixFlavor {
    Cppnix,
    Determinate,
    Lix,
}

/// where the Nix implementation ran, relative to the machine the record names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum NixEnvironment {
    /// directly on the machine's own operating system.
    Host,
    /// inside a virtual machine on that machine.
    VirtualMachine,
    /// inside a container on that machine.
    Container,
}

/// the settings that change what a build costs, as the implementation reported them for the run.
/// each is read rather than assumed: a run whose settings weren't read can't be told apart from
/// another, so the contract has no "unknown" value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NixSettings {
    pub sandbox: Setting<SandboxMode>,
    /// whether builds run in their own cgroups.
    pub use_cgroups: Setting<bool>,
    pub max_jobs: Setting<u32>,
    /// cores offered to each build. 0 is Nix's own value for all of them.
    pub cores: Setting<u32>,
}

/// a setting's value for a run, or the fact that the implementation has no such setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "state", content = "value", rename_all = "kebab-case")]
#[schemars(rename = "Setting_{T}")]
pub enum Setting<T> {
    Set(T),
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum SandboxMode {
    Enabled,
    Disabled,
    Relaxed,
}

/// the executor being measured.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Candidate {
    pub name: Identifier,
    /// the version line the candidate's tool reports.
    pub version: Text,
    pub mechanism: Mechanism,
}

impl Candidate {
    /// Cargo, as every Cargo row names it, at the version its `cargo --version` reports.
    pub fn cargo(version: Text) -> Self {
        Self {
            name: Identifier::new("cargo").expect("a literal identifier"),
            version,
            mechanism: Mechanism::Cargo,
        }
    }
}

/// which code took a measurement, and which run of its campaign it is. every record of a run
/// shares it, and its writer is given it once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunIdentity {
    pub commit: Commit,
    pub repetition: u32,
    /// what the measured checkout builds, for a run of the shikumi it builds. none for a run
    /// that measures no shikumi of a checkout's.
    pub built: Option<crate::identity::Built>,
    /// where a diagnostic run placed Shikumi's own directories. none for the layout Shikumi makes.
    pub placement: Option<crate::placement::Placement>,
}

/// a Git commit's full hash, 40 lowercase hex digits. it names the code a record measured with, so
/// records taken months apart still say what they compare.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Commit(String);

impl Commit {
    pub fn new(hash: impl Into<String>) -> Result<Self, ContractError> {
        let hash = hash.into();
        if hash.len() == 40
            && hash
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            Ok(Self(hash))
        } else {
            Err(ContractError::new(format!(
                "{hash:?} is not a commit: 40 lowercase hex digits"
            )))
        }
    }
}

impl TryFrom<String> for Commit {
    type Error = ContractError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<Commit> for String {
    fn from(value: Commit) -> Self {
        value.0
    }
}

impl fmt::Display for Commit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl JsonSchema for Commit {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "Commit".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> Schema {
        schemars::json_schema!({
            "type": "string",
            "pattern": "^[0-9a-f]{40}$",
            "description": "a Git commit's full hash in lowercase hex."
        })
    }
}

/// how a candidate runs a unit, which decides the steps it pays for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Mechanism {
    /// plain Cargo, in place, with its own target directory.
    Cargo,
    /// one derivation per unit, built by the daemon in its sandbox.
    DerivationPerUnit,
    /// the executor runs the compiler in a sandbox it owns and keeps its outputs in Shikumi's
    /// cache, addressed by content.
    OwnedSandbox,
    /// the store's own operations, which no executor changes: collection and registration.
    Store,
}

/// the steps every Rust build under either executor pays, a no-op's included. they're its action
/// index read, its plan, from the plan cache or from Cargo and rustc, the workspace's sources
/// scanned and each unit's derivation. a build that finds every unit by its reads, after no edit
/// or an edit to a file no unit read, needs no source sent, no hold and no new root, so it may
/// stop there. one whose guards don't all hold also connects, holds or roots, and those buckets
/// are then extra rather than missing.
const BACKEND_NO_OP: [Step; 4] = [
    Step::State,
    Step::Planning,
    Step::SourceScan,
    Step::DrvSynthesis,
];

/// after an edit to a file a unit read, a build of derivations connects, holds what it reads and
/// adds the changed source before its units run, since the daemon reads it from the store. it
/// roots the store paths it made through the store.
const BACKEND_DERIVATIONS: [Step; 11] = and(
    BACKEND_NO_OP,
    [
        Step::Connect,
        Step::Hold,
        Step::SourceAdd,
        Step::DrvWrite,
        Step::Build,
        Step::Readdress,
        Step::Rooting,
    ],
);

/// after such an edit the owned sandbox runs what changed. a unit's run is a compile or, for a
/// binary, a link, so neither is required on its own. the record's count of compiles and links
/// together holds that every crate built ran. what it made is the cache's, and it asks no daemon
/// but for a source a unit may list or a placed program names, so no step of the store's is
/// required.
const BACKEND_OWNED: [Step; 7] = and(
    BACKEND_NO_OP,
    [Step::ProcessStart, Step::SandboxSetup, Step::OutputAdd],
);

/// `first` followed by `then`, as one list of `N` steps.
const fn and<const A: usize, const B: usize, const N: usize>(
    first: [Step; A],
    then: [Step; B],
) -> [Step; N] {
    assert!(A + B == N, "a list of steps is as long as its two parts");
    let mut steps = [Step::State; N];
    let mut at = 0;
    while at < A {
        steps[at] = first[at];
        at += 1;
    }
    while at < N {
        steps[at] = then[at - A];
        at += 1;
    }
    steps
}

impl Mechanism {
    /// the steps the mechanism pays for in the scenario, each of which needs a bucket, `None`
    /// when the mechanism has no such scenario. it matches every pair, so a new mechanism or
    /// scenario doesn't build until it's placed here.
    pub(crate) fn required_steps(self, scenario: Scenario) -> Option<&'static [Step]> {
        use Kind as K;
        use Step::*;
        // the engine's: its action index read, its build's hold, and each unit's derivation.
        const DAEMON_DO_NOTHING: &[Step] = &[
            Connect,
            State,
            Hold,
            DrvSynthesis,
            DrvWrite,
            Build,
            Readdress,
            Rooting,
        ];
        // the engine's too: a unit's derivation names its action even when no daemon builds it. the
        // bench opens the store for every such build, and the fixture's plan names no tools, so its
        // program's closure is asked of the store. what the units made is the cache's, so nothing
        // is held or rooted there.
        const OWNED_DO_NOTHING: &[Step] = &[
            Connect,
            State,
            ValidityQuery,
            DrvSynthesis,
            ProcessStart,
            SandboxSetup,
            Compile,
            OutputAdd,
        ];
        let Some(change) = scenario.change() else {
            return match (self, scenario.kind()) {
                (Self::DerivationPerUnit, K::DoNothing(_)) => Some(DAEMON_DO_NOTHING),
                (Self::DerivationPerUnit, K::Substitution) => {
                    Some(&[ValidityQuery, Step::Substitution])
                }
                (Self::OwnedSandbox, K::DoNothing(_)) => Some(OWNED_DO_NOTHING),
                (Self::Store, K::Collection) => Some(&[GarbageCollection]),
                (Self::Store, K::Registration) => Some(&[SourceAdd]),
                (Self::Cargo | Self::DerivationPerUnit | Self::OwnedSandbox | Self::Store, _) => {
                    None
                }
            };
        };
        match (self, change) {
            (Self::Cargo, _) => Some(&[Compile]),
            (
                Self::DerivationPerUnit | Self::OwnedSandbox,
                Change::Nothing | Change::Edit(Edit::IdenticalOutput) | Change::SecondWorktree,
            ) => Some(&BACKEND_NO_OP),
            (Self::DerivationPerUnit, Change::Cold | Change::Edit(_)) => Some(&BACKEND_DERIVATIONS),
            (Self::OwnedSandbox, Change::Cold | Change::Edit(_)) => Some(&BACKEND_OWNED),
            (Self::Store, _) => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Transport {
    /// the worker protocol over the local daemon's unix socket.
    DaemonSocket,
    /// the Nix command-line tools.
    Cli,
    /// the worker protocol to `nix-daemon --stdio` over ssh.
    SshNg,
}

/// the CPU time a record counts over the build: the job's, which is its own cgroup's and the
/// daemon's together, so a build is charged for its work wherever it ran and for nothing else the
/// machine ran meanwhile. the whole machine's over the same window is in every record beside it,
/// so the load the build ran under shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "scope", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Cpu {
    /// Cargo's: also its process and every child it waited for.
    ProcessTree {
        process_tree: CpuTime,
        /// null where the job's cgroups can't be read, as inside a build sandbox.
        job: Option<CpuTime>,
        machine: CpuTime,
    },
    /// an executor's, or the store's own operations'.
    Job {
        /// null where the job's cgroups can't be read, as inside a build sandbox.
        job: Option<CpuTime>,
        machine: CpuTime,
    },
}

impl Cpu {
    /// the job's CPU time over the record's window, its cgroup's and the daemon's.
    pub fn job(&self) -> Option<CpuTime> {
        match *self {
            Self::ProcessTree { job, .. } | Self::Job { job, .. } => job,
        }
    }

    /// the whole machine's CPU time over the record's window.
    pub fn machine(&self) -> CpuTime {
        match *self {
            Self::ProcessTree { machine, .. } | Self::Job { machine, .. } => machine,
        }
    }

    /// what the rest of the machine ran over the record's window, in CPU nanoseconds: the
    /// machine's less the job's, so it leaves out the job's own cgroup and the daemon's, which
    /// the job is charged whole, its other clients' work included. none where the job's can't
    /// be read.
    pub fn outside_ns(&self) -> Option<u64> {
        let (machine, job) = (self.machine(), self.job()?);
        Some((machine.user_ns + machine.system_ns).saturating_sub(job.user_ns + job.system_ns))
    }
}

/// user and system CPU time, in nanoseconds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CpuTime {
    pub user_ns: u64,
    pub system_ns: u64,
}

impl CpuTime {
    /// the time spent between `earlier`, a reading of the same clock, and this one.
    pub fn since(self, earlier: Self) -> Self {
        Self {
            user_ns: self.user_ns.saturating_sub(earlier.user_ns),
            system_ns: self.system_ns.saturating_sub(earlier.system_ns),
        }
    }
}

/// what was built, with enough to regenerate it and a digest to prove the regeneration matches.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Fixture {
    RustWorkspace {
        seed: u64,
        parameters: RustWorkspaceParams,
        /// the digest of the generated tree before any scenario edit.
        digest: Sha256,
    },
    Overhead {
        shape: Shape,
        units: NonZeroU32,
        /// what every unit's builder does, which says how long its output is and how its bytes
        /// were made.
        action: overhead::Action,
        /// the digest of the unit graph's canonical JSON.
        digest: Sha256,
    },
    /// a commit of a real repository, which can't be regenerated: the record carries what a
    /// generated workspace's model would give, and `validate` checks its digests against the
    /// repository. docs/bench/fixtures.md says how a round salts it.
    Checkout {
        /// a name for the repository, given by whoever measured it, since its own needn't be
        /// public.
        label: Identifier,
        commit: Commit,
        /// the workspace's manifest, from the repository's root.
        manifest: Text,
        /// what the round's crate roots end with, so its sources and outputs are new to the store.
        salt: u64,
        /// the digest of the commit's tree with the salt applied, before any scenario edit.
        digest: Sha256,
        /// the packages the record's selection compiles, the registry's included.
        units: NonZeroU32,
        /// the longest chain of normal and build dependencies among them, in edges.
        depth: u32,
        /// the edits measured on it, in the order the scenarios name them, each at most once. a
        /// bar names every edit.
        edits: Vec<CheckoutEdit>,
    },
}

/// one edit of a checkout fixture, which a record can't regenerate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CheckoutEdit {
    pub edit: Edit,
    /// the file the edit rewrites, from the repository's root.
    pub path: Text,
    /// the digest of the file's contents after the edit, and after the edits ahead of it, before
    /// any salt.
    pub contents: Sha256,
    /// the packages a build after the edit compiles.
    pub rebuilt: u32,
}

/// the size of a fixture's unit graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GraphFacts {
    pub units: u32,
    pub depth: u32,
}

/// a fixture's model, for every rule a record checks against it: its graph, and for a Rust
/// workspace the workspace itself, which knows what each edit rebuilds.
#[derive(Debug)]
pub struct FixtureModel {
    pub graph: GraphFacts,
    edits: EditModel,
    /// the digest of the fixture's rendered bytes, rendered only when a record's is checked.
    digest: OnceLock<Sha256>,
    key: FixtureKey,
}

/// what the model knows of each edit.
#[derive(Debug)]
enum EditModel {
    /// a generated workspace, which knows what each of its edits rebuilds.
    Workspace(RustWorkspace),
    /// a checkout's count for each edit it names.
    Counted(Vec<(Edit, u32)>),
    /// a fixture no edit applies to.
    None,
}

impl FixtureModel {
    /// how many units a build after `edit` compiles, by the fixture.
    fn rebuilt_by(&self, edit: Edit) -> Option<u32> {
        match &self.edits {
            EditModel::Workspace(workspace) => Some(workspace.units_rebuilt_by(edit)),
            EditModel::Counted(counts) => counts
                .iter()
                .find(|(of, _)| *of == edit)
                .map(|(_, count)| *count),
            EditModel::None => None,
        }
    }

    /// the digest the fixture's seed and parameters regenerate. a checkout's only its repository
    /// regenerates.
    fn regenerated_digest(&self) -> Result<Sha256, ContractError> {
        let digest = match (&self.edits, &self.key) {
            (EditModel::Workspace(workspace), _) => {
                self.digest.get_or_init(|| workspace.render().digest())
            }
            (_, FixtureKey::Overhead(shape, units, action)) => self
                .digest
                .get_or_init(|| UnitGraph::generate(*shape, *units, *action).digest()),
            (EditModel::Counted(_) | EditModel::None, _) => {
                return Err(ContractError::new(
                    "a checkout's digest is regenerated from its repository, not its model",
                ));
            }
        };
        Ok(*digest)
    }
}

/// every fixture model this process has generated, by what its bytes depend on.
static MODELS: LazyLock<Mutex<HashMap<FixtureKey, Arc<FixtureModel>>>> =
    LazyLock::new(Mutex::default);

/// what identifies a fixture's bytes: everything but the digest a record claims for them.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum FixtureKey {
    RustWorkspace(u64, RustWorkspaceParams),
    Overhead(Shape, NonZeroU32, overhead::Action),
    /// a checkout's model is read from the record and generates nothing, so it isn't kept.
    Checkout,
}

impl Fixture {
    /// the fixture's model. a Rust workspace's depth depends on where the seed puts the large
    /// crate, so its model is generated, without rendering a file. generating it also checks the
    /// parameters' rules.
    pub fn model(&self) -> Result<Arc<FixtureModel>, ContractError> {
        match self {
            Self::Checkout {
                units,
                depth,
                edits,
                ..
            } => Ok(Arc::new(FixtureModel {
                graph: GraphFacts {
                    units: units.get(),
                    depth: *depth,
                },
                edits: EditModel::Counted(checkout_counts(*units, edits)?),
                digest: OnceLock::new(),
                key: FixtureKey::Checkout,
            })),
            Self::RustWorkspace {
                seed, parameters, ..
            } => cached(self.key(), |key| {
                let workspace = RustWorkspace::generate(*seed, parameters.clone())?;
                Ok(FixtureModel {
                    graph: GraphFacts {
                        units: parameters.unit_count(),
                        depth: workspace.graph_depth(),
                    },
                    edits: EditModel::Workspace(workspace),
                    digest: OnceLock::new(),
                    key,
                })
            }),
            Self::Overhead { shape, units, .. } => cached(self.key(), |key| {
                Ok(FixtureModel {
                    graph: GraphFacts {
                        units: units.get(),
                        depth: shape.depth(*units),
                    },
                    edits: EditModel::None,
                    digest: OnceLock::new(),
                    key,
                })
            }),
        }
    }

    /// the unit count and depth, from the fixture's model.
    pub fn graph(&self) -> Result<GraphFacts, ContractError> {
        Ok(self.model()?.graph)
    }

    fn key(&self) -> FixtureKey {
        match self {
            Self::RustWorkspace {
                seed, parameters, ..
            } => FixtureKey::RustWorkspace(*seed, parameters.clone()),
            Self::Overhead {
                shape,
                units,
                action,
                ..
            } => FixtureKey::Overhead(*shape, *units, *action),
            Self::Checkout { .. } => FixtureKey::Checkout,
        }
    }

    pub fn digest(&self) -> Sha256 {
        match self {
            Self::RustWorkspace { digest, .. }
            | Self::Overhead { digest, .. }
            | Self::Checkout { digest, .. } => *digest,
        }
    }
}

/// a generated fixture's model, made by `make` once per key and shared after. it's made outside
/// the lock, so a slow workspace doesn't hold up another fixture's record. two threads making the
/// same one at once keep the first.
fn cached(
    key: FixtureKey,
    make: impl FnOnce(FixtureKey) -> Result<FixtureModel, ContractError>,
) -> Result<Arc<FixtureModel>, ContractError> {
    if let Some(model) = MODELS
        .lock()
        .expect("no panic holds the fixture models")
        .get(&key)
    {
        return Ok(model.clone());
    }
    let model = Arc::new(make(key.clone())?);
    Ok(MODELS
        .lock()
        .expect("no panic holds the fixture models")
        .entry(key)
        .or_insert(model)
        .clone())
}

/// a checkout's count for each edit it names, the identical-output edit rebuilding nothing and the
/// others at least the package they edit. the edits come in [`Edit::ALL`]'s order, each at most
/// once. a bar names every one, and a record of a bar that measured fewer stays readable, since
/// its rows are compared on the edits both sides have.
fn checkout_counts(
    units: NonZeroU32,
    edits: &[CheckoutEdit],
) -> Result<Vec<(Edit, u32)>, ContractError> {
    let names = || {
        Edit::ALL
            .iter()
            .map(|edit| edit.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let place = |edit: Edit| Edit::ALL.iter().position(|of| *of == edit);
    if edits
        .windows(2)
        .any(|pair| place(pair[0].edit) >= place(pair[1].edit))
    {
        let given: Vec<&str> = edits.iter().map(|e| e.edit.as_str()).collect();
        return Err(ContractError::new(format!(
            "a checkout fixture names each edit at most once, in the order {}; this one names {}",
            names(),
            given.join(", ")
        )));
    }
    let mut counts = Vec::with_capacity(edits.len());
    for edit in edits {
        let fits = match edit.edit {
            Edit::IdenticalOutput => edit.rebuilt == 0,
            Edit::OneFunction | Edit::PublicSignature | Edit::PublicItem => {
                (1..=units.get()).contains(&edit.rebuilt)
            }
        };
        if !fits {
            return Err(ContractError::new(format!(
                "the {} edit rebuilds {} of {units} packages, which it can't",
                edit.edit, edit.rebuilt
            )));
        }
        counts.push((edit.edit, edit.rebuilt));
    }
    Ok(counts)
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "kebab-case")]
pub enum Scenario {
    /// a build from an empty target directory, or of units none of which are in the store.
    Cold,
    /// a build straight after a successful one, with nothing changed.
    NoOp,
    /// a build after one private function's body changed.
    OneFunctionEdit,
    /// a build after a public signature changed in a crate many others depend on.
    PublicSignatureEdit,
    /// a build after a public function was added to a crate many others depend on, which
    /// changes its interface and nothing it already instantiates.
    PublicItemEdit,
    /// a build after an edit to a file in a crate's directory that rustc never reads, the hub's
    /// in a generated workspace, so nothing has to compile again: whatever an executor rebuilds
    /// of that crate gives byte-identical output, and everything downstream has to be skipped.
    IdenticalOutputEdit,
    /// after the edits above, a build after a private function is added to the leaf's edited
    /// file, straight after a build after another was, with no pause between: whatever the
    /// second waits for of the first's owner is in its wall.
    BackToBackLeafEdit,
    /// the same for a public function added to the hub's edited file, twice, back to back.
    BackToBackHubEdit,
    /// in a copy of the round's fixture of its own, a build after a private function is added
    /// to the leaf's edited file, straight after the copy's cold build: whatever it waits for of
    /// the cold build's owner, which still has every output and session to land, is in its wall.
    EditAfterCold,
    /// in a copy of its own, a build with nothing changed, straight after the copy's cold build,
    /// while that build's owner hasn't rooted what it made.
    NoOpAfterCold,
    /// in a copy of its own, the third build of a cold build, an edit's build straight after it
    /// and this one straight after that, each after a private function added to the leaf's
    /// edited file: it starts while the cold build's owner still copies.
    EditBesideOwnerCopy,
    /// a cold build of a second Git worktree of a copy of its own, once the first worktree's
    /// cold build and its owner are done: what the user's index has from the first worktree,
    /// before anything is published.
    SecondWorktreeCold,
    /// in a copy of its own, on a memory filesystem of its own, a build after a public
    /// signature changed, which starts with less free there than the reserve: the runs and their
    /// outputs go to disk, and the copy's sessions rest in its cache as every build's do.
    PublicSignatureShortMemory,
    /// in a copy of its own, a cold build with the machine held near the reserve by a load the
    /// bench holds across it, so the build's own growth sends its later runs to disk. it runs
    /// only when it's asked for by name.
    ColdNearReserve,
    /// in a copy of its own, once the copy's cold build and its owner are done, a build after a
    /// public signature changed, with the machine held near the reserve by a load the bench holds
    /// across it: an edit build under real memory pressure. it runs only when it's asked for by
    /// name.
    PublicSignatureNearReserve,
    /// a wide graph of do-nothing units, every one built: the fixed cost an executor adds per unit.
    UnitOverhead,
    /// a chain of do-nothing units, every one built in turn: the latency an executor adds per
    /// level of depth.
    LatencyFloor,
    /// a fan-in graph of do-nothing units, each reaching every earlier unit and declaring them all
    /// as its inputs, as a crate does the libraries it reaches, every one built: what an executor
    /// adds per unit as its reach grows.
    ReachOverhead,
    /// fetching every unit's sources and outputs, through their root manifest, from a local
    /// binary cache into a store that has none of them.
    Substitution,
    /// collecting garbage in a store where rooted manifests keep some unit paths and the rest
    /// are unrooted.
    GarbageCollection,
    /// the same store as garbage collection, freed by one candidate-scoped delete instead: the
    /// daemon is named the unrooted unit paths, the dropped generations' manifests and some unit
    /// paths that are still rooted, and deletes only what it's named and nothing roots.
    CandidateDeletion,
    /// adding a batch of new content-addressed paths to the store.
    PathRegistration,
}

/// what kind of measurement a scenario is, decided once per scenario.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// a build of the Rust fixture: cold, or after an edit.
    RustBuild(Option<Edit>),
    /// a build of the Rust fixture with nothing changed.
    RustNoOp,
    /// a build of the round's own copy after an item is added where `edit` edits, straight after
    /// a build after another was.
    BackToBack(Edit),
    /// a build of a copy of the round's fixture of its own, in the shape given.
    OwnCopy(OwnShape),
    /// every unit of a do-nothing graph of this shape, built.
    DoNothing(Shape),
    Substitution,
    Collection,
    Registration,
}

/// what a row in a copy of its own does with its copy, the copy's cold build first in each.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnShape {
    /// the cold build, then at once a build after an item is added where each of `items` edits,
    /// none waiting for an owner, then the timed build after an item where `timed` edits, or with
    /// nothing changed.
    AfterCold {
        items: &'static [Edit],
        timed: Option<Edit>,
    },
    /// the cold build and its owner done, a cold build of a second worktree of the copy.
    SecondWorktree,
    /// the cold build and its owner done, on a memory filesystem of the row's own, a build after
    /// the edit, which starts under the reserve.
    ShortMemory(Edit),
    /// with the machine held near the reserve, the copy's cold build itself, timed, or, given an
    /// edit, the cold build and its owner done, a build after the edit.
    NearReserve(Option<Edit>),
}

/// what a Rust row's timed build follows, which decides what it has to build and send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Change {
    /// nothing built before it.
    Cold,
    /// a build of the same state.
    Nothing,
    Edit(Edit),
    /// a build of the same commit in another worktree, whose outputs the user's index has.
    SecondWorktree,
}

impl Scenario {
    /// the scenario's name, as a record writes it, which is also how the bar names its files.
    pub fn name(self) -> String {
        serde_json::to_value(self)
            .ok()
            .and_then(|value| value.as_str().map(str::to_owned))
            .expect("a scenario serializes as its name")
    }

    /// the scenario a build of every unit of a do-nothing graph of `shape` measures.
    pub fn do_nothing(shape: Shape) -> Self {
        match shape {
            Shape::Wide => Self::UnitOverhead,
            Shape::Chain => Self::LatencyFloor,
            Shape::FanIn => Self::ReachOverhead,
        }
    }

    fn kind(self) -> Kind {
        match self {
            Self::Cold => Kind::RustBuild(None),
            Self::NoOp => Kind::RustNoOp,
            Self::OneFunctionEdit => Kind::RustBuild(Some(Edit::OneFunction)),
            Self::PublicSignatureEdit => Kind::RustBuild(Some(Edit::PublicSignature)),
            Self::PublicItemEdit => Kind::RustBuild(Some(Edit::PublicItem)),
            Self::IdenticalOutputEdit => Kind::RustBuild(Some(Edit::IdenticalOutput)),
            Self::BackToBackLeafEdit => Kind::BackToBack(Edit::OneFunction),
            Self::BackToBackHubEdit => Kind::BackToBack(Edit::PublicItem),
            Self::EditAfterCold => Kind::OwnCopy(OwnShape::AfterCold {
                items: &[],
                timed: Some(Edit::OneFunction),
            }),
            Self::NoOpAfterCold => Kind::OwnCopy(OwnShape::AfterCold {
                items: &[],
                timed: None,
            }),
            Self::EditBesideOwnerCopy => Kind::OwnCopy(OwnShape::AfterCold {
                items: &[Edit::OneFunction],
                timed: Some(Edit::OneFunction),
            }),
            Self::SecondWorktreeCold => Kind::OwnCopy(OwnShape::SecondWorktree),
            Self::PublicSignatureShortMemory => {
                Kind::OwnCopy(OwnShape::ShortMemory(Edit::PublicSignature))
            }
            Self::ColdNearReserve => Kind::OwnCopy(OwnShape::NearReserve(None)),
            Self::PublicSignatureNearReserve => {
                Kind::OwnCopy(OwnShape::NearReserve(Some(Edit::PublicSignature)))
            }
            Self::UnitOverhead | Self::LatencyFloor | Self::ReachOverhead => Kind::DoNothing(
                Shape::ALL
                    .iter()
                    .copied()
                    .find(|&shape| Self::do_nothing(shape) == self)
                    .expect("each do-nothing scenario is one shape's"),
            ),
            Self::Substitution => Kind::Substitution,
            Self::GarbageCollection | Self::CandidateDeletion => Kind::Collection,
            Self::PathRegistration => Kind::Registration,
        }
    }

    /// the source change the scenario applies before it builds, if any.
    pub fn edit(self) -> Option<Edit> {
        match self.kind() {
            Kind::RustBuild(edit) => edit,
            _ => None,
        }
    }

    /// whether the row is built back to back or in a copy of its own, so its timed build may start
    /// beside an owner an untimed one left. a cold row near the reserve has no build before it.
    pub fn led(self) -> bool {
        self.back_to_back().is_some() || self.own_copy().is_some()
    }

    /// the edit whose file the scenario adds an item to twice in the round's own copy, timing
    /// the second build straight after the first, if it's one of those.
    pub fn back_to_back(self) -> Option<Edit> {
        match self.kind() {
            Kind::BackToBack(edit) => Some(edit),
            _ => None,
        }
    }

    /// what the scenario does with a copy of the round's fixture of its own, with a state of its
    /// own, if it builds one.
    pub fn own_copy(self) -> Option<OwnShape> {
        match self.kind() {
            Kind::OwnCopy(shape) => Some(shape),
            _ => None,
        }
    }

    /// whether the scenario's timed build runs with the machine held near the reserve.
    pub fn near_reserve(self) -> bool {
        matches!(self.own_copy(), Some(OwnShape::NearReserve(_)))
    }

    /// the edit a short-memory scenario's timed build follows, if it's one.
    pub fn short_memory(self) -> Option<Edit> {
        match self.own_copy() {
            Some(OwnShape::ShortMemory(edit)) => Some(edit),
            _ => None,
        }
    }

    /// whether the scenario's timed build starts from nothing built, so every unit it runs is one
    /// it has to.
    pub fn from_nothing(self) -> bool {
        matches!(self.change(), Some(Change::Cold))
    }

    /// what the scenario's timed build follows, for a build of the Rust fixture.
    fn change(self) -> Option<Change> {
        match self.kind() {
            Kind::RustBuild(None) | Kind::OwnCopy(OwnShape::NearReserve(None)) => {
                Some(Change::Cold)
            }
            Kind::RustNoOp | Kind::OwnCopy(OwnShape::AfterCold { timed: None, .. }) => {
                Some(Change::Nothing)
            }
            Kind::RustBuild(Some(edit))
            | Kind::BackToBack(edit)
            | Kind::OwnCopy(
                OwnShape::AfterCold {
                    timed: Some(edit), ..
                }
                | OwnShape::ShortMemory(edit)
                | OwnShape::NearReserve(Some(edit)),
            ) => Some(Change::Edit(edit)),
            Kind::OwnCopy(OwnShape::SecondWorktree) => Some(Change::SecondWorktree),
            Kind::DoNothing(_) | Kind::Substitution | Kind::Collection | Kind::Registration => None,
        }
    }

    /// the row a row in a copy of its own is held beside. it's the same build with nothing of an
    /// earlier build's still at work, or with the store and memory as the bar's rows have them.
    pub fn control(self) -> Option<Self> {
        match self {
            Self::EditAfterCold | Self::EditBesideOwnerCopy => Some(Self::OneFunctionEdit),
            Self::NoOpAfterCold => Some(Self::NoOp),
            Self::SecondWorktreeCold | Self::ColdNearReserve => Some(Self::Cold),
            Self::PublicSignatureShortMemory | Self::PublicSignatureNearReserve => {
                Some(Self::PublicSignatureEdit)
            }
            Self::Cold
            | Self::NoOp
            | Self::OneFunctionEdit
            | Self::PublicSignatureEdit
            | Self::PublicItemEdit
            | Self::IdenticalOutputEdit
            | Self::BackToBackLeafEdit
            | Self::BackToBackHubEdit
            | Self::UnitOverhead
            | Self::LatencyFloor
            | Self::ReachOverhead
            | Self::Substitution
            | Self::GarbageCollection
            | Self::CandidateDeletion
            | Self::PathRegistration => None,
        }
    }

    /// whether the scenario's timed build has nothing changed since the build before it, so it
    /// sends no source.
    fn changes_nothing(self) -> bool {
        self.change() == Some(Change::Nothing)
    }

    /// whether the scenario runs rustc, and so has to say whether its units were incremental.
    pub(crate) fn compiles(self) -> bool {
        self.change().is_some()
    }

    /// whether every output an executor builds in this scenario is new, so a build of derivations
    /// has to send output bytes. `Some(false)` when nothing new can be produced, so it has to send
    /// none.
    fn new_outputs(self) -> Option<bool> {
        match (self.change(), self.kind()) {
            (
                Some(
                    Change::Nothing | Change::Edit(Edit::IdenticalOutput) | Change::SecondWorktree,
                ),
                _,
            ) => Some(false),
            (Some(Change::Cold | Change::Edit(_)), _) | (None, Kind::DoNothing(_)) => Some(true),
            (None, _) => None,
        }
    }

    /// whether the scenario can be run on the fixture.
    fn fits(self, fixture: &Fixture) -> Result<(), ContractError> {
        let fits = match (self.change(), self.kind(), fixture) {
            (Some(_), _, Fixture::RustWorkspace { .. })
            | (None, Kind::Substitution, Fixture::RustWorkspace { .. }) => true,
            (
                Some(Change::Cold | Change::Nothing | Change::SecondWorktree),
                _,
                Fixture::Checkout { .. },
            ) => true,
            (Some(Change::Edit(wanted)), _, Fixture::Checkout { edits, .. }) => {
                edits.iter().any(|edit| edit.edit == wanted)
            }
            (None, Kind::DoNothing(wanted), Fixture::Overhead { shape, .. }) => *shape == wanted,
            (None, Kind::Collection | Kind::Registration, Fixture::Overhead { shape, .. }) => {
                *shape == Shape::Wide
            }
            _ => false,
        };
        if fits {
            Ok(())
        } else {
            Err(refuse(self, "it can't run on this fixture"))
        }
    }

    /// how many units a build in this scenario must compile by `mechanism`, by the fixture's
    /// model, `None` when the scenario isn't a build. a second worktree's cold build is Cargo's
    /// whole fixture, since its target directory is the worktree's, and an executor's nothing,
    /// since every unit's output is the user's from the first worktree's build.
    pub fn expected_built(self, model: &FixtureModel, mechanism: Mechanism) -> Option<u32> {
        match (self.change(), self.kind()) {
            (Some(Change::Cold), _) | (None, Kind::DoNothing(_)) => Some(model.graph.units),
            (Some(Change::SecondWorktree), _) => match mechanism {
                Mechanism::Cargo => Some(model.graph.units),
                Mechanism::DerivationPerUnit | Mechanism::OwnedSandbox | Mechanism::Store => {
                    Some(0)
                }
            },
            (Some(Change::Nothing), _) => Some(0),
            (Some(Change::Edit(edit)), _) => model.rebuilt_by(edit),
            (None, _) => None,
        }
    }
}

/// a poll of a task on the build's runtime that held its worker past the late bound unless its
/// worker's wait for a CPU brings it under, as [`shikumi_trace::held`] finds them in its trace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub struct HeldPoll {
    /// where the polled task was spawned. null where the trace couldn't name it.
    #[serde(deserialize_with = "Option::deserialize")]
    pub site: Option<shikumi_trace::WakeSite>,
    /// when the poll began, in nanoseconds after the build's trace started.
    pub at_ns: u64,
    /// how long the poll held its worker, in nanoseconds.
    pub held_ns: u64,
    /// how long its worker waited for a CPU across it, as the readings either side of it bound
    /// it. null where its worker had no reading before it, and absent from a record written
    /// before polls said, whose polls are judged whole.
    #[serde(default)]
    pub cpu_wait: Option<shikumi_trace::CpuWait>,
    /// the most its worker may have been waiting for a CPU as the trace ended, where the poll was
    /// still under way then. null for one that had ended, and absent from a record written before
    /// polls said.
    #[serde(default)]
    pub unfinished_wait_ns: Option<std::num::NonZeroU64>,
}

impl HeldPoll {
    pub fn of(held: &shikumi_trace::HeldLine<'_>) -> Self {
        Self {
            site: held.line.site().cloned(),
            at_ns: held.line.began_ns(),
            held_ns: held.line.ended_ns() - held.line.began_ns(),
            cpu_wait: held.cpu_wait,
            unfinished_wait_ns: held.line.unfinished_wait_ns(),
        }
    }

    /// whether it's past the bound for sure, by the trace's rule. none for a poll its wait for a
    /// CPU brings under, which no record written since held lines carried that wait lists.
    pub fn holding(&self) -> Option<shikumi_trace::Holding> {
        shikumi_trace::holding(self.held_ns, self.cpu_wait, self.unfinished_wait_ns)
    }

    /// whether it fails its build's row, by the trace's rule.
    pub fn fails(&self) -> bool {
        self.holding().is_none_or(shikumi_trace::Holding::fails)
    }
}

/// a step of a build's trace that started, or asked, more than the late bound after its
/// recorded reasons allow, by how much, and how much of that its worker spent waiting for a CPU.
/// [`LateStep::is_late`] judges it by the trace's late rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub struct LateStep {
    /// a step of a record before 17.0 can be one the trace no longer has.
    pub step: crate::retired::RecordedStep,
    /// the unit the step was for. null for a step of the whole build.
    #[serde(deserialize_with = "Option::deserialize")]
    pub unit: Option<Text>,
    pub what: shikumi_trace::Lateness,
    /// how long after its reasons allowed it started, or asked, in nanoseconds.
    pub by_ns: u64,
    /// the least of the step's worker's time runnable and waiting for a CPU across that stretch
    /// that its readings either side allow, which the late rule takes off, in nanoseconds. null
    /// where its trace read no counters at both its ends, and absent from a record written
    /// before steps said, whose steps are judged whole.
    #[serde(default)]
    pub cpu_wait_ns: Option<u64>,
}

/// one kind of time on a build's critical path, as [`shikumi_trace::critical`] sums it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Stretch {
    /// a kind of a record before 17.0 can be one the trace no longer has.
    pub on: crate::retired::OnPath,
    /// the time spent on it along the path, in nanoseconds.
    pub ns: u64,
}

impl Stretch {
    /// the critical path of a build whose trace has `spans`, `units`' lines and `waits`, which
    /// started `before_ns` into the build's `wall_ns`, with its end's moments where the harness
    /// timed them, `tail`.
    pub fn path(
        spans: &[shikumi_trace::Span],
        units: &[shikumi_trace::UnitLine],
        waits: &[shikumi_trace::WaitLine],
        (before_ns, wall_ns): (u64, u64),
        tail: shikumi_trace::Tail,
    ) -> Vec<Self> {
        shikumi_trace::critical(spans, units, waits, before_ns, wall_ns, tail)
            .into_iter()
            .map(|(on, ns)| Self { on: on.into(), ns })
            .collect()
    }
}

impl LateStep {
    pub fn of(late: &shikumi_trace::Late) -> Self {
        Self {
            step: late.step.into(),
            unit: late.unit.clone(),
            what: late.what,
            by_ns: late.past_ns(),
            cpu_wait_ns: late.cpu_wait_ns(),
        }
    }

    /// whether the step is late by the trace's rule, [`shikumi_trace::is_late`].
    pub fn is_late(&self) -> bool {
        shikumi_trace::is_late(self.by_ns, self.cpu_wait_ns)
    }
}

/// the check a timed build has to pass: it did the work its row claims, and no more or less.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_variant_properties)]
pub enum Outcome {
    Build {
        /// units whose compiler or builder ran.
        built: u32,
        /// units found up to date without running anything.
        skipped: u32,
        /// units the fixture's model says the scenario has to build.
        expected_built: u32,
        /// NAR bytes of unit sources sent to the store.
        source_bytes_sent: u64,
        /// NAR bytes of unit outputs sent to the store, by re-addressing or adding them.
        output_bytes_sent: u64,
        /// what every unit's output after the build is held to.
        identity: Identity,
        /// what an executor's incremental units started from. null when its units compile
        /// without incremental state, and for Cargo, whose session is its own target directory.
        #[serde(deserialize_with = "Option::deserialize")]
        warm: Option<Warm>,
        /// every step of the build's trace that started, or asked for a resource, more than the
        /// late bound after its recorded reasons allow, as [`shikumi_trace::past_bound`] finds
        /// them. one still late once its worker's wait for a CPU is taken off, by
        /// [`LateStep::is_late`], waited for something the build didn't say, which fails the
        /// build's row whatever its wall time. null for a build that keeps no trace, as Cargo's,
        /// and absent from a record taken before traces were checked, which a later campaign
        /// still reads as its baseline.
        #[serde(default)]
        late: Option<Vec<LateStep>>,
        /// every poll of a task on the build's runtime that held its worker past the late bound,
        /// as [`shikumi_trace::held`] finds them: a step queued behind that worker could wait the
        /// poll out, so any that [`HeldPoll::fails`] says fails the build's row as a late step
        /// does. null for a build that keeps no trace, as Cargo's, and absent from a record taken
        /// before traces named them.
        // the one field a writer leaves out: a record of a version from before it writes back as
        // it was read, which the record tests hold.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("default" = null))]
        held: Option<Vec<HeldPoll>>,
        /// the build's critical path, summed by what it was spent on, in the order of what it was
        /// spent on: the compiler's, the linker's and the build scripts' own time on it is the
        /// floor its wall time is held to. null for a build that keeps no trace, as Cargo's, and
        /// absent as `late` can be.
        #[serde(default)]
        critical_path: Option<Vec<Stretch>>,
        /// how long the harness waited, once the build's command had returned and outside its
        /// wall time, for the worktree's ingest owner to add what the build handed it, so no add
        /// overlaps the next measurement. it's reported beside the wall time, never in it. null
        /// for a build no owner follows, as Cargo's and a derivation's, and absent as `late` can
        /// be.
        #[serde(default)]
        owner_wait_ns: Option<u64>,
        /// the version of the build's trace the bench read the record from, which says what its
        /// trace's lines meant, such as whose line counted the sessions' reuse. null for a build
        /// that keeps no trace, as Cargo's: a record has this exactly when it has `late`.
        #[serde(deserialize_with = "Option::deserialize")]
        trace_version: Option<crate::traces::ReadVersion>,
    },
    Substitution {
        /// paths the store held after the substitution, out of those it was asked for.
        substituted: u32,
        expected: u32,
        /// NAR bytes received from the cache.
        bytes_received: u64,
    },
    Collection {
        /// rooted paths still valid after the collection.
        kept: u32,
        expected_kept: u32,
        /// unrooted unit paths no longer valid after the collection.
        deleted: u32,
        expected_deleted: u32,
        /// for a candidate deletion, the rooted paths it was named as candidates that are still
        /// valid after it, which is every one of them: a still-rooted candidate is skipped, not
        /// an error. its `deleted` and `expected_deleted` count the unrooted unit paths it was
        /// named. null for a full collection, which names nothing.
        #[serde(deserialize_with = "Option::deserialize")]
        kept_named: Option<u32>,
    },
    Registration {
        /// paths valid after the add, out of those sent.
        registered: u32,
        expected: u32,
    },
}

/// the warm state an incremental build's units carried in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Warm {
    /// built units that started from a session of an earlier build.
    pub seeded: u32,
    /// units whose output after the build a run that started from an earlier session made, in
    /// this build or an earlier one whose output it kept. a build that runs nothing after a seeded
    /// one still ends with that one's outputs, so it counts them too.
    pub seeded_outputs: u32,
    /// object work products in the sessions the built units finalized.
    pub work_products: u32,
    /// how many of those rustc took from the seeded session instead of rebuilding.
    pub reused: u32,
}

/// what a build's outputs are held to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Identity {
    /// a digest of what the build gave, over each action's path with its output's for a Rust build
    /// and each unit's name with its output's NAR hash for an overhead fixture's, beside the digest
    /// a build of the same fixture state from an empty start gave, which it has to equal.
    Compared {
        outputs: Sha256,
        reference: Sha256,
        /// which of the build's actions the digests hold, every one or fewer: null only in a
        /// record before 17.2.
        #[serde(default)]
        coverage: Option<Coverage>,
    },
    /// some built units started from an earlier build's session, so their outputs are asserted
    /// and differ from an empty start's by design: there's nothing they have to equal.
    Seeded,
    /// no other candidate produces these outputs, as with Cargo's.
    Unreferenced,
}

/// how much of a build's actions its outputs digest held to the reference's. the digests leave
/// out each derivation both builds' state databases mark as giving different bytes from one
/// build to the next, and everything built on one, which the two builds give different
/// derivations of. every other action both ran is compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Coverage {
    /// the actions the digests hold.
    pub compared: u32,
    /// every action in the build's index, those an earlier build of its copy ran included.
    pub actions: u32,
    /// the derivations both state databases mark.
    pub marked: u32,
}

impl Coverage {
    /// digests that hold all of a build's `actions`, none of them marked.
    pub fn whole(actions: usize) -> Self {
        let actions = u32::try_from(actions).unwrap_or(u32::MAX);
        Self {
            compared: actions,
            actions,
            marked: 0,
        }
    }
}

impl Outcome {
    fn check(&self, raw: &RawRecord, model: &FixtureModel) -> Result<(), ContractError> {
        let scenario = raw.scenario;
        let fail = |detail: String| Err(refuse(scenario, detail));
        let units = model.graph.units;
        match self {
            Self::Build {
                built,
                skipped,
                expected_built,
                source_bytes_sent,
                output_bytes_sent,
                identity,
                warm,
                // a late step fails its row, not the record. the build did what it claims, and its
                // critical path is what its trace says.
                late,
                held: _,
                critical_path: _,
                owner_wait_ns: _,
                trace_version,
            } => {
                if late.is_some() != trace_version.is_some() {
                    return fail(format!(
                        "it reads {} trace's late steps but names {} trace version",
                        if late.is_some() { "its" } else { "no" },
                        if trace_version.is_some() { "its" } else { "no" },
                    ));
                }
                let Some(expected) = scenario.expected_built(model, raw.candidate.mechanism) else {
                    return fail("its outcome is of another kind".to_owned());
                };
                if *expected_built != expected {
                    return fail(format!(
                        "it expects {expected_built} units built where the fixture's model gives {expected}"
                    ));
                }
                if built != expected_built {
                    return fail(format!("{built} units built, {expected_built} expected"));
                }
                if built + skipped != units {
                    return fail(format!(
                        "{built} built and {skipped} skipped don't make the fixture's {units} units"
                    ));
                }
                if let Identity::Compared {
                    outputs, reference, ..
                } = identity
                    && outputs != reference
                {
                    return fail(format!(
                        "its outputs digest {outputs} differs from the reference {reference}"
                    ));
                }
                let mechanism = raw.candidate.mechanism;
                let executor = mechanism != Mechanism::Cargo;
                // what a build sends says what it built. a no-op and a cutoff move no output bytes,
                // and a derivation per unit whose every output is new and sent none found them in
                // the store, a warm store standing in for a cold one. the owned sandbox keeps what
                // it makes in Shikumi's cache, and Cargo in its target directory, so neither sends
                // any for new outputs.
                match scenario.new_outputs() {
                    Some(false) if *output_bytes_sent != 0 => {
                        return fail(format!(
                            "{output_bytes_sent} output bytes sent where nothing new can be produced"
                        ));
                    }
                    Some(true)
                        if mechanism == Mechanism::DerivationPerUnit && *output_bytes_sent == 0 =>
                    {
                        return fail(
                            "no output bytes sent where every built output is new".to_owned(),
                        );
                    }
                    _ => {}
                }
                if scenario.changes_nothing() && *source_bytes_sent != 0 {
                    return fail(format!(
                        "{source_bytes_sent} source bytes sent with nothing changed"
                    ));
                }
                if !executor {
                    return match (warm, identity) {
                        (Some(_), _) => fail(
                            "Cargo's session is its target directory, not warm state".to_owned(),
                        ),
                        (None, Identity::Unreferenced) => Ok(()),
                        (None, _) => fail(
                            "Cargo's outputs have no reference, so they're unreferenced".to_owned(),
                        ),
                    };
                }
                // an executor's incremental units say what they started from, and only they do.
                if warm.is_some() != (raw.incremental == Some(true)) {
                    return fail(
                        "it has warm state exactly when its units are incremental".to_owned(),
                    );
                }
                // an executor's outputs are held to a build from an empty start unless a unit was
                // seeded, which is the one reason they can't be. a skipped check isn't a reason.
                if let Some(warm) = warm
                    && warm.seeded_outputs < warm.seeded
                {
                    return fail(format!(
                        "{} units were seeded, but only {} of its outputs say so",
                        warm.seeded, warm.seeded_outputs
                    ));
                }
                let seeded = warm.is_some_and(|warm| warm.seeded_outputs > 0);
                match (seeded, identity) {
                    (true, Identity::Seeded) | (false, Identity::Compared { .. }) => {}
                    (true, _) => {
                        return fail(
                            "its outputs came from seeded units, so its identity says so rather \
                             than compare"
                                .to_owned(),
                        );
                    }
                    (false, _) => {
                        return fail(
                            "no unit was seeded, so its outputs are compared with a reference"
                                .to_owned(),
                        );
                    }
                }
                // a build that has to add sources sends some. that's a build of derivations from
                // cold, or after an edit to a file a unit read, never one whose every unit its
                // reads found.
                let adds_sources = mechanism
                    .required_steps(scenario)
                    .is_some_and(|steps| steps.contains(&Step::SourceAdd));
                if adds_sources
                    && matches!(scenario.kind(), Kind::RustBuild(_))
                    && *source_bytes_sent == 0
                {
                    return fail("no source bytes sent for a changed source".to_owned());
                }
                check_runs(raw, *built)
            }
            Self::Substitution {
                substituted,
                expected,
                ..
            } if scenario == Scenario::Substitution => {
                if substituted == expected && *expected > 0 {
                    Ok(())
                } else {
                    fail(format!("{substituted} of {expected} paths substituted"))
                }
            }
            Self::Collection {
                kept,
                expected_kept,
                deleted,
                expected_deleted,
                kept_named,
            } if scenario.kind() == Kind::Collection => {
                if kept != expected_kept || deleted != expected_deleted {
                    return fail(format!(
                        "{kept} of {expected_kept} rooted paths kept and {deleted} of \
                         {expected_deleted} unrooted ones deleted"
                    ));
                }
                match (scenario, kept_named) {
                    (Scenario::GarbageCollection, None) => Ok(()),
                    (Scenario::GarbageCollection, Some(_)) => {
                        fail("a full collection names no candidates, so it keeps none".to_owned())
                    }
                    (_, None) => fail(
                        "it claims a candidate deletion without kept_named, so nothing shows a \
                         still-rooted candidate was named and skipped"
                            .to_owned(),
                    ),
                    (_, Some(named)) if named > kept => fail(format!(
                        "{named} named candidates kept, more than the {kept} rooted paths kept"
                    )),
                    (_, Some(_)) => Ok(()),
                }
            }
            Self::Registration {
                registered,
                expected,
            } if scenario == Scenario::PathRegistration => {
                if registered == expected && *expected > 0 {
                    Ok(())
                } else {
                    fail(format!("{registered} of {expected} paths registered"))
                }
            }
            _ => fail("its outcome is of another kind".to_owned()),
        }
    }
}

/// each unit an executor built ran its own step. a derivation per unit is one build request per
/// unit, and the owned sandbox compiles each unit once.
fn check_runs(raw: &RawRecord, built: u32) -> Result<(), ContractError> {
    let count = |step: Step| {
        raw.buckets
            .iter()
            .find(|b| b.step == step.into())
            .map_or(0, |b| b.count)
    };
    let mechanism = raw.candidate.mechanism;
    let (steps, runs): (&str, u32) = match mechanism {
        Mechanism::DerivationPerUnit => ("Build", count(Step::Build)),
        Mechanism::OwnedSandbox => ("Compile and Link", count(Step::Compile) + count(Step::Link)),
        Mechanism::Cargo | Mechanism::Store => return Ok(()),
    };
    // an overhead unit is one run. a Rust workspace's unit is a crate, which the backend builds
    // as several units, a library's metadata and codegen, its test harness, a binary's link, so
    // a crate built is at least one run and a build with none built ran nothing.
    let (fits, what) = match raw.scenario.kind() {
        Kind::DoNothing(_) => (runs == built, "units"),
        _ => (runs >= built && (built == 0) == (runs == 0), "crates"),
    };
    if fits {
        Ok(())
    } else {
        Err(refuse(
            raw.scenario,
            format!("{mechanism:?} ran {steps} {runs} times for {built} {what} built"),
        ))
    }
}

/// what a mechanism's records say about where they ran. Cargo's name no build slots, Nix or
/// transport, count a process tree's CPU and say whether incremental was on. an executor's name
/// all three, count the job's CPU, and say whether its units were incremental exactly when it
/// compiles.
fn check_context(raw: &RawRecord) -> Result<(), ContractError> {
    let mechanism = raw.candidate.mechanism;
    let fail = |detail: &str| {
        Err(refuse(
            raw.scenario,
            format!("a {mechanism:?} record {detail}"),
        ))
    };
    match mechanism {
        Mechanism::Cargo => {
            if raw.slots.is_some() {
                return fail("names build slots, which Cargo has none of");
            }
            if raw.nix.is_some() || raw.transport.is_some() {
                return fail("names a Nix or a transport, which Cargo has none of");
            }
            if raw.incremental.is_none() || !matches!(raw.cpu, Cpu::ProcessTree { .. }) {
                return fail("must say whether incremental was on and count its process tree");
            }
        }
        Mechanism::DerivationPerUnit | Mechanism::OwnedSandbox => {
            if raw.slots.is_none() {
                return fail("must say how many units it let run at once");
            }
            if raw.nix.is_none() || raw.transport.is_none() {
                return fail("must name the Nix and the transport it ran against");
            }
            if !matches!(raw.cpu, Cpu::Job { .. }) {
                return fail("must count the job's CPU, its cgroup's and the daemon's");
            }
            if raw.incremental.is_some() != raw.scenario.compiles() {
                return fail("says whether its units are incremental exactly when it compiles");
            }
        }
        Mechanism::Store => {
            if raw.slots.is_some() {
                return fail("names build slots, which the store's own operations have none of");
            }
            if raw.nix.is_none() || raw.transport.is_none() {
                return fail("must name the Nix and the transport it ran against");
            }
        }
    }
    match (raw.selection, raw.scenario.compiles()) {
        (None, true) => return fail("builds a workspace and names no target selection"),
        (Some(_), false) => return fail("builds no workspace, so it names no target selection"),
        _ => {}
    }
    if raw.covered_ns > raw.wall_time_ns {
        return fail("covers more time with its buckets than its wall time");
    }
    // a short-memory row's Shikumi build says what memory filesystem it ran on, and only it does.
    let short = raw.scenario.short_memory().is_some() && mechanism != Mechanism::Cargo;
    match (&raw.short_memory, short) {
        (None, true) => {
            return fail("names no memory filesystem of its own for a short-memory row");
        }
        (Some(_), false) => {
            return fail("names a memory filesystem of its own outside a short-memory row");
        }
        (Some(memory), true) if memory.free_at_start_bytes >= shikumi_state::memory::RESERVE => {
            return fail("started with its memory filesystem's reserve holding");
        }
        _ => {}
    }
    // a Shikumi build of a row that has untimed builds, or is in a copy of its own, says whether
    // their owner was at work as it started, and only it does.
    let led = raw.scenario.led() && mechanism != Mechanism::Cargo;
    match (raw.beside_owner, led) {
        (None, true) => return fail("says nothing of an owner at work as its timed build started"),
        (Some(_), false) => return fail("says whether an owner was at work where no build led"),
        _ => {}
    }
    Ok(())
}

impl Record {
    /// makes a record from what a writer measured, checking it as a reader would.
    pub fn new(parts: RecordParts) -> Result<Self, ContractError> {
        let RecordParts {
            started_at_unix_ms,
            machine,
            nix,
            candidate,
            run:
                RunIdentity {
                    commit,
                    repetition,
                    built,
                    placement,
                },
            transport,
            fixture,
            scenario,
            selection,
            incremental,
            iteration,
            slots,
            wall_time_ns,
            cpu,
            buckets,
            covered_ns,
            outcome,
            store_valid_paths,
            peak_memory_bytes,
            conditions,
            short_memory,
            beside_owner,
            load,
            in_process,
        } = parts;
        let model = fixture.model()?;
        let raw = RawRecord {
            schema_version: RecordVersion,
            started_at_unix_ms,
            machine,
            nix,
            candidate,
            commit,
            transport,
            fixture,
            scenario,
            selection,
            incremental,
            unit_count: model.graph.units,
            graph_depth: model.graph.depth,
            repetition,
            iteration,
            slots,
            wall_time_ns,
            cpu,
            buckets,
            covered_ns,
            outcome,
            store_valid_paths,
            peak_memory_bytes,
            built,
            placement,
            conditions,
            short_memory,
            beside_owner,
            load,
            in_process,
        };
        check(&raw, &model)?;
        Ok(Self {
            raw,
            read: ReadRecord::CURRENT,
        })
    }

    /// the version the record was read at: what its critical path's waits mean.
    pub fn read_version(&self) -> ReadRecord {
        self.read
    }

    pub fn fixture(&self) -> &Fixture {
        &self.raw.fixture
    }

    /// where the run placed Shikumi's own directories, if it placed any.
    pub fn placement(&self) -> Option<&crate::placement::Placement> {
        self.raw.placement.as_ref()
    }

    pub fn built(&self) -> Option<&crate::identity::Built> {
        self.raw.built.as_ref()
    }

    pub fn candidate(&self) -> &Candidate {
        &self.raw.candidate
    }

    /// which round of its run the record is.
    pub fn iteration(&self) -> u32 {
        self.raw.iteration
    }

    pub fn wall_time_ns(&self) -> u64 {
        self.raw.wall_time_ns
    }

    pub fn cpu(&self) -> &Cpu {
        &self.raw.cpu
    }

    pub fn scenario(&self) -> Scenario {
        self.raw.scenario
    }

    pub fn incremental(&self) -> Option<bool> {
        self.raw.incremental
    }

    pub fn selection(&self) -> Option<Selection> {
        self.raw.selection
    }

    pub fn nix(&self) -> Option<&NixImplementation> {
        self.raw.nix.as_ref()
    }

    pub fn outcome(&self) -> &Outcome {
        &self.raw.outcome
    }

    /// the machine around the build, where the record says.
    pub fn conditions(&self) -> Option<&Conditions> {
        self.raw.conditions.as_ref()
    }

    /// the memory filesystem of its own a short-memory row's Shikumi build ran on.
    pub fn memory_of_its_own(&self) -> Option<&ShortMemory> {
        self.raw.short_memory.as_ref()
    }

    /// whether an owner of the worktree was at work as the timed build started, for a row
    /// that has untimed builds or a copy of its own.
    pub fn beside_owner(&self) -> Option<bool> {
        self.raw.beside_owner
    }

    /// how many units the candidate let run at once, the cores its build was given. none for a
    /// candidate without build slots.
    pub fn slots(&self) -> Option<NonZeroU32> {
        self.raw.slots
    }

    /// the load a row near the reserve held across its Shikumi build.
    pub fn load(&self) -> Option<&crate::load::HeldLoad> {
        self.raw.load.as_ref()
    }

    pub fn graph(&self) -> GraphFacts {
        GraphFacts {
            units: self.raw.unit_count,
            depth: self.raw.graph_depth,
        }
    }

    /// the record as one line, at the version it was read at, so an older record written back
    /// keeps the version that says what its critical path means.
    pub fn to_json_line(&self) -> String {
        let mut line = if self.read == ReadRecord::CURRENT {
            serde_json::to_string(self).expect("a record always serializes")
        } else {
            let mut value = serde_json::to_value(self).expect("a record always serializes");
            let (major, minor) = self.read.numbers();
            value["schema_version"] = serde_json::json!({ "major": major, "minor": minor });
            value.to_string()
        };
        line.push('\n');
        line
    }

    pub fn from_json_line(line: &str) -> Result<Self, serde_json::Error> {
        /// a version written as a bare number, as every record before 4.0 was, so an older record
        /// is refused for its version rather than for whichever field it lacks first.
        #[derive(Deserialize)]
        struct Bare {
            schema_version: u32,
        }
        if let Ok(Bare { schema_version }) = serde_json::from_str(line) {
            return Err(if schema_version == 3 {
                <serde_json::Error as serde::de::Error>::custom(
                    "a version 3 record predates the identity fields every record holds from version 4 \
                     (commit, repetition and slots), so it can't be compared; measure it again",
                )
            } else {
                RecordVersion::deserialize(serde_json::Value::from(schema_version))
                    .expect_err("a bare number is never a version")
            });
        }
        // an older version the bench reads shares the current shape, so it's read as the current
        // one and keeps the version it was written at.
        let mut value: serde_json::Value = serde_json::from_str(line)?;
        let named = &value["schema_version"];
        let older = match (named["major"].as_u64(), named["minor"].as_u64()) {
            (Some(major), Some(minor)) => {
                ReadRecord::of(major, minor).filter(|&read| read != ReadRecord::CURRENT)
            }
            _ => None,
        };
        match older {
            Some(read) => {
                let (major, minor) = ReadRecord::CURRENT.numbers();
                value["schema_version"] = serde_json::json!({ "major": major, "minor": minor });
                let mut record: Self = serde_json::from_value(value)?;
                record.read = read;
                Ok(record)
            }
            None => {
                let record: Self = serde_json::from_str(line)?;
                match record.retired() {
                    Some(name) => Err(<serde_json::Error as serde::de::Error>::custom(format!(
                        "a {} record names {name}, which only a record before 17.0 can",
                        ReadRecord::CURRENT
                    ))),
                    None => Ok(record),
                }
            }
        }
    }

    /// the first name the record gives that the trace no longer has, if it gives one.
    fn retired(&self) -> Option<&'static str> {
        let (late, path): (&[LateStep], &[Stretch]) = match &self.raw.outcome {
            Outcome::Build {
                late,
                critical_path,
                ..
            } => (
                late.as_deref().unwrap_or_default(),
                critical_path.as_deref().unwrap_or_default(),
            ),
            _ => (&[], &[]),
        };
        let steps = self
            .raw
            .buckets
            .iter()
            .map(|bucket| bucket.step)
            .chain(late.iter().map(|late| late.step))
            .find_map(|step| match step {
                crate::retired::RecordedStep::Retired(step) => Some(step.as_str()),
                crate::retired::RecordedStep::Current(_) => None,
            });
        steps.or_else(|| {
            path.iter().find_map(|stretch| match stretch.on {
                crate::retired::OnPath::Retired(crate::retired::RetiredCritical::Step { step }) => {
                    Some(step.as_str())
                }
                crate::retired::OnPath::Retired(
                    crate::retired::RetiredCritical::Held { resource, .. }
                    | crate::retired::RetiredCritical::Queued { resource },
                ) => Some(resource.as_str()),
                crate::retired::OnPath::Current(_) => None,
            })
        })
    }
}

impl Record {
    /// checks what a record can't check as it's read: that its fixture regenerates to the digest
    /// it names, from its seed and parameters or, for a checkout, from the repository `checkouts`
    /// holds for its label. rendering a large workspace costs milliseconds, so each fixture's
    /// model renders it once, for every record naming it.
    pub fn check_fixture(&self, checkouts: &Checkouts) -> Result<(), ContractError> {
        let fixture = self.fixture();
        if let Fixture::Checkout {
            label,
            commit,
            manifest,
            salt,
            digest,
            edits,
            ..
        } = fixture
        {
            let edits: Vec<(Edit, &str, Sha256)> = edits
                .iter()
                .map(|e| (e.edit, e.path.as_str(), e.contents))
                .collect();
            return checkouts
                .check(label, commit, manifest.as_str(), *salt, *digest, &edits)
                .map_err(|e| ContractError::new(e.to_string()));
        }
        let regenerated = fixture.model()?.regenerated_digest()?;
        if regenerated == fixture.digest() {
            Ok(())
        } else {
            Err(ContractError::new(format!(
                "the fixture's digest {} isn't what its seed and parameters regenerate, {regenerated}",
                fixture.digest()
            )))
        }
    }
}

pub fn record_schema() -> Schema {
    schemars::schema_for!(Record)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::num::NonZeroU64;

    use serde_json::{Value, json};

    use super::*;

    // the near-reserve edit row is the public-signature edit under a held load: a row of its own
    // copy that follows the edit, controlled by the public-signature edit, where the cold
    // near-reserve row times the copy's cold build against the cold row.
    #[test]
    fn the_near_reserve_edit_row_is_the_public_signature_edit_under_a_load() {
        let row = Scenario::PublicSignatureNearReserve;
        assert!(row.near_reserve() && row.led());
        assert_eq!(row.change(), Some(Change::Edit(Edit::PublicSignature)));
        assert_eq!(row.control(), Some(Scenario::PublicSignatureEdit));
        assert_eq!(row.short_memory(), None);
        assert!(!row.from_nothing());
        assert_eq!(row.name(), "public-signature-near-reserve");
        let cold = Scenario::ColdNearReserve;
        assert!(cold.near_reserve() && cold.from_nothing());
        assert_eq!(cold.control(), Some(Scenario::Cold));
    }

    // every step the trace has is one a record's bucket reads back as that step and its schema
    // lists, so a step the trace adds, `unpack` among them, can't go missing from a record.
    #[test]
    fn every_trace_step_is_a_bucket_a_record_names() {
        let schema = serde_json::to_string(&record_schema()).unwrap();
        for step in Step::ALL {
            let bucket: Bucket = serde_json::from_value(json!({
                "step": step.as_str(), "count": 1, "total_ns": 1, "first_start_ns": 0, "last_end_ns": 1
            }))
            .unwrap();
            assert_eq!(bucket.step.current(), Some(*step));
            assert!(
                schema.contains(&format!("\"{}\"", step.as_str())),
                "the record's schema doesn't list the step {}",
                step.as_str()
            );
        }
    }

    fn params() -> Value {
        json!({
            "crates": 4,
            "depth": 2,
            "dependencies_per_crate": 2,
            "modules_per_crate": 2,
            "functions_per_module": 3,
            "generic_percent": 25,
            "large_crate": null
        })
    }

    fn workspace() -> RustWorkspace {
        RustWorkspace::generate(7, serde_json::from_value(params()).unwrap()).unwrap()
    }

    /// a whole record, Cargo's, which any reader of records can start from.
    pub(crate) fn valid() -> Value {
        let digest = workspace().render().digest().to_string();
        json!({
            "schema_version": { "major": RecordVersion::MAJOR, "minor": RecordVersion::MINOR },
            "started_at_unix_ms": 1_790_000_000_000u64,
            "machine": {
                "name": "bench-host",
                "cpu_model": null,
                "logical_cpus": 16,
                "os": "linux",
                "arch": "x86_64"
            },
            "nix": null,
            "candidate": { "name": "cargo", "version": "cargo 1.99.0", "mechanism": "cargo" },
            "commit": "3a0bd5a0b432f2d07237e04e4c460cdd7939ce6d",
            "transport": null,
            "fixture": {
                "kind": "rust-workspace",
                "seed": 7,
                "parameters": params(),
                "digest": digest
            },
            "scenario": "one-function-edit",
            "selection": "default",
            "incremental": true,
            "unit_count": 4,
            "graph_depth": 2,
            "repetition": 0,
            "iteration": 0,
            "slots": null,
            "wall_time_ns": 1_500_000_000u64,
            "cpu": {
                "scope": "process-tree",
                "process_tree": { "user_ns": 2_000_000_000u64, "system_ns": 300_000_000u64 },
                "job": { "user_ns": 2_100_000_000u64, "system_ns": 350_000_000u64 },
                "machine": { "user_ns": 2_500_000_000u64, "system_ns": 400_000_000u64 }
            },
            "buckets": [
                { "step": "compile", "count": 1, "total_ns": 1_400_000_000u64, "first_start_ns": 50_000_000u64, "last_end_ns": 1_450_000_000u64 }
            ],
            "covered_ns": 1_400_000_000u64,
            "outcome": {
                "kind": "build",
                "built": 1,
                "skipped": 3,
                "expected_built": 1,
                "source_bytes_sent": 0,
                "output_bytes_sent": 0,
                "identity": { "kind": "unreferenced" },
                "warm": null,
                "late": null,
                "critical_path": null,
                "owner_wait_ns": null,
                "trace_version": null
            },
            "store_valid_paths": null,
            "peak_memory_bytes": null,
            "built": null,
            "placement": null,
            "conditions": null,
            "short_memory": null,
            "beside_owner": null,
            "load": null,
            "in_process": null
        })
    }

    fn bucket(step: Step) -> Value {
        json!({ "step": step, "count": 12, "total_ns": 30, "first_start_ns": 0, "last_end_ns": 100 })
    }

    /// a bucket for every step `mechanism` pays in `scenario`, as the record contract requires.
    fn required(mechanism: Mechanism, scenario: Scenario) -> Value {
        let steps = mechanism
            .required_steps(scenario)
            .expect("the mechanism runs the scenario");
        Value::Array(steps.iter().copied().map(bucket).collect())
    }

    /// the bucket of `step` in a record.
    fn bucket_of(value: &mut Value, step: Step) -> &mut Value {
        let name = json!(step);
        value["buckets"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|bucket| bucket["step"] == name)
            .unwrap_or_else(|| panic!("the record has no {step:?} bucket"))
    }

    fn with_nix() -> Value {
        let mut value = valid();
        value["nix"] = json!({
            "implementation": "determinate",
            "version": "3.24.2",
            "environment": "virtual-machine",
            "settings": {
                "sandbox": { "state": "set", "value": "enabled" },
                "use_cgroups": { "state": "set", "value": false },
                "max_jobs": { "state": "set", "value": 16 },
                "cores": { "state": "set", "value": 0 }
            },
            "client_trust": "untrusted"
        });
        value["candidate"] = json!({
            "name": "derivation-per-unit",
            "version": "shikumi-exec 0.1.0",
            "mechanism": "derivation-per-unit"
        });
        value["transport"] = json!("daemon-socket");
        value["slots"] = json!(4);
        value["fixture"] = json!({
            "kind": "overhead",
            "shape": "chain",
            "units": 12,
            "action": "empty-output",
            "digest": "0".repeat(64)
        });
        value["scenario"] = json!("latency-floor");
        value["selection"] = json!(null);
        value["unit_count"] = json!(12);
        value["graph_depth"] = json!(11);
        value["incremental"] = json!(null);
        value["cpu"] = json!({
            "scope": "job",
            "job": value["cpu"]["job"],
            "machine": value["cpu"]["machine"]
        });
        value["buckets"] = required(Mechanism::DerivationPerUnit, Scenario::LatencyFloor);
        value["outcome"] = json!({
            "kind": "build",
            "built": 12,
            "skipped": 0,
            "expected_built": 12,
            "source_bytes_sent": 0,
            "output_bytes_sent": 1_200,
            "identity": { "kind": "compared", "outputs": "1".repeat(64), "reference": "1".repeat(64), "coverage": null },
            "warm": null,
            "late": null,
            "critical_path": null,
            "owner_wait_ns": null,
            "trace_version": null
        });
        value
    }

    fn parse(value: &Value) -> Result<Record, serde_json::Error> {
        Record::from_json_line(&value.to_string())
    }

    // every record version from 14.0 to 17.1 still reads, since the regression rule compares each
    // row with an older campaign's records: the list is pinned here, so one of them leaving the set
    // fails this, and each comes back in its own shape, naming its version written
    // out, not the current one.
    #[test]
    fn an_older_record_reads_at_its_own_version_and_writes_back_at_it() {
        const KEPT: [(u32, u32); 6] = [(14, 0), (15, 0), (16, 0), (16, 1), (17, 0), (17, 1)];
        for (major, minor) in KEPT {
            let mut line = valid();
            line["schema_version"] = json!({ "major": major, "minor": minor });
            let record = parse(&line).unwrap_or_else(|error| {
                panic!("a {major}.{minor} record stopped reading: {error}")
            });
            let version = record.read_version();
            assert_eq!(version.numbers(), (major, minor));
            assert_eq!(
                serde_json::from_str::<Value>(&record.to_json_line()).unwrap(),
                line,
                "a {version} record round-trips at {version}"
            );
        }
    }

    // a record before 17.0 that names a step and a resource the trace doesn't have, such as
    // output-wait, eviction and output-room, reads with those names as written and round-trips.
    // the same record at the current version is refused, naming one.
    #[test]
    fn retired_names_read_in_an_older_record_and_are_refused_in_a_current_one() {
        let mut line = valid();
        line["buckets"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "step": "output-wait", "count": 1, "total_ns": 10, "first_start_ns": 60_000_000u64, "last_end_ns": 60_000_010u64 }));
        line["outcome"]["critical_path"] = json!([
            { "on": { "kind": "queued", "resource": "output-room" }, "ns": 5 },
            { "on": { "kind": "step", "step": "eviction" }, "ns": 6 },
            { "on": { "kind": "step", "step": "compile" }, "ns": 7 }
        ]);
        let mut older = line.clone();
        older["schema_version"] = json!({ "major": 16, "minor": 1 });
        let record = parse(&older).unwrap();
        assert_eq!(record.read_version(), ReadRecord::SixteenOne);
        assert_eq!(
            serde_json::from_str::<Value>(&record.to_json_line()).unwrap(),
            older,
            "a 16.1 record with retired names round-trips"
        );
        let refused = parse(&line).unwrap_err().to_string();
        assert!(refused.contains("output-wait"), "{refused}");
    }

    // the bench writes the newest version it reads, so its version set always holds the record
    // version it writes.
    #[test]
    fn the_version_set_s_current_version_is_the_one_the_bench_writes() {
        assert_eq!(
            ReadRecord::CURRENT.numbers(),
            (RecordVersion::MAJOR, RecordVersion::MINOR)
        );
        assert_eq!(ReadRecord::ALL.last(), Some(&ReadRecord::CURRENT));
    }

    /// one of every kind of critical-path stretch. the match below the list has no wildcard, so a
    /// kind added to [`shikumi_trace::Critical`] fails the build here, beside the list its sample
    /// goes in.
    fn every_critical() -> Vec<shikumi_trace::Critical> {
        use shikumi_trace::{Activity, Critical, Resource, Step};
        let all = vec![
            Critical::Startup,
            Critical::Step {
                step: Step::Compile,
            },
            Critical::Tool {
                step: Step::Compile,
            },
            Critical::Untimed {
                step: Step::Compile,
            },
            Critical::Held {
                resource: Resource::UnitWork,
                activity: Activity::Idle,
            },
            Critical::Queued {
                resource: Resource::Admission,
            },
            Critical::Unasked,
            Critical::Between,
            Critical::Waited {
                on: shikumi_trace::WaitKind::Job,
            },
            Critical::Polled,
            Critical::Unrecorded,
            Critical::Ended,
            Critical::Written,
            Critical::Report,
            Critical::Exit,
        ];
        for on in &all {
            match on {
                Critical::Startup
                | Critical::Step { .. }
                | Critical::Tool { .. }
                | Critical::Untimed { .. }
                | Critical::Held { .. }
                | Critical::Queued { .. }
                | Critical::Unasked
                | Critical::Between
                | Critical::Waited { .. }
                | Critical::Polled
                | Critical::Unrecorded
                | Critical::Ended
                | Critical::Written
                | Critical::Report
                | Critical::Exit => {}
            }
        }
        all
    }

    // the published record schema names every kind a critical path's stretch can be.
    #[test]
    fn the_record_schema_names_every_kind_of_critical_path_stretch() {
        let schema = serde_json::to_value(record_schema()).unwrap();
        let kinds: Vec<&str> = schema["$defs"]["Critical"]["oneOf"]
            .as_array()
            .expect("the schema defines Critical as one of its kinds")
            .iter()
            .filter_map(|kind| kind["properties"]["kind"]["const"].as_str())
            .collect();
        for on in every_critical() {
            let value = serde_json::to_value(on).unwrap();
            let kind = value["kind"].as_str().unwrap();
            assert!(kinds.contains(&kind), "the record schema lacks {kind}");
        }
    }

    fn rejects_from(base: Value, mutate: impl FnOnce(&mut Value), expected: &str) {
        let mut value = base;
        mutate(&mut value);
        let error = parse(&value)
            .expect_err("malformed record was accepted")
            .to_string();
        assert!(
            error.contains(expected),
            "error {error:?} doesn't mention {expected:?}"
        );
    }

    fn rejects(mutate: impl FnOnce(&mut Value), expected: &str) {
        rejects_from(valid(), mutate, expected);
    }

    /// a full collection's record, which names no candidates.
    fn collection() -> Value {
        let mut value = with_nix();
        value["candidate"] = json!({
            "name": "nix-store-gc",
            "version": "shikumi-bench 0.1.0 builds=4 keep=2",
            "mechanism": "store"
        });
        value["slots"] = json!(null);
        value["fixture"] = json!({
            "kind": "overhead",
            "shape": "wide",
            "units": 20000,
            "action": "empty-output",
            "digest": "0".repeat(64)
        });
        value["scenario"] = json!("garbage-collection");
        value["unit_count"] = json!(20000);
        value["graph_depth"] = json!(0);
        value["buckets"] = json!([bucket(Step::GarbageCollection)]);
        value["covered_ns"] = json!(30);
        value["outcome"] = json!({
            "kind": "collection",
            "kept": 12500,
            "expected_kept": 12500,
            "deleted": 7500,
            "expected_deleted": 7500,
            "kept_named": null
        });
        value["store_valid_paths"] = json!(20711);
        value
    }

    fn candidate_deletion() -> Value {
        let mut value = collection();
        value["candidate"]["name"] = json!("nix-store-delete");
        value["scenario"] = json!("candidate-deletion");
        value["outcome"]["kept_named"] = json!(100);
        value
    }

    #[test]
    fn a_full_collection_names_no_candidates() {
        let value = collection();
        let record = parse(&value).unwrap();
        let line = record.to_json_line();
        assert_eq!(serde_json::from_str::<Value>(&line).unwrap(), value);
        rejects_from(
            collection(),
            |v| v["outcome"]["kept_named"] = json!(3),
            "a full collection names no candidates",
        );
    }

    #[test]
    fn a_candidate_deletion_has_to_say_what_it_kept_of_what_it_named() {
        let record = parse(&candidate_deletion()).unwrap();
        assert_eq!(
            Record::from_json_line(&record.to_json_line()).unwrap(),
            record
        );
        let mut one_path = candidate_deletion();
        one_path["outcome"]["kept_named"] = json!(0);
        one_path["outcome"]["deleted"] = json!(1);
        one_path["outcome"]["expected_deleted"] = json!(1);
        parse(&one_path).unwrap();

        rejects_from(
            candidate_deletion(),
            |v| v["outcome"]["kept_named"] = json!(null),
            "without kept_named",
        );
        rejects_from(
            candidate_deletion(),
            |v| v["outcome"]["kept_named"] = json!(12501),
            "more than the 12500 rooted paths kept",
        );
        rejects_from(
            candidate_deletion(),
            |v| v["outcome"]["deleted"] = json!(7499),
            "7499 of 7500 unrooted ones deleted",
        );
    }

    #[test]
    fn accepts_and_round_trips_valid_records() {
        for value in [valid(), with_nix()] {
            let record = parse(&value).unwrap();
            let line = record.to_json_line();
            assert_eq!(Record::from_json_line(&line).unwrap(), record);
            assert_eq!(serde_json::from_str::<Value>(&line).unwrap(), value);
        }
    }

    // a setting an implementation doesn't have is recorded as such, never as a default value.
    #[test]
    fn a_setting_the_implementation_lacks_is_recorded_as_unsupported() {
        let mut unsupported = with_nix();
        unsupported["nix"]["settings"]["use_cgroups"] = json!({ "state": "unsupported" });
        assert!(parse(&unsupported).is_ok());
    }

    #[test]
    fn rejects_a_missing_required_field() {
        rejects(
            |v| drop(v.as_object_mut().unwrap().remove("wall_time_ns")),
            "wall_time_ns",
        );
        rejects_from(
            with_nix(),
            |v| {
                drop(
                    v["nix"]["settings"]
                        .as_object_mut()
                        .unwrap()
                        .remove("cores"),
                )
            },
            "cores",
        );
    }

    // a record's identity is in the record: the commit it measured with, its run of the
    // campaign and, for a candidate with build slots, how many. a record without them can't be
    // told apart from another run's, so it's refused, as is a slot count where none applies.
    // a record written before the identity fields says version 3, and it's refused by that, not
    // read under rules it was never written for.
    #[test]
    fn a_version_3_record_is_refused_as_one_from_before_the_identity_fields() {
        rejects(
            |v| v["schema_version"] = json!(3),
            "predates the identity fields",
        );
        rejects(|v| v["schema_version"] = json!(4), "is a bare number");
        // a version outside the set is refused: every earlier major not in it, and a later minor.
        let supported = format!(
            "not the supported version {}.{}",
            RecordVersion::MAJOR,
            RecordVersion::MINOR
        );
        let read: Vec<u32> = ReadRecord::ALL.iter().map(|v| v.numbers().0).collect();
        for major in (4..RecordVersion::MAJOR).filter(|major| !read.contains(major)) {
            rejects(
                |v| v["schema_version"] = json!({ "major": major, "minor": 0 }),
                &supported,
            );
        }
        rejects(
            |v| {
                v["schema_version"] =
                    json!({ "major": RecordVersion::MAJOR, "minor": RecordVersion::MINOR + 1 })
            },
            &supported,
        );
    }

    #[test]
    fn rejects_a_record_without_its_identity() {
        rejects(
            |v| drop(v.as_object_mut().unwrap().remove("commit")),
            "commit",
        );
        rejects(
            |v| drop(v.as_object_mut().unwrap().remove("repetition")),
            "repetition",
        );
        rejects(
            |v| drop(v.as_object_mut().unwrap().remove("slots")),
            "slots",
        );
        rejects(|v| v["commit"] = json!("3a0bd5a"), "not a commit");
        rejects(|v| v["slots"] = json!(4), "names build slots");
        rejects_from(with_nix(), |v| v["slots"] = json!(null), "how many units");
        rejects_from(with_nix(), |v| v["slots"] = json!(0), "invalid value");
    }

    #[test]
    fn rejects_a_missing_nullable_field() {
        // null is the explicit "doesn't apply". leaving the field out is a malformed record.
        rejects(
            |v| drop(v.as_object_mut().unwrap().remove("transport")),
            "transport",
        );
        rejects(|v| drop(v.as_object_mut().unwrap().remove("nix")), "nix");
        rejects(
            |v| drop(v["outcome"].as_object_mut().unwrap().remove("identity")),
            "identity",
        );
    }

    #[test]
    fn rejects_a_wrong_type() {
        rejects(|v| v["wall_time_ns"] = json!("1.5s"), "invalid type");
        rejects(|v| v["incremental"] = json!("yes"), "invalid type");
    }

    #[test]
    fn rejects_sentinels() {
        rejects(|v| v["transport"] = json!(""), "unknown variant");
        rejects(|v| v["wall_time_ns"] = json!(-1), "invalid value");
        rejects(|v| v["candidate"]["version"] = json!(" "), "non-blank text");
        rejects_from(
            with_nix(),
            |v| v["nix"]["settings"]["sandbox"] = json!({ "state": "unknown" }),
            "unknown variant",
        );
    }

    // a row whose own CPU is its process tree also says what the whole machine did, so the load it
    // ran under shows, and a row that counts the machine says it once.
    #[test]
    fn the_machine_s_cpu_is_counted_exactly_once() {
        rejects(
            |v| {
                v["cpu"].as_object_mut().unwrap().remove("machine");
            },
            "missing field `machine`",
        );
        rejects(|v| v["cpu"]["scope"] = json!("job"), "process_tree");
    }

    #[test]
    fn rejects_unknown_fields_and_versions() {
        rejects(|v| v["wall_time_s"] = json!(1.5), "unknown field");
        rejects(
            |v| v["schema_version"] = json!(1),
            &format!(
                r#"written {{"major": {}, "minor": {}}}"#,
                RecordVersion::MAJOR,
                RecordVersion::MINOR
            ),
        );
        rejects(|v| v["scenario"] = json!("warm"), "unknown variant");
        rejects(
            |v| v["buckets"][0]["step"] = json!("lunch"),
            "unknown variant",
        );
    }

    #[test]
    fn rejects_a_graph_that_contradicts_the_fixture() {
        rejects(
            |v| v["unit_count"] = json!(12),
            "doesn't match the fixture's 4 units",
        );
        rejects_from(
            with_nix(),
            |v| v["unit_count"] = json!(4),
            "fixture's 12 units",
        );
        rejects(|v| v["graph_depth"] = json!(3), "depth 2");
        rejects_from(with_nix(), |v| v["graph_depth"] = json!(12), "depth 11");
    }

    #[test]
    fn rejects_a_fixture_that_cannot_be_generated() {
        fn params(v: &mut Value) -> &mut Value {
            &mut v["fixture"]["parameters"]
        }
        rejects(|v| params(v)["crates"] = json!(0), "invalid value");
        rejects(|v| params(v)["depth"] = json!(0), "invalid value");
        rejects(|v| params(v)["depth"] = json!(4), "can't fill");
        rejects(
            |v| {
                params(v)["large_crate"] =
                    json!({ "modules": 2, "functions_per_module": 2, "dependencies": 9 })
            },
            "large crate's dependencies",
        );
        rejects_from(
            with_nix(),
            |v| v["fixture"]["units"] = json!(0),
            "invalid value",
        );
    }

    #[test]
    fn rejects_a_scenario_its_fixture_cannot_run() {
        rejects(|v| v["scenario"] = json!("latency-floor"), "can't run");
        rejects_from(
            with_nix(),
            |v| v["scenario"] = json!("unit-overhead"),
            "can't run",
        );
    }

    // the timer controls: a step the mechanism pays that has no bucket, and a bucket whose span
    // falls outside the build, are both a timer that missed a step.
    #[test]
    fn rejects_a_row_whose_timer_misses_a_step() {
        rejects_from(
            with_nix(),
            |v| {
                let readdress = json!(Step::Readdress);
                v["buckets"]
                    .as_array_mut()
                    .unwrap()
                    .retain(|bucket| bucket["step"] != readdress);
            },
            "Readdress",
        );
        rejects(
            |v| v["buckets"][0]["last_end_ns"] = json!(1_600_000_000u64),
            "outside the timer",
        );
        rejects(
            |v| {
                let compile = v["buckets"][0].clone();
                v["buckets"].as_array_mut().unwrap().push(compile);
            },
            "appears twice",
        );
        rejects_from(
            with_nix(),
            |v| {
                v["candidate"]["mechanism"] = json!("store");
                v["slots"] = json!(null);
            },
            "has no",
        );
    }

    // the outcome controls: a cached result standing in for a rebuild, an edit that rebuilt more
    // or less than the model says, a cutoff that moved output bytes, and a wrong output.
    #[test]
    fn rejects_a_build_that_did_other_work_than_its_row_claims() {
        rejects(
            |v| {
                v["outcome"]["built"] = json!(0);
                v["outcome"]["skipped"] = json!(4);
            },
            "0 units built, 1 expected",
        );
        rejects(
            |v| v["outcome"]["expected_built"] = json!(4),
            "model gives 1",
        );
        rejects(|v| v["outcome"]["skipped"] = json!(2), "don't make");
        rejects_from(
            with_nix(),
            |v| v["outcome"]["identity"]["outputs"] = json!("2".repeat(64)),
            "differs from the reference",
        );
        let mut cutoff = with_nix();
        cutoff["candidate"]["mechanism"] = json!("owned-sandbox");
        cutoff["fixture"] = valid()["fixture"].clone();
        cutoff["unit_count"] = json!(4);
        cutoff["graph_depth"] = json!(2);
        cutoff["scenario"] = json!("identical-output-edit");
        cutoff["selection"] = json!("default");
        cutoff["buckets"] = required(Mechanism::OwnedSandbox, Scenario::IdenticalOutputEdit);
        cutoff["incremental"] = json!(false);
        cutoff["outcome"]["built"] = json!(0);
        cutoff["outcome"]["skipped"] = json!(4);
        cutoff["outcome"]["expected_built"] = json!(0);
        cutoff["outcome"]["output_bytes_sent"] = json!(0);
        // the edited file is in the crate's package, so its source is sent again, and no unit read
        // it, so nothing compiles.
        cutoff["outcome"]["source_bytes_sent"] = json!(100);
        parse(&cutoff).unwrap();
        rejects_from(
            cutoff,
            |v| v["outcome"]["output_bytes_sent"] = json!(512),
            "nothing new can be produced",
        );
        rejects(
            |v| {
                v["scenario"] = json!("no-op");
                v["outcome"]["built"] = json!(0);
                v["outcome"]["skipped"] = json!(4);
                v["outcome"]["expected_built"] = json!(0);
                v["outcome"]["source_bytes_sent"] = json!(10);
            },
            "with nothing changed",
        );
        rejects(
            |v| v["outcome"] = json!({ "kind": "registration", "registered": 1, "expected": 1 }),
            "another kind",
        );
        rejects(
            |v| {
                v["outcome"]["warm"] =
                    json!({ "seeded": 0, "seeded_outputs": 0, "work_products": 1, "reused": 0 })
            },
            "not warm state",
        );
    }

    // a row that could pass while not being what it's named for: a warm store standing in for a
    // cold one, a skipped identity, a run count that can't match the units built, or a context
    // the mechanism doesn't run in.
    #[test]
    fn rejects_an_executor_row_that_cannot_be_what_it_claims() {
        let latency = with_nix();
        rejects_from(
            latency.clone(),
            |v| v["outcome"]["identity"] = json!({ "kind": "unreferenced" }),
            "compared with a reference",
        );
        rejects_from(
            latency.clone(),
            |v| v["outcome"]["identity"] = json!(null),
            "invalid type",
        );
        rejects_from(
            latency.clone(),
            |v| v["outcome"]["output_bytes_sent"] = json!(0),
            "every built output is new",
        );
        rejects_from(
            latency.clone(),
            |v| bucket_of(v, Step::Build)["count"] = json!(1),
            "ran Build 1 times for 12 units built",
        );
        rejects_from(
            latency.clone(),
            |v| v["transport"] = json!(null),
            "transport",
        );
        rejects_from(latency.clone(), |v| v["nix"] = json!(null), "transport");
        rejects_from(
            latency.clone(),
            |v| {
                v["cpu"]["scope"] = json!("process-tree");
                v["cpu"]["process_tree"] = json!({ "user_ns": 1, "system_ns": 1 });
            },
            "job's CPU, its cgroup's and the daemon's",
        );
        rejects_from(
            latency.clone(),
            |v| v["incremental"] = json!(true),
            "incremental",
        );
        rejects_from(
            latency,
            |v| v["covered_ns"] = json!(2_000_000_000u64),
            "more time",
        );
        rejects(|v| v["incremental"] = json!(null), "incremental");
        rejects(|v| v["transport"] = json!("cli"), "Cargo has none of");
    }

    /// a cold build of the Rust workspace fixture by one of the backend's executors, with a
    /// bucket for each step `steps` names.
    fn backend_row(mechanism: &str, steps: &[Step]) -> Value {
        let mut value = with_nix();
        value["candidate"] = json!({
            "name": "shikumi",
            "version": "shikumi 0.1.0",
            "mechanism": mechanism
        });
        value["fixture"] = valid()["fixture"].clone();
        value["unit_count"] = json!(4);
        value["graph_depth"] = json!(2);
        value["scenario"] = json!("cold");
        value["selection"] = json!("tests");
        value["incremental"] = json!(false);
        value["buckets"] = Value::Array(steps.iter().copied().map(bucket).collect());
        value["outcome"] = json!({
            "kind": "build",
            "built": 4,
            "skipped": 0,
            "expected_built": 4,
            "source_bytes_sent": 100,
            "output_bytes_sent": 1_200,
            "identity": { "kind": "compared", "outputs": "1".repeat(64), "reference": "1".repeat(64), "coverage": null },
            "warm": null,
            "late": null,
            "critical_path": null,
            "owner_wait_ns": null,
            "trace_version": null
        });
        value
    }

    fn owned_row() -> Value {
        backend_row(
            "owned-sandbox",
            &[&BACKEND_OWNED[..], &[Step::Compile, Step::Link]].concat(),
        )
    }

    fn derivations_row() -> Value {
        backend_row("derivation-per-unit", &BACKEND_DERIVATIONS)
    }

    // a build that keeps a trace says which version the bench read it in, from the versions it
    // reads, and one that keeps none names none.
    #[test]
    fn a_record_names_the_trace_version_it_read_exactly_when_it_kept_a_trace() {
        for version in crate::traces::ReadVersion::ALL {
            let mut traced = owned_row();
            traced["outcome"]["late"] = json!([]);
            traced["outcome"]["trace_version"] = json!(version.as_str());
            let line = parse(&traced).unwrap().to_json_line();
            assert_eq!(
                serde_json::from_str::<Value>(&line).unwrap(),
                traced,
                "a {version} trace's record round-trips"
            );
        }
        rejects_from(
            owned_row(),
            |v| v["outcome"]["late"] = json!([]),
            "it reads its trace's late steps but names no trace version",
        );
        rejects_from(
            owned_row(),
            |v| v["outcome"]["trace_version"] = json!(crate::traces::ReadVersion::CURRENT.as_str()),
            "it reads no trace's late steps but names its trace version",
        );
        rejects_from(
            owned_row(),
            |v| {
                let (major, _) = crate::traces::ReadVersion::CURRENT.numbers();
                v["outcome"]["trace_version"] = json!(format!("{}.0", major + 1));
            },
            "unknown variant",
        );
    }

    // a fixture unit is a crate, and the backend runs several units for one: a library's
    // metadata and codegen, its test harness, a binary's link. so a row counts the crates any of
    // whose units ran, and its compiles and links, or its derivations, are at least that many.
    #[test]
    fn an_executor_s_rust_build_counts_crates_with_at_least_as_many_runs() {
        let owned = owned_row();
        parse(&owned).unwrap();
        rejects_from(
            owned.clone(),
            |v| {
                bucket_of(v, Step::Compile)["count"] = json!(2);
                bucket_of(v, Step::Link)["count"] = json!(1);
            },
            "ran Compile and Link 3 times for 4 crates built",
        );
        let mut compiles_only = owned.clone();
        compiles_only["buckets"] = Value::Array(
            BACKEND_OWNED
                .into_iter()
                .chain([Step::Compile])
                .map(bucket)
                .collect(),
        );
        parse(&compiles_only).unwrap();
        let derivations = derivations_row();
        parse(&derivations).unwrap();
        rejects_from(
            derivations.clone(),
            |v| v["outcome"]["source_bytes_sent"] = json!(0),
            "no source bytes sent",
        );
        rejects_from(
            derivations,
            |v| bucket_of(v, Step::Build)["count"] = json!(3),
            "ran Build 3 times for 4 crates built",
        );
    }

    // a crate that's only a binary builds as one unit whose run is a link, so an edit to it is a
    // row with links and no compile. what proves a crate ran is the compiles and links together.
    #[test]
    fn an_edit_to_a_binary_crate_is_measured_by_its_link() {
        let mut edit = owned_row();
        edit["scenario"] = json!("one-function-edit");
        edit["incremental"] = json!(false);
        edit["outcome"]["built"] = json!(1);
        edit["outcome"]["skipped"] = json!(3);
        edit["outcome"]["expected_built"] = json!(1);
        without(Step::Compile)(&mut edit);
        bucket_of(&mut edit, Step::Link)["count"] = json!(1);
        parse(&edit).unwrap();
        rejects_from(
            edit,
            without(Step::Link),
            "ran Compile and Link 0 times for 1 crates",
        );
    }

    // each executor pays its own steps and no other's: the owned sandbox re-addresses nothing,
    // and a derivation per unit starts no process of Shikumi's.
    #[test]
    fn an_executor_s_rust_build_has_a_bucket_for_every_step_its_backend_pays() {
        for step in BACKEND_OWNED {
            rejects_from(
                owned_row(),
                |v| {
                    let name = json!(step);
                    v["buckets"]
                        .as_array_mut()
                        .unwrap()
                        .retain(|bucket| bucket["step"] != name);
                },
                &format!("{step:?}"),
            );
        }
        for step in BACKEND_DERIVATIONS {
            rejects_from(
                derivations_row(),
                |v| {
                    let name = json!(step);
                    v["buckets"]
                        .as_array_mut()
                        .unwrap()
                        .retain(|bucket| bucket["step"] != name);
                },
                &format!("{step:?}"),
            );
        }
    }

    // the owned sandbox keeps its outputs in Shikumi's cache, so its cold build sends the store no
    // output bytes and its record reads. one derivation per unit adds every new output, so its
    // cold build that sent none is refused as a warm store standing in for a cold one.
    #[test]
    fn only_a_derivation_per_unit_has_to_send_its_new_outputs() {
        let mut owned = owned_row();
        owned["outcome"]["output_bytes_sent"] = json!(0);
        parse(&owned).unwrap();
        rejects_from(
            derivations_row(),
            |v| v["outcome"]["output_bytes_sent"] = json!(0),
            "every built output is new",
        );
    }

    // an executor's incremental units say what they started from, and an output a seeded one
    // made can't be held to a build from an empty start, so the row says why rather than compare,
    // even when nothing ran in it: a row that skipped either is refused.
    #[test]
    fn an_executor_s_incremental_row_says_what_it_started_from() {
        let mut cold = owned_row();
        cold["incremental"] = json!(true);
        cold["outcome"]["warm"] =
            json!({ "seeded": 0, "seeded_outputs": 0, "work_products": 8, "reused": 0 });
        parse(&cold).unwrap();
        rejects_from(
            cold.clone(),
            |v| v["outcome"]["warm"] = json!(null),
            "warm state exactly when its units are incremental",
        );
        rejects_from(
            owned_row(),
            |v| {
                v["outcome"]["warm"] =
                    json!({ "seeded": 0, "seeded_outputs": 0, "work_products": 8, "reused": 0 })
            },
            "warm state exactly when its units are incremental",
        );
        rejects_from(
            cold.clone(),
            |v| v["outcome"]["identity"] = json!({ "kind": "seeded" }),
            "compared with a reference",
        );
        let mut seeded = cold;
        seeded["outcome"]["warm"] =
            json!({ "seeded": 4, "seeded_outputs": 6, "work_products": 8, "reused": 6 });
        // a comparison that happens to match is still not what a seeded row can claim.
        rejects_from(seeded.clone(), |_| {}, "came from seeded units");
        rejects_from(
            seeded.clone(),
            |v| v["outcome"]["warm"]["seeded_outputs"] = json!(3),
            "only 3 of its outputs say so",
        );
        seeded["outcome"]["identity"] = json!({ "kind": "seeded" });
        parse(&seeded).unwrap();
        // a build that ran nothing after a seeded one keeps its outputs, so it says so too.
        let mut kept = seeded.clone();
        kept["outcome"]["warm"] =
            json!({ "seeded": 0, "seeded_outputs": 6, "work_products": 8, "reused": 0 });
        parse(&kept).unwrap();
        rejects_from(
            derivations_row(),
            |v| v["mechanism"] = json!("batched-derivations"),
            "unknown field",
        );
        rejects_from(
            derivations_row(),
            |v| v["candidate"]["mechanism"] = json!("batched-derivations"),
            "unknown variant",
        );
    }

    fn without(step: Step) -> impl FnOnce(&mut Value) {
        move |v: &mut Value| {
            let step = json!(step);
            v["buckets"]
                .as_array_mut()
                .unwrap()
                .retain(|bucket| bucket["step"] != step);
        }
    }

    // a no-op whose local guards all hold decides from the action index, the plan cache and a
    // scan of the sources, opening no daemon connection, so it has no connection, hold or root to
    // measure. a row of one is what the build did, and a row missing its scan isn't.
    #[test]
    fn an_executor_s_rust_no_op_pays_only_the_index_the_plan_and_the_scan() {
        let mut no_op = owned_row();
        no_op["scenario"] = json!("no-op");
        no_op["buckets"] = Value::Array(
            [
                Step::State,
                Step::Planning,
                Step::SourceScan,
                Step::DrvSynthesis,
            ]
            .into_iter()
            .map(bucket)
            .collect(),
        );
        no_op["outcome"]["built"] = json!(0);
        no_op["outcome"]["skipped"] = json!(4);
        no_op["outcome"]["expected_built"] = json!(0);
        no_op["outcome"]["source_bytes_sent"] = json!(0);
        no_op["outcome"]["output_bytes_sent"] = json!(0);
        parse(&no_op).unwrap();
        rejects_from(no_op, without(Step::SourceScan), "SourceScan");
    }

    // an edit to a file no unit read leaves every unit found by its reads, so, like a no-op, the
    // build needs no source sent and no hold or root: a row that sent nothing is what it did,
    // and one missing its scan isn't.
    #[test]
    fn an_executor_s_unread_edit_pays_what_a_no_op_pays() {
        let mut unread = owned_row();
        unread["scenario"] = json!("identical-output-edit");
        unread["buckets"] = Value::Array(
            [
                Step::State,
                Step::Planning,
                Step::SourceScan,
                Step::DrvSynthesis,
            ]
            .into_iter()
            .map(bucket)
            .collect(),
        );
        unread["outcome"]["built"] = json!(0);
        unread["outcome"]["skipped"] = json!(4);
        unread["outcome"]["expected_built"] = json!(0);
        unread["outcome"]["source_bytes_sent"] = json!(0);
        unread["outcome"]["output_bytes_sent"] = json!(0);
        parse(&unread).unwrap();
        rejects_from(unread, without(Step::SourceScan), "SourceScan");
    }

    // a build of derivations connects, holds and sends the changed source after an edit to a file a
    // unit read, and roots what it made through the store. the owned sandbox reads its sources from
    // disk and keeps what it made in the cache, so its row may have none of those steps, and one
    // from a binary that still connects has them beside its own.
    #[test]
    fn an_edit_s_derivations_pay_the_store_s_steps_and_an_owned_edit_pays_none() {
        let store = [
            Step::Connect,
            Step::Hold,
            Step::SourceAdd,
            Step::ValidityQuery,
            Step::Rooting,
        ];
        for step in store {
            if step != Step::ValidityQuery {
                rejects_from(derivations_row(), without(step), &format!("{step:?}"));
            }
        }
        let mut unconnected = owned_row();
        for step in store {
            without(step)(&mut unconnected);
        }
        unconnected["outcome"]["source_bytes_sent"] = json!(0);
        parse(&unconnected).expect("an owned build that asked no daemon was refused");
        let buckets = unconnected["buckets"].as_array_mut().unwrap();
        buckets.extend(store.map(bucket));
        parse(&unconnected).expect("an owned build that asked the daemon was refused");
    }

    // a Rust build is compared only with another of the same selection, so a row names the one it
    // built, and a row that builds no workspace names none.
    #[test]
    fn a_rust_row_names_its_selection_and_no_other_row_does() {
        rejects(
            |v| drop(v.as_object_mut().unwrap().remove("selection")),
            "selection",
        );
        rejects(
            |v| v["selection"] = json!(null),
            "names no target selection",
        );
        rejects(|v| v["selection"] = json!("everything"), "unknown variant");
        rejects_from(
            with_nix(),
            |v| v["selection"] = json!("tests"),
            "builds no workspace",
        );
        for selection in ["default", "tests", "all-targets"] {
            let mut row = valid();
            row["selection"] = json!(selection);
            parse(&row).unwrap();
        }
    }

    // each shape is measured by one scenario and each such scenario names one shape, so a shape
    // added without its scenario, or a scenario pointing at another's shape, fails here.
    #[test]
    fn every_shape_round_trips_through_its_scenario() {
        use clap::ValueEnum;
        for shape in Shape::value_variants() {
            let scenario = Scenario::do_nothing(*shape);
            assert_eq!(scenario.kind(), Kind::DoNothing(*shape), "{shape:?}");
        }
    }

    #[test]
    fn a_fixture_whose_digest_does_not_regenerate_is_refused() {
        let good = parse(&valid()).unwrap();
        good.check_fixture(&Checkouts::default()).unwrap();
        let mut stale = valid();
        stale["fixture"]["digest"] = json!("0".repeat(64));
        let error = parse(&stale)
            .unwrap()
            .check_fixture(&Checkouts::default())
            .unwrap_err()
            .to_string();
        assert!(error.contains("isn't what its seed"), "{error}");
        let mut overhead = with_nix();
        overhead["fixture"]["digest"] = json!(
            crate::fixture::overhead::UnitGraph::generate(
                Shape::Chain,
                NonZeroU32::new(12).unwrap(),
                overhead::Action::EmptyOutput
            )
            .digest()
            .to_string()
        );
        parse(&overhead)
            .unwrap()
            .check_fixture(&Checkouts::default())
            .unwrap();
        assert!(
            parse(&with_nix())
                .unwrap()
                .check_fixture(&Checkouts::default())
                .is_err()
        );
        // a graph's action is part of its bytes, so a record naming one regenerates with it, and
        // a digest of the graph without it doesn't stand for the sized one.
        let bytes = NonZeroU64::new(1 << 20).unwrap();
        let mut sized = overhead.clone();
        sized["fixture"]["action"] = json!({ "repeated-program": { "bytes": bytes.get() } });
        assert!(
            parse(&sized)
                .unwrap()
                .check_fixture(&Checkouts::default())
                .is_err()
        );
        sized["fixture"]["digest"] = json!(
            crate::fixture::overhead::UnitGraph::generate(
                Shape::Chain,
                NonZeroU32::new(12).unwrap(),
                overhead::Action::RepeatedProgram { bytes }
            )
            .digest()
            .to_string()
        );
        parse(&sized)
            .unwrap()
            .check_fixture(&Checkouts::default())
            .unwrap();
    }

    /// a Cargo row of a checkout's one-function edit, which rebuilt the one package its fixture
    /// counts for that edit.
    fn checkout_row() -> Value {
        let mut value = valid();
        value["fixture"] = json!({
            "kind": "checkout",
            "label": "upstream",
            "commit": "3a0bd5a0b432f2d07237e04e4c460cdd7939ce6d",
            "manifest": "Cargo.toml",
            "salt": 50000,
            "digest": "2".repeat(64),
            "units": 40,
            "depth": 6,
            "edits": [
                {
                    "edit": "one-function",
                    "path": "crates/leaf/src/lib.rs",
                    "contents": "3".repeat(64),
                    "rebuilt": 1
                },
                {
                    "edit": "public-signature",
                    "path": "crates/hub/src/lib.rs",
                    "contents": "4".repeat(64),
                    "rebuilt": 12
                },
                {
                    "edit": "public-item",
                    "path": "crates/hub/src/lib.rs",
                    "contents": "6".repeat(64),
                    "rebuilt": 12
                },
                {
                    "edit": "identical-output",
                    "path": "crates/hub/README.md",
                    "contents": "5".repeat(64),
                    "rebuilt": 0
                }
            ]
        });
        value["unit_count"] = json!(40);
        value["graph_depth"] = json!(6);
        value["outcome"]["skipped"] = json!(39);
        value
    }

    #[test]
    fn a_checkout_row_is_held_to_the_counts_its_fixture_carries() {
        let record = parse(&checkout_row()).unwrap();
        assert_eq!(
            Record::from_json_line(&record.to_json_line()).unwrap(),
            record
        );
        let mut signature = checkout_row();
        signature["scenario"] = json!("public-signature-edit");
        for (field, count) in [("built", 12), ("expected_built", 12), ("skipped", 28)] {
            signature["outcome"][field] = json!(count);
        }
        parse(&signature).unwrap();
        rejects_from(
            checkout_row(),
            |v| v["fixture"]["edits"][0]["rebuilt"] = json!(2),
            "the fixture's model gives 2",
        );
        rejects_from(
            checkout_row(),
            |v| v["unit_count"] = json!(41),
            "doesn't match the fixture's 40 units",
        );
        rejects_from(
            checkout_row(),
            |v| v["scenario"] = json!("substitution"),
            "can't run on this fixture",
        );
    }

    fn checkout_edits(v: &mut Value) -> &mut Vec<Value> {
        v["fixture"]["edits"].as_array_mut().unwrap()
    }

    // a checkout's model is what its record carries, so a record that names an edit twice or out
    // of order, or counts what an edit can't rebuild, is refused.
    #[test]
    fn a_checkout_fixture_names_each_edit_once_with_a_count_it_can_have() {
        rejects_from(
            checkout_row(),
            |v| checkout_edits(v).swap(0, 1),
            "names each edit at most once",
        );
        rejects_from(
            checkout_row(),
            |v| v["fixture"]["edits"][3]["edit"] = json!("one-function"),
            "names each edit at most once",
        );
        rejects_from(
            checkout_row(),
            |v| v["fixture"]["edits"][3]["rebuilt"] = json!(1),
            "rebuilds 1 of 40 packages",
        );
        rejects_from(
            checkout_row(),
            |v| v["fixture"]["edits"][1]["rebuilt"] = json!(41),
            "rebuilds 41 of 40 packages",
        );
    }

    // an older checkout record can name three edits, without the public-item one. it stays readable
    // for the verdict's comparison, and a scenario for the edit it lacks can't be one of its rows.
    #[test]
    fn a_checkout_record_without_the_public_item_edit_reads_and_runs_only_its_edits() {
        let three = || {
            let mut v = checkout_row();
            checkout_edits(&mut v).remove(2);
            v
        };
        let record = parse(&three()).expect("a three-edit checkout record reads");
        assert_eq!(
            Record::from_json_line(&record.to_json_line()).unwrap(),
            record
        );
        for scenario in ["public-item-edit", "back-to-back-hub-edit"] {
            rejects_from(
                three(),
                |v| v["scenario"] = json!(scenario),
                "can't run on this fixture",
            );
        }
    }

    // a checkout regenerates only from its repository, so validating one without it is an error
    // that says what to pass, never a pass.
    #[test]
    fn a_checkout_is_never_valid_without_its_repository() {
        let error = parse(&checkout_row())
            .unwrap()
            .check_fixture(&Checkouts::default())
            .unwrap_err()
            .to_string();
        assert!(error.contains("--checkout upstream=<dir>"), "{error}");
    }

    #[test]
    fn schema_requires_every_field_including_nullable_ones() {
        let schema = serde_json::to_value(record_schema()).unwrap();
        let required: Vec<&str> = schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        let properties = schema["properties"].as_object().unwrap();
        // the optional ones are those a record written before them lacks, each with a default.
        let optional: Vec<&str> = properties
            .iter()
            .filter(|(name, _)| !required.contains(&name.as_str()))
            .map(|(name, property)| {
                assert!(property.get("default").is_some(), "{name} has no default");
                name.as_str()
            })
            .collect();
        assert_eq!(
            optional,
            [
                "beside_owner",
                "built",
                "conditions",
                "in_process",
                "load",
                "placement",
                "short_memory"
            ]
        );
        for name in [
            "nix",
            "transport",
            "incremental",
            "store_valid_paths",
            "peak_memory_bytes",
        ] {
            assert!(required.contains(&name), "{name} is not required");
            let types = &properties[name];
            assert!(
                types.to_string().contains("null"),
                "{name} doesn't admit null: {types}"
            );
        }
        let crates = &schema["$defs"]["RustWorkspaceParams"]["properties"]["crates"];
        assert_eq!(crates["minimum"], json!(1), "{crates}");
    }
}
