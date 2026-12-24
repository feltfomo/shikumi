//! the bar's verdict: for each set of records, fixture, selection and judged scenario, the cold
//! build included, Shikumi's wall time against Cargo's from the same rounds, and where Shikumi's
//! time went. docs/bench/bar.md, under "The verdict", says what a row holds, how its rounds pair
//! and when it fails.

use std::collections::BTreeMap;

use crate::record::{Cpu, Fixture, LateStep, Outcome, ReadRecord, Record, Scenario, Stretch};

/// whether the bar judges `scenario`: one of the rows a round times.
fn judged(scenario: Scenario) -> bool {
    crate::bar::ROWS.contains(&scenario)
}

/// one candidate's rounds of a row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Side {
    pub median_ns: u64,
    pub min_ns: u64,
    pub max_ns: u64,
    /// the job's CPU over the build, user and system, as a median. it's its own cgroup's and the
    /// daemon's, so both candidates are charged for their work wherever it ran, and for the
    /// daemon's other clients too, as [`crate::measure::charge_daemon`] says. none when a round's
    /// record has no job's CPU.
    pub cpu_median_ns: Option<u64>,
    pub rounds: usize,
}

/// a row's paired differences: in each round both candidates built, one after the other under the
/// same load, Shikumi's wall minus Cargo's. load moves both halves of a pair together, so the
/// pairs' median is what a row is judged on, never the two sides' own medians.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Paired {
    pub median_ns: i64,
    pub min_ns: i64,
    pub max_ns: i64,
}

impl Paired {
    /// the differences of the rounds `pairs`, each Shikumi's wall then Cargo's. none without a
    /// pair. the median of an even count is the lower middle one, as a side's is.
    pub fn of(pairs: &[(u64, u64)]) -> Option<Self> {
        let mut differences: Vec<i64> = pairs
            .iter()
            .map(|&(ours, theirs)| {
                i64::try_from(ours).unwrap_or(i64::MAX) - i64::try_from(theirs).unwrap_or(i64::MAX)
            })
            .collect();
        differences.sort_unstable();
        Some(Self {
            median_ns: *differences.get(differences.len().checked_sub(1)? / 2)?,
            min_ns: *differences.first()?,
            max_ns: *differences.last()?,
        })
    }
}

/// why a row failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// the median of the row's paired differences is above zero: Shikumi was slower than Cargo
    /// in its typical pair.
    SlowerThanCargo,
    /// no round has both candidates' builds, so the row has nothing to be judged on.
    Unpaired,
    /// Shikumi's median is above the last campaign's for the same row.
    SlowerThanLast,
    /// a build of Shikumi's waited for something its trace didn't say: a step late by the
    /// trace's rule, [`shikumi_trace::is_late`], once its worker's wait for a CPU is
    /// taken off.
    Late,
    /// a poll of one of Shikumi's tasks held its worker past the late bound, by
    /// [`shikumi_trace::held`]: a step queued behind that worker could wait the poll out.
    Held,
    /// a record of Shikumi's says nothing of its waits or its critical path, which every record
    /// a current bench writes does. only the last campaign's records, read as the baseline, may
    /// lack them. a record also fails this way when its path crosses a compile or link that
    /// didn't say when its tool ran, so the floor can't be told from the program's own work.
    Unmeasured,
}

/// how a row is judged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// the median of the row's paired differences is below zero, and nothing failed it.
    Met,
    /// the median of the row's paired differences is zero, and nothing failed it.
    Tie,
    /// the first reason the row failed, and any others.
    Failed(Failure, Vec<Failure>),
    /// the row's run placed Shikumi's own directories, which no campaign does, so it's shown for
    /// what it measured and judges nothing: what's placed, and the verdict its numbers give.
    Diagnostic {
        placed: String,
        measured: Box<Verdict>,
    },
}

/// one row of the verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// the label the records were given, such as the environment they were taken in.
    pub records: String,
    /// the Shikumi build the row measured, as [`crate::identity::Built::name`] names it. none
    /// for records that don't say.
    pub candidate: Option<String>,
    pub fixture: String,
    pub selection: String,
    pub scenario: Scenario,
    pub shikumi: Side,
    pub cargo: Side,
    /// Shikumi's side of the same row in the last campaign, if it had one.
    pub last: Option<Side>,
    /// rounds Shikumi's wall time was lower in, of the rounds both candidates built.
    pub wins: usize,
    pub pairs: usize,
    /// the paired differences the row is judged on. none for a row with no pair.
    pub paired: Option<Paired>,
    pub verdict: Verdict,
    /// the critical path of Shikumi's median round, by what it was spent on: what's
    /// [`shikumi_trace::Critical::floor`] is its floor, and the rest its gap.
    pub path: Vec<Stretch>,
    /// the version the median round's record was read at, which says what its path's waits mean.
    pub path_read: ReadRecord,
    /// each step of Shikumi's builds past the late bound, late by the trace's rule or not, with
    /// the round it was in.
    pub late: Vec<(u32, LateStep)>,
    /// each poll of Shikumi's builds that held its worker past the late bound, with the round it
    /// was in. any that [`crate::record::HeldPoll::fails`] says fails the row.
    pub held: Vec<(u32, crate::record::HeldPoll)>,
    /// for a row in a copy of its own, its control's Shikumi side from the same records and
    /// candidate, where they measured it. the control is the row's scenario's.
    pub control: Option<Side>,
}

impl Row {
    /// whether Shikumi's rounds of the row spread wider than Cargo's of the same rounds: a row
    /// whose spread isn't the load both met is broken down by its parts, never averaged away.
    pub fn spread_wider(&self) -> bool {
        self.shikumi.max_ns - self.shikumi.min_ns > self.cargo.max_ns - self.cargo.min_ns
    }

    /// the row's steps late by the trace's rule, which fail it.
    pub fn late_steps(&self) -> impl Iterator<Item = &(u32, LateStep)> {
        self.late.iter().filter(|(_, step)| step.is_late())
    }

    /// the workers' wait for a CPU across every step past the bound, which the rule took
    /// off their lateness.
    pub fn cpu_wait_ns(&self) -> u64 {
        self.late
            .iter()
            .filter_map(|(_, step)| step.cpu_wait_ns)
            .sum()
    }

    /// the compiler's and the linker's own time along the median round's critical path.
    pub fn floor_ns(&self) -> u64 {
        self.path
            .iter()
            .filter(|stretch| stretch.on.floor())
            .map(|stretch| stretch.ns)
            .sum()
    }

    /// the compile and link programs' own work around their tools along the median round's
    /// critical path: the builder's share of each compile span the path crosses.
    pub fn around_tools_ns(&self) -> u64 {
        self.path
            .iter()
            .filter(|stretch| {
                matches!(
                    stretch.on.current(),
                    Some(shikumi_trace::Critical::Step {
                        step: shikumi_trace::Step::Compile | shikumi_trace::Step::Link
                    })
                )
            })
            .map(|stretch| stretch.ns)
            .sum()
    }

    /// what along the median round's critical path is neither the compiler, the linker, nor a
    /// full resource: each one a finding.
    pub fn findings(&self) -> impl Iterator<Item = &Stretch> {
        self.path.iter().filter(|stretch| stretch.on.finding())
    }
}

/// what a row's records are grouped by: their label, fixture, selection and scenario. a placed
/// build is a candidate of its own in the row, by [`candidate`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    records: String,
    fixture: String,
    selection: String,
    scenario: Scenario,
}

/// the Shikumi build `built` placed as `placement` says, as [`crate::placement::candidate`]
/// names it: the layout Shikumi makes and a placed build of the same checkout are two candidates
/// of one row, each paired with the row's Cargo builds.
fn candidate(
    built: Option<&crate::identity::Built>,
    placement: Option<&crate::placement::Placement>,
) -> Option<String> {
    built.map(|built| crate::placement::candidate(built, placement))
}

/// one record as the verdict reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Measured {
    key: Key,
    cargo: bool,
    /// the Shikumi build a Shikumi record measured. a run can time two builds beside one Cargo,
    /// so each is a row of its own, every one paired with that Cargo's builds. none for Cargo's.
    candidate: Option<String>,
    /// what the Shikumi build placed, which makes its row a diagnostic. none for the layout
    /// Shikumi makes, and for Cargo's.
    placed: Option<String>,
    /// the file the record was read from. a round pairs two builds of one job, so rounds of two
    /// jobs of the same row, such as a cell split across two runs, are never paired with each
    /// other, whatever their numbers.
    job: u32,
    round: u32,
    wall_ns: u64,
    cpu_ns: Option<u64>,
    /// none from a record that says nothing of them, as Cargo's and the last campaign's don't.
    late: Option<Vec<LateStep>>,
    /// none from a record that says nothing of them, as Cargo's and one from before they were
    /// named don't.
    held: Option<Vec<crate::record::HeldPoll>>,
    path: Option<Vec<Stretch>>,
    read: ReadRecord,
    conditions: Option<crate::record::Conditions>,
    /// what the rest of the machine ran over the build, from the record's CPU.
    outside_ns: Option<u64>,
}

impl Measured {
    /// `record` as the verdict reads it, from the set labelled `label` and the job's file
    /// numbered `job`. none for a scenario the bar doesn't judge.
    pub fn of(label: &str, job: u32, record: &Record) -> Option<Self> {
        let scenario = record.scenario();
        if !judged(scenario) {
            return None;
        }
        let selection = record
            .selection()
            .map(|selection| selection.as_str().to_owned())
            .unwrap_or_else(|| "none".to_owned());
        let (late, held, path) = match record.outcome() {
            Outcome::Build {
                late,
                held,
                critical_path,
                ..
            } => (late.clone(), held.clone(), critical_path.clone()),
            _ => (None, None, None),
        };
        let cargo = record.candidate().mechanism == crate::record::Mechanism::Cargo;
        Some(Self {
            key: Key {
                records: label.to_owned(),
                fixture: fixture_name(record.fixture()),
                selection,
                scenario,
            },
            cargo,
            candidate: match cargo {
                true => None,
                false => candidate(record.built(), record.placement()),
            },
            placed: match cargo {
                true => None,
                false => record
                    .placement()
                    .map(crate::placement::Placement::describe),
            },
            job,
            round: record.iteration(),
            wall_ns: record.wall_time_ns(),
            cpu_ns: counted(record.cpu()),
            late,
            held,
            path,
            read: record.read_version(),
            conditions: record.conditions().copied(),
            outside_ns: record.cpu().outside_ns(),
        })
    }
}

/// a record's CPU as the verdict counts it, the job's, whichever scope the record carries.
fn counted(cpu: &Cpu) -> Option<u64> {
    cpu.job().map(|job| job.user_ns + job.system_ns)
}

/// a round: its job and its number in the job.
type Round = (u32, u32);

/// per row and Shikumi candidate, per round: the candidate's record and Cargo's. a round's Cargo
/// build pairs with each candidate's build of the same round, and a candidate's only ever with
/// Cargo's, never with another candidate's.
type Rounds<'a> =
    BTreeMap<(Key, Option<String>), BTreeMap<Round, (Option<&'a Measured>, Option<&'a Measured>)>>;

fn grouped(measured: &[Measured]) -> Rounds<'_> {
    let mut grouped: Rounds<'_> = BTreeMap::new();
    for one in measured.iter().filter(|one| !one.cargo) {
        grouped
            .entry((one.key.clone(), one.candidate.clone()))
            .or_default()
            .entry((one.job, one.round))
            .or_default()
            .0 = Some(one);
    }
    // each of a row's candidates is paired with every Cargo build of the row, those of rounds the
    // candidate missed included, which leave the row's Cargo side whole and its pairs short.
    for one in measured.iter().filter(|one| one.cargo) {
        for ((key, _), rounds) in grouped.iter_mut() {
            if *key == one.key {
                rounds.entry((one.job, one.round)).or_default().1 = Some(one);
            }
        }
    }
    grouped
}

/// the rows of `measured`, in label, fixture, selection, scenario and candidate order, each
/// beside its row in `last`, the last campaign's records. the last campaign is one candidate's,
/// so its row is found by everything but the candidate.
pub fn rows(measured: &[Measured], last: &[Measured]) -> Vec<Row> {
    let mut last_rounds: BTreeMap<&Key, Vec<&Measured>> = BTreeMap::new();
    for one in last.iter().filter(|one| !one.cargo) {
        last_rounds.entry(&one.key).or_default().push(one);
    }
    let last: BTreeMap<Key, Side> = last_rounds
        .into_iter()
        .filter_map(|(key, rounds)| Some((key.clone(), side(&rounds)?)))
        .collect();
    let mut rows = Vec::new();
    for ((key, candidate), rounds) in grouped(measured) {
        let ours: Vec<&Measured> = rounds.values().filter_map(|round| round.0).collect();
        let theirs: Vec<&Measured> = rounds.values().filter_map(|round| round.1).collect();
        let (Some(shikumi), Some(cargo)) = (side(&ours), side(&theirs)) else {
            continue;
        };
        let paired: Vec<(u64, u64)> = rounds
            .values()
            .filter_map(|round| Some((round.0?.wall_ns, round.1?.wall_ns)))
            .collect();
        let late: Vec<(u32, LateStep)> = ours
            .iter()
            .flat_map(|one| {
                one.late
                    .iter()
                    .flatten()
                    .map(|step| (one.round, step.clone()))
            })
            .collect();
        // a candidate's name holds its placement, so every round of its row placed the same. the
        // last campaign measured the layout Shikumi makes, so a placed row has no last row.
        let placed = ours.first().and_then(|one| one.placed.clone());
        let previous = match placed {
            Some(_) => None,
            None => last.get(&key).cloned(),
        };
        let differences = Paired::of(&paired);
        let mut failures = Vec::new();
        match differences {
            Some(differences) if differences.median_ns > 0 => {
                failures.push(Failure::SlowerThanCargo);
            }
            Some(_) => {}
            None => failures.push(Failure::Unpaired),
        }
        if previous
            .as_ref()
            .is_some_and(|previous| shikumi.median_ns > previous.median_ns)
        {
            failures.push(Failure::SlowerThanLast);
        }
        if late.iter().any(|(_, step)| step.is_late()) {
            failures.push(Failure::Late);
        }
        let held: Vec<(u32, crate::record::HeldPoll)> = ours
            .iter()
            .flat_map(|one| {
                one.held
                    .iter()
                    .flatten()
                    .map(|poll| (one.round, poll.clone()))
            })
            .collect();
        if held.iter().any(|(_, poll)| poll.fails()) {
            failures.push(Failure::Held);
        }
        // a compile or link on the path that didn't say when its tool ran can't be held to the
        // floor, so its row isn't measured either.
        let untimed = |one: &&Measured| {
            one.path.iter().flatten().any(|stretch| {
                matches!(
                    stretch.on.current(),
                    Some(shikumi_trace::Critical::Untimed { .. })
                )
            })
        };
        if ours
            .iter()
            .any(|one| one.late.is_none() || one.path.is_none() || untimed(one))
        {
            failures.push(Failure::Unmeasured);
        }
        let mut failures = failures.into_iter();
        let tied = differences.is_some_and(|differences| differences.median_ns == 0);
        let measured = match (failures.next(), tied) {
            (Some(first), _) => Verdict::Failed(first, failures.collect()),
            (None, true) => Verdict::Tie,
            (None, false) => Verdict::Met,
        };
        let Key {
            records,
            fixture,
            selection,
            scenario,
        } = key;
        let verdict = match placed {
            Some(placed) => Verdict::Diagnostic {
                placed,
                measured: Box::new(measured),
            },
            None => measured,
        };
        rows.push(Row {
            records,
            candidate,
            fixture,
            selection,
            scenario,
            path: median_round(&ours).path.clone().unwrap_or_default(),
            path_read: median_round(&ours).read,
            shikumi,
            cargo,
            last: previous,
            wins: paired.iter().filter(|(ours, theirs)| ours < theirs).count(),
            pairs: paired.len(),
            paired: differences,
            verdict,
            late,
            held,
            control: None,
        });
    }
    // a row's control is found among the same records' rows, once all of them are made.
    let sides: Vec<(Scenario, Side, usize)> = rows
        .iter()
        .enumerate()
        .map(|(at, row)| (row.scenario, row.shikumi.clone(), at))
        .collect();
    let same = |a: &Row, b: &Row| {
        (&a.records, &a.candidate, &a.fixture, &a.selection)
            == (&b.records, &b.candidate, &b.fixture, &b.selection)
    };
    let controls: Vec<Option<Side>> = rows
        .iter()
        .map(|row| {
            let control = row.scenario.control()?;
            sides
                .iter()
                .find(|(scenario, _, at)| *scenario == control && same(&rows[*at], row))
                .map(|(_, side, _)| side.clone())
        })
        .collect();
    for (row, control) in rows.iter_mut().zip(controls) {
        row.control = control;
    }
    rows
}

/// the machine through each round of `measured`, over every build of both candidates in it: the
/// most load and the least memory available and swap free as any build started, and what
/// swapped and how long the machine's tasks all stalled on memory and on I/O across its builds.
/// a round none of whose records say is left out.
pub fn render_conditions(measured: &[Measured]) -> String {
    let mut rounds: BTreeMap<(&str, u32, u32), Vec<&Measured>> = BTreeMap::new();
    for one in measured.iter().filter(|one| one.conditions.is_some()) {
        rounds
            .entry((one.key.records.as_str(), one.job, one.round))
            .or_default()
            .push(one);
    }
    use crate::table::{Align, Table};
    let mut columns = vec![
        ("records", Align::Left),
        ("job", Align::Right),
        ("round", Align::Right),
        ("builds", Align::Right),
    ];
    columns.extend(COLUMNS.iter().map(|column| (column.heading, Align::Right)));
    let mut table = Table::new(&columns);
    for ((records, job, round), builds) in &rounds {
        let mut row = vec![
            (*records).to_owned(),
            job.to_string(),
            round.to_string(),
            builds.len().to_string(),
        ];
        row.extend(COLUMNS.iter().map(|column| (column.cell)(builds)));
        table.row(row);
    }
    table.render()
}

/// one column of [`render_conditions`]' table: its heading, and its cell for a round's builds,
/// each of which has conditions.
struct Column {
    heading: &'static str,
    cell: fn(&[&Measured]) -> String,
}

/// the conditions every build of a round has.
fn conditions<'a>(builds: &'a [&Measured]) -> impl Iterator<Item = &'a crate::record::Conditions> {
    builds.iter().filter_map(|one| one.conditions.as_ref())
}

fn gib(bytes: u64) -> String {
    format!("{:.1}", bytes as f64 / f64::from(1u32 << 30))
}

/// a stall's full time summed over the builds, or why it isn't there.
fn full_stall(
    builds: &[&Measured],
    which: fn(&crate::record::Conditions) -> Option<crate::record::Stall>,
) -> String {
    let full: Option<u64> = conditions(builds)
        .map(|one| which(one).map(|stall| stall.full_us))
        .sum();
    full.map_or_else(
        || "not read".to_owned(),
        |us| format!("{:.3}", us as f64 / 1e6),
    )
}

const COLUMNS: [Column; 6] = [
    Column {
        heading: "outside cores",
        // the rest of the machine's CPU over the builds against their walls: the outside load
        // both candidates met, the job's own cgroup and the daemon's left out.
        cell: |builds| {
            let outside: Option<u64> = builds.iter().map(|one| one.outside_ns).sum();
            let wall: u64 = builds.iter().map(|one| one.wall_ns).sum();
            outside.map_or_else(
                || "not read".to_owned(),
                |ns| format!("{:.2}", ns as f64 / wall.max(1) as f64),
            )
        },
    },
    Column {
        heading: "least available GiB",
        // the least read while each build ran: one build's start and end can both have room
        // around a dip between them. a record from before the reading was taken says nothing.
        cell: |builds| {
            let least: Option<Vec<u64>> = conditions(builds)
                .map(|one| one.memory_available_least_bytes)
                .collect();
            least
                .and_then(|least| least.into_iter().min())
                .map_or_else(|| "not read".to_owned(), gib)
        },
    },
    Column {
        heading: "least swap free GiB",
        cell: |builds| {
            gib(conditions(builds)
                .map(|one| one.swap_free_bytes)
                .min()
                .unwrap_or(0))
        },
    },
    Column {
        heading: "pages swapped in/out",
        cell: |builds| {
            let (pages_in, pages_out) = conditions(builds).fold((0, 0), |(a, b), one| {
                (a + one.swapped_in_pages, b + one.swapped_out_pages)
            });
            format!("{pages_in}/{pages_out}")
        },
    },
    Column {
        heading: "memory full stall s",
        cell: |builds| full_stall(builds, |one| one.memory_stall),
    },
    Column {
        heading: "I/O full stall s",
        cell: |builds| full_stall(builds, |one| one.io_stall),
    },
];

/// two Shikumi candidates of one row, compared within the rounds both built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Between {
    pub records: String,
    pub fixture: String,
    pub selection: String,
    pub scenario: Scenario,
    /// the candidate whose wall each difference starts from, and the one subtracted.
    pub first: String,
    pub second: String,
    /// `first`'s wall minus `second`'s, in each round both built.
    pub paired: Paired,
    pub pairs: usize,
}

/// each pair of Shikumi candidates that share a row, in name order, paired within each round
/// both built: a diagnostic of how they differ under the same load, which judges neither. a row's
/// verdict is each candidate's against Cargo.
pub fn between(measured: &[Measured]) -> Vec<Between> {
    let mut rows: BTreeMap<&Key, BTreeMap<&String, BTreeMap<Round, u64>>> = BTreeMap::new();
    for one in measured.iter().filter(|one| !one.cargo) {
        if let Some(candidate) = &one.candidate {
            rows.entry(&one.key)
                .or_default()
                .entry(candidate)
                .or_default()
                .insert((one.job, one.round), one.wall_ns);
        }
    }
    let mut between = Vec::new();
    for (key, candidates) in rows {
        let candidates: Vec<(&&String, &BTreeMap<Round, u64>)> = candidates.iter().collect();
        for (at, (first, ours)) in candidates.iter().enumerate() {
            for (second, theirs) in &candidates[at + 1..] {
                let pairs: Vec<(u64, u64)> = ours
                    .iter()
                    .filter_map(|(round, wall)| Some((*wall, *theirs.get(round)?)))
                    .collect();
                let Some(paired) = Paired::of(&pairs) else {
                    continue;
                };
                between.push(Between {
                    records: key.records.clone(),
                    fixture: key.fixture.clone(),
                    selection: key.selection.clone(),
                    scenario: key.scenario,
                    first: (**first).clone(),
                    second: (**second).clone(),
                    paired,
                    pairs: pairs.len(),
                });
            }
        }
    }
    between
}

/// [`between`]'s comparisons as a table.
pub fn render_between(between: &[Between]) -> String {
    use crate::table::{Align, Table};
    let signed = |ns: i64| format!("{:+.2}", ns as f64 / 1e9);
    let mut table = Table::new(&[
        ("row", Align::Left),
        ("first", Align::Left),
        ("second", Align::Left),
        ("first against second, paired", Align::Left),
        ("paired min to max (s)", Align::Right),
        ("rounds", Align::Right),
    ]);
    for one in between {
        table.row(vec![
            format!(
                "{} {} {} {}",
                one.records,
                one.fixture,
                one.selection,
                one.scenario.name()
            ),
            one.first.clone(),
            one.second.clone(),
            against(Some(&one.paired)),
            format!(
                "{} to {}",
                signed(one.paired.min_ns),
                signed(one.paired.max_ns)
            ),
            one.pairs.to_string(),
        ]);
    }
    table.render()
}

/// the round whose wall time is the side's median, as [`median`] takes it.
fn median_round<'a>(rounds: &[&'a Measured]) -> &'a Measured {
    let mut sorted = rounds.to_vec();
    sorted.sort_by_key(|one| one.wall_ns);
    sorted[(sorted.len() - 1) / 2]
}

/// a side's figures from its rounds' walls and job CPUs, if it has any.
fn side(rounds: &[&Measured]) -> Option<Side> {
    let mut walls: Vec<u64> = rounds.iter().map(|one| one.wall_ns).collect();
    let cpus: Option<Vec<u64>> = rounds.iter().map(|one| one.cpu_ns).collect();
    walls.sort_unstable();
    Some(Side {
        median_ns: median(&walls)?,
        min_ns: *walls.first()?,
        max_ns: *walls.last()?,
        cpu_median_ns: cpus.and_then(|mut cpus| {
            cpus.sort_unstable();
            median(&cpus)
        }),
        rounds: walls.len(),
    })
}

/// the median of sorted values, the lower middle one of an even count.
pub(crate) fn median(sorted: &[u64]) -> Option<u64> {
    sorted.get(sorted.len().checked_sub(1)? / 2).copied()
}

/// a fixture's name in a row: what it's made from, not the seed or salt a campaign gives it, so
/// the same fixture names the same row in every campaign.
fn fixture_name(fixture: &Fixture) -> String {
    match fixture {
        Fixture::RustWorkspace { parameters, .. } => {
            let p = parameters;
            let mut name = format!(
                "workspace {}/{}/{}/{}/{}/{}",
                p.crates,
                p.depth,
                p.dependencies_per_crate,
                p.modules_per_crate,
                p.functions_per_module,
                p.generic_percent.get()
            );
            if let Some(large) = &p.large_crate {
                name.push_str(&format!(
                    " large {}/{}/{}",
                    large.modules, large.functions_per_module, large.dependencies
                ));
            }
            name
        }
        Fixture::Overhead { units, .. } => format!("overhead of {units}"),
        Fixture::Checkout { label, .. } => label.as_str().to_owned(),
    }
}

/// what a stretch of a critical path was spent on, as the verdict names it.
fn named(stretch: &Stretch) -> String {
    let on = match stretch.on {
        crate::retired::OnPath::Current(on) => on,
        crate::retired::OnPath::Retired(crate::retired::RetiredCritical::Step { step }) => {
            return step.as_str().to_owned();
        }
        crate::retired::OnPath::Retired(crate::retired::RetiredCritical::Held {
            resource,
            activity,
        }) => return format!("waiting for {} behind {activity}", resource.as_str()),
        crate::retired::OnPath::Retired(crate::retired::RetiredCritical::Queued { resource }) => {
            return format!("waiting for {} with no holder recorded", resource.as_str());
        }
    };
    match on {
        shikumi_trace::Critical::Startup => "the command starting up".to_owned(),
        shikumi_trace::Critical::Step { step } => step.as_str().to_owned(),
        shikumi_trace::Critical::Tool { step } => format!("the tool of {}", step.as_str()),
        shikumi_trace::Critical::Untimed { step } => {
            format!("{} whose tool's run wasn't said", step.as_str())
        }
        shikumi_trace::Critical::Held { resource, activity } => {
            format!("waiting for {} behind {activity}", resource.as_str())
        }
        shikumi_trace::Critical::Queued { resource } => {
            format!("waiting for {} with no holder recorded", resource.as_str())
        }
        shikumi_trace::Critical::Unasked => {
            "before asking for the next resource it waited on".to_owned()
        }
        shikumi_trace::Critical::Between => "the runtime between steps".to_owned(),
        shikumi_trace::Critical::Waited { on } => format!("waiting on a {on} the trace records"),
        shikumi_trace::Critical::Polled => {
            "a busy poll that ran or was off its CPU, past its own work".to_owned()
        }
        shikumi_trace::Critical::Unrecorded => "waiting for what no trace says".to_owned(),
        shikumi_trace::Critical::Ended => "after the last step".to_owned(),
        shikumi_trace::Critical::Written => "writing the build's trace".to_owned(),
        shikumi_trace::Critical::Report => "the command's report".to_owned(),
        shikumi_trace::Critical::Exit => "the command's teardown and exit".to_owned(),
    }
}

/// a verdict as its row's cell shows it.
impl Failure {
    /// the reason in a few words, as a table cell names it.
    fn name(self) -> &'static str {
        match self {
            Self::SlowerThanCargo => "slower than Cargo",
            Self::Unpaired => "unpaired",
            Self::SlowerThanLast => "slower than last",
            Self::Late => "late",
            Self::Held => "held",
            Self::Unmeasured => "unmeasured",
        }
    }

    /// the reason as a sentence says it.
    fn words(self) -> &'static str {
        match self {
            Self::SlowerThanCargo => "Shikumi was slower than Cargo in its typical round",
            Self::Unpaired => "no round had both tools' builds to pair",
            Self::SlowerThanLast => "Shikumi's median was slower than the last campaign's",
            Self::Late => "a step of Shikumi's started late with nothing in its trace to say why",
            Self::Held => "a poll of Shikumi's held its worker past the late bound",
            Self::Unmeasured => {
                "a record of Shikumi's doesn't say what its build waited on, so its floor can't be \
                 told from its own work"
            }
        }
    }
}

fn shown(verdict: &Verdict) -> String {
    match verdict {
        Verdict::Failed(first, rest) => {
            let all: Vec<&str> = std::iter::once(first)
                .chain(rest)
                .map(|failure| failure.name())
                .collect();
            format!("failed: {}", all.join(", "))
        }
        Verdict::Diagnostic { placed, measured } => {
            format!(
                "diagnostic, {placed} placed; as measured: {}",
                shown(measured)
            )
        }
        Verdict::Met => "met".to_owned(),
        Verdict::Tie => "tie".to_owned(),
    }
}

/// a row as the verdict's tables and sentences name it.
fn row_name(row: &Row) -> String {
    format!(
        "{} {} {} {}",
        row.records,
        row.fixture,
        row.selection,
        row.scenario.name()
    )
}

/// Shikumi's paired difference from Cargo, as a reader says it: which way, and by how much.
fn against(paired: Option<&Paired>) -> String {
    match paired {
        None => "not paired".to_owned(),
        Some(paired) if paired.median_ns == 0 => "the same".to_owned(),
        Some(paired) => {
            let by = crate::table::seconds(paired.median_ns.unsigned_abs());
            match paired.median_ns > 0 {
                true => format!("slower by {by} s"),
                false => format!("faster by {by} s"),
            }
        }
    }
}

/// the verdict's opening: how many rows met the bar, failed and tied, then each row that failed,
/// why and by how much.
fn opening(rows: &[Row]) -> String {
    use crate::table::seconds;
    let judged = |row: &&Row| !matches!(row.verdict, Verdict::Diagnostic { .. });
    let count = |wanted: fn(&Verdict) -> bool| {
        rows.iter()
            .filter(judged)
            .filter(|row| wanted(&row.verdict))
            .count()
    };
    let diagnostic = rows.len() - rows.iter().filter(judged).count();
    let mut out = format!(
        "The verdict over {} row(s): {} met the bar, {} failed and {} tied{}.",
        rows.len() - diagnostic,
        count(|verdict| matches!(verdict, Verdict::Met)),
        count(|verdict| matches!(verdict, Verdict::Failed(..))),
        count(|verdict| matches!(verdict, Verdict::Tie)),
        match diagnostic {
            0 => String::new(),
            n => format!("; {n} more placed Shikumi's own directories, so judge nothing"),
        }
    );
    for row in rows {
        let Verdict::Failed(first, rest) = &row.verdict else {
            continue;
        };
        // a row's held polls are counted apart by whether their readings leave each surely past
        // the bound, so a row failed by unsure ones alone shows as that.
        let past = row
            .held
            .iter()
            .filter(|(_, poll)| poll.holding() == Some(shikumi_trace::Holding::Past))
            .count();
        let failing = row.held.iter().filter(|(_, poll)| poll.fails()).count();
        let unsure = failing - past;
        let why: Vec<String> = std::iter::once(first)
            .chain(rest)
            .map(|failure| match failure {
                Failure::Held => format!("{}: {past} past it, {unsure} unsure", failure.words()),
                _ => failure.words().to_owned(),
            })
            .collect();
        out.push_str(&format!(
            "\n\n{} failed: {}. Shikumi's median was {} s against Cargo's {} s, {} in its \
             typical round.",
            row_name(row),
            why.join("; "),
            seconds(row.shikumi.median_ns),
            seconds(row.cargo.median_ns),
            against(row.paired.as_ref())
        ));
    }
    crate::table::wrap(&out)
}

/// the rows as a markdown table, then each row's steps past the late bound: how many are late by
/// the trace's rule beside how many the bound alone counts, the workers' wait for a CPU
/// across them on its own line, and each step, marked where its wait for a CPU kept it from
/// being late. then each row's gap above its floor by what it was spent on, its findings named.
pub fn render(rows: &[Row]) -> String {
    use crate::table::{Align, Table};
    let seconds = crate::table::seconds;
    let cpu_seconds = |ns: Option<u64>| ns.map_or_else(|| "not measured".to_owned(), seconds);
    // the table a person reads the verdict by, then every other figure of each row in a second.
    let mut verdicts = Table::new(&[
        ("row", Align::Left),
        ("candidate", Align::Left),
        ("Shikumi (s)", Align::Right),
        ("Cargo (s)", Align::Right),
        ("against Cargo, paired", Align::Left),
        ("rounds won", Align::Right),
        ("verdict", Align::Left),
    ]);
    let mut figures = Table::new(&[
        ("row", Align::Left),
        ("candidate", Align::Left),
        ("Shikumi min-max (s)", Align::Right),
        ("Shikumi CPU (s)", Align::Right),
        ("floor (s)", Align::Right),
        ("around the tools (s)", Align::Right),
        ("Cargo min-max (s)", Align::Right),
        ("Cargo CPU (s)", Align::Right),
        ("last median (s)", Align::Right),
        ("last CPU (s)", Align::Right),
        ("paired min to max (s)", Align::Right),
    ]);
    let mut failed = String::new();
    let mut gaps = String::new();
    let mut controls = String::new();
    let mut spreads = String::new();
    for row in rows {
        let scenario = row.scenario.name();
        let candidate = row.candidate.as_deref().unwrap_or("unnamed");
        let named_row = format!(
            "{} {candidate} {} {} {scenario}",
            row.records, row.fixture, row.selection
        );
        let (last, last_cpu) = match &row.last {
            Some(last) => (seconds(last.median_ns), cpu_seconds(last.cpu_median_ns)),
            None => ("not measured".to_owned(), "not measured".to_owned()),
        };
        let signed = |ns: i64| format!("{:+.2}", ns as f64 / 1e9);
        let range = |side: &Side| format!("{}-{}", seconds(side.min_ns), seconds(side.max_ns));
        verdicts.row(vec![
            row_name(row),
            candidate.to_owned(),
            seconds(row.shikumi.median_ns),
            seconds(row.cargo.median_ns),
            against(row.paired.as_ref()),
            format!("{} of {}", row.wins, row.pairs),
            shown(&row.verdict),
        ]);
        figures.row(vec![
            row_name(row),
            candidate.to_owned(),
            range(&row.shikumi),
            cpu_seconds(row.shikumi.cpu_median_ns),
            seconds(row.floor_ns()),
            seconds(row.around_tools_ns()),
            range(&row.cargo),
            cpu_seconds(row.cargo.cpu_median_ns),
            last,
            last_cpu,
            row.paired.as_ref().map_or_else(
                || "none".to_owned(),
                |paired| format!("{} to {}", signed(paired.min_ns), signed(paired.max_ns)),
            ),
        ]);
        if let Some(control) = row.scenario.control() {
            let worst = |side: &Side| {
                format!(
                    "median {} s, worst {} s",
                    seconds(side.median_ns),
                    seconds(side.max_ns)
                )
            };
            controls.push_str(&match &row.control {
                Some(side) => format!(
                    "- {named_row}: {}; its control {}: {}; Cargo's worst {} s\n",
                    worst(&row.shikumi),
                    control.name(),
                    worst(side),
                    seconds(row.cargo.max_ns)
                ),
                None => format!(
                    "- {named_row}: {}; its control {} wasn't measured in these records\n",
                    worst(&row.shikumi),
                    control.name()
                ),
            });
        }
        if row.spread_wider() {
            spreads.push_str(&format!(
                "- {named_row}: Shikumi {} s from its fastest round to its slowest, Cargo {} s\n",
                seconds(row.shikumi.max_ns - row.shikumi.min_ns),
                seconds(row.cargo.max_ns - row.cargo.min_ns)
            ));
        }
        if !row.late.is_empty() {
            failed.push_str(&format!(
                "- {named_row}: {} late steps, of {} past the bound before each one's wait for a \
                 CPU is taken off\n- {named_row}: {:.3} ms of those steps' lateness waiting for \
                 a CPU\n",
                row.late_steps().count(),
                row.late.len(),
                row.cpu_wait_ns() as f64 / 1e6,
            ));
        }
        for (round, late) in &row.late {
            let wait = match late.cpu_wait_ns {
                Some(ns) => format!(", {:.3} ms of it waiting for a CPU", ns as f64 / 1e6),
                None => ", its wait for a CPU not recorded".to_owned(),
            };
            let judged = match late.is_late() {
                true => "",
                false => "; not late once its wait for a CPU is taken off",
            };
            failed.push_str(&format!(
                "- {named_row}, round {round}: {} of {} {:?} {:.3} ms late{wait}{judged}\n",
                late.step.as_str(),
                late.unit.as_ref().map_or("the build", |unit| unit.as_str()),
                late.what,
                late.by_ns as f64 / 1e6,
            ));
        }
        let unended = row
            .held
            .iter()
            .filter(|(_, poll)| poll.holding() == Some(shikumi_trace::Holding::Waiting))
            .count();
        if unended > 0 {
            failed.push_str(&format!(
                "- {named_row}: {unended} poll{} still under way past the late bound as its trace \
                 ended, which a wait for a CPU could account for\n",
                if unended == 1 { " was" } else { "s were" }
            ));
        }
        for (round, poll) in &row.held {
            let site = shikumi_trace::WakeSite::named(poll.site.as_ref());
            let cpu = poll.cpu_wait.map_or_else(String::new, |wait| {
                format!(
                    ", {:.3} to {:.3} ms of it waiting for a CPU",
                    wait.least_ns() as f64 / 1e6,
                    wait.most_ns() as f64 / 1e6
                )
            });
            // a poll its readings can't tell from a wait for a CPU fails its row as one past the
            // bound does, and says so.
            let unsure = match poll.holding() {
                Some(shikumi_trace::Holding::Past) => "",
                Some(shikumi_trace::Holding::Unsure) | None => ", unsure whether past the bound",
                Some(shikumi_trace::Holding::Waiting) => {
                    ", still under way as its trace ended, when its worker may have been waiting \
                     for a CPU, so it fails nothing"
                }
            };
            failed.push_str(&format!(
                "- {named_row}, round {round}: a poll of the task spawned at {site} held its \
                 worker {:.3} ms{cpu}{unsure}\n",
                poll.held_ns as f64 / 1e6,
            ));
        }
        let gap: Vec<String> = row
            .path
            .iter()
            .filter(|stretch| !stretch.on.floor())
            .map(|stretch| {
                let finding = match stretch.on.finding() {
                    true => ", a finding",
                    false => "",
                };
                format!(
                    "{} {:.3} ms{finding}",
                    named(stretch),
                    stretch.ns as f64 / 1e6
                )
            })
            .collect();
        if !gap.is_empty() {
            let read = if row.path_read == ReadRecord::CURRENT {
                String::new()
            } else {
                let older = row.path_read;
                format!(" (a {older} record: {})", older.meaning())
            };
            gaps.push_str(&format!(
                "- {named_row}: {} s above its {} s floor: {}{read}\n",
                seconds(row.shikumi.median_ns.saturating_sub(row.floor_ns())),
                seconds(row.floor_ns()),
                gap.join("; ")
            ));
        }
    }
    let mut out = opening(rows);
    out.push_str("\nEach row's verdict, against Cargo's medians in the same rounds:\n\n");
    out.push_str(&verdicts.render());
    out.push_str("\nEach row's other figures:\n\n");
    out.push_str(&figures.render());
    if !failed.is_empty() {
        out.push_str(
            "\nsteps past the late bound, late where what's left once their wait for a CPU is \
             taken off passes it:\n\n",
        );
        out.push_str(&failed);
    }
    if !gaps.is_empty() {
        out.push_str("\nthe gap above the floor on each median round's critical path:\n\n");
        out.push_str(&gaps);
    }
    if !controls.is_empty() {
        out.push_str("\neach row in a copy of its own beside its control, Shikumi's sides:\n\n");
        out.push_str(&controls);
    }
    if !spreads.is_empty() {
        out.push_str(
            "\nrows whose Shikumi rounds spread wider than Cargo's in the same rounds, each to be \
             broken down by its parts:\n\n",
        );
        out.push_str(&spreads);
    }
    out.push_str(&crate::table::Terms::Verdict.line());
    out
}

/// one counted build as the verdict reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CountedBuild {
    key: Key,
    cargo: bool,
    /// the Shikumi build counted, as a row names it. none for Cargo's.
    candidate: Option<String>,
    built: u32,
    operations: crate::counts::Operations,
}

impl CountedBuild {
    /// `counted` as the verdict reads it, from the set labelled `label`. none for a scenario the
    /// bar doesn't judge.
    pub fn of(label: &str, counted: &crate::counts::Counted) -> Option<Self> {
        if !judged(counted.scenario) {
            return None;
        }
        let cargo = counted.candidate.mechanism == crate::record::Mechanism::Cargo;
        Some(Self {
            key: Key {
                records: label.to_owned(),
                fixture: fixture_name(&counted.fixture),
                selection: counted.selection.as_str().to_owned(),
                scenario: counted.scenario,
            },
            cargo,
            candidate: match cargo {
                true => None,
                false => candidate(counted.checkout.as_ref(), counted.placement.as_ref()),
            },
            built: counted.built,
            operations: counted.operations.clone(),
        })
    }
}

/// each row's operations, Cargo's beside each Shikumi candidate's, as each counted round's median
/// and per crate the scenario builds, a line per operation either side made.
pub fn render_counts(counted: &[CountedBuild]) -> String {
    use shikumi_sandbox::count::Operation;
    type Sides<'a> = (
        Vec<&'a CountedBuild>,
        BTreeMap<Option<&'a String>, Vec<&'a CountedBuild>>,
    );
    let mut rows: BTreeMap<&Key, Sides<'_>> = BTreeMap::new();
    for build in counted {
        let row = rows.entry(&build.key).or_default();
        match build.cargo {
            true => row.0.push(build),
            false => row
                .1
                .entry(build.candidate.as_ref())
                .or_default()
                .push(build),
        }
    }
    use crate::table::{Align, Table};
    let mut table = Table::new(&[
        ("row", Align::Left),
        ("candidate", Align::Left),
        ("operation", Align::Left),
        ("Cargo", Align::Right),
        ("per crate", Align::Right),
        ("Shikumi", Align::Right),
        ("per crate", Align::Right),
    ]);
    let side = |builds: &[&CountedBuild], operation: Operation| -> Option<(u64, String)> {
        let mut counts: Vec<u64> = builds
            .iter()
            .map(|build| build.operations.get(operation))
            .collect();
        counts.sort_unstable();
        let count = median(&counts)?;
        let built = builds[0].built;
        let per = match built {
            0 => "none built".to_owned(),
            built => format!("{:.1}", count as f64 / f64::from(built)),
        };
        Some((count, per))
    };
    for (key, (cargo, mut candidates)) in rows {
        if candidates.is_empty() {
            candidates.insert(None, Vec::new());
        }
        for (candidate, shikumi) in &candidates {
            for &operation in Operation::ALL {
                let (cargo, shikumi) = (side(&cargo, operation), side(shikumi, operation));
                if cargo.as_ref().is_none_or(|(count, _)| *count == 0)
                    && shikumi.as_ref().is_none_or(|(count, _)| *count == 0)
                {
                    continue;
                }
                let shown = |side: Option<(u64, String)>| {
                    side.map_or(("none".to_owned(), "none".to_owned()), |(count, per)| {
                        (count.to_string(), per)
                    })
                };
                let ((cargo, cargo_per), (ours, ours_per)) = (shown(cargo), shown(shikumi));
                table.row(vec![
                    format!(
                        "{} {} {} {}",
                        key.records,
                        key.fixture,
                        key.selection,
                        key.scenario.name()
                    ),
                    candidate.map_or("unnamed", String::as_str).to_owned(),
                    operation.to_string(),
                    cargo,
                    cargo_per,
                    ours,
                    ours_per,
                ]);
            }
        }
    }
    table.render()
}

#[cfg(test)]
mod tests {
    use shikumi_contract::Text;
    use shikumi_trace::{Critical, Resource, Step};

    use super::*;

    /// whether a line of `text` holds `cells` side by side, each cell where two or more spaces
    /// part it from the next, as [`crate::table::Table`] lays a row out.
    fn row_has(text: &str, cells: &[&str]) -> bool {
        text.lines().any(|line| {
            let row: Vec<&str> = line
                .split("  ")
                .map(str::trim)
                .filter(|cell| !cell.is_empty())
                .collect();
            row.windows(cells.len()).any(|window| window == cells)
        })
    }

    fn stretch(on: Critical, ms: u64) -> Stretch {
        Stretch {
            on: on.into(),
            ns: ms * crate::MS,
        }
    }

    /// rustc's own run inside a compile, the floor.
    fn compile(ms: u64) -> Stretch {
        stretch(
            Critical::Tool {
                step: Step::Compile,
            },
            ms,
        )
    }

    fn measured(cargo: bool, round: u32, wall_ns: u64, late: Vec<LateStep>) -> Measured {
        Measured {
            key: Key {
                records: "host".to_owned(),
                fixture: "workspace 3/2/1/2/4/25".to_owned(),
                selection: "default".to_owned(),
                scenario: Scenario::OneFunctionEdit,
            },
            cargo,
            candidate: None,
            placed: None,
            job: 0,
            round,
            wall_ns,
            cpu_ns: Some(wall_ns),
            late: (!cargo).then_some(late),
            held: (!cargo).then(Vec::new),
            path: (!cargo).then(Vec::new),
            read: ReadRecord::CURRENT,
            conditions: None,
            outside_ns: None,
        }
    }

    // a placed build's rows judge nothing: each is a diagnostic naming what was placed, with the
    // verdict its numbers would give, a winning row included, and it takes no last campaign's
    // row. beside it in the same rounds, the same checkout's build in the layout Shikumi makes is
    // a candidate of its own, paired with the same Cargo builds and judged as ever, and the two
    // are compared within each round.
    #[test]
    fn a_placed_build_s_rows_are_only_ever_diagnostics() {
        let named = |placed: Option<&'static str>| {
            move |mut measured: Measured| {
                if !measured.cargo {
                    measured.candidate = Some(match placed {
                        Some(placed) => format!("built, {placed} placed"),
                        None => "built".to_owned(),
                    });
                    measured.placed = placed.map(str::to_owned);
                }
                measured
            }
        };
        let mut all: Vec<Measured> = paired(&[10, 10, 10], &[20, 20, 20])
            .into_iter()
            .map(named(Some("run-directories")))
            .collect();
        all.extend(
            paired(&[30, 30, 30], &[20, 20, 20])
                .into_iter()
                .filter(|measured| !measured.cargo)
                .map(named(None)),
        );
        let rows = rows(&all, &paired(&[5, 5, 5], &[5, 5, 5]));
        assert_eq!(rows.len(), 2, "the two builds aren't a row each");
        assert!(
            rows.iter().all(|row| row.pairs == 3),
            "a build lost the row's Cargo builds"
        );
        let diagnostic = rows
            .iter()
            .find(|row| row.shikumi.median_ns == 10)
            .expect("the placed row is shown");
        assert_eq!(
            diagnostic.verdict,
            Verdict::Diagnostic {
                placed: "run-directories".to_owned(),
                measured: Box::new(Verdict::Met),
            }
        );
        assert_eq!(diagnostic.last, None);
        let rendered = render(&rows);
        assert!(
            rendered.contains("diagnostic, run-directories placed; as measured: met"),
            "{rendered}"
        );
        assert!(
            rows.iter()
                .filter(|row| row.shikumi.median_ns == 30)
                .all(|row| matches!(row.verdict, Verdict::Failed(..))),
            "the layout Shikumi makes lost its own verdict"
        );
        let compared = between(&all);
        assert_eq!(compared.len(), 1, "the two builds weren't compared");
        assert_eq!(compared[0].pairs, 3);
    }

    // what a placed build's record says reaches the verdict: a record carrying a placement names
    // a candidate of its own and makes its row a diagnostic, one without stays in the layout
    // Shikumi makes, and a Cargo record's placement places nothing.
    #[test]
    fn a_record_s_placement_reaches_its_row() {
        let record = |placement: Option<crate::placement::Placement>| {
            let mut value = crate::record::tests::valid();
            if let Some(placement) = placement {
                value["placement"] = serde_json::to_value(placement).unwrap();
            }
            Record::from_json_line(&value.to_string()).unwrap()
        };
        let placement = crate::placement::Placement::new(vec![(
            crate::placement::Placeable::State,
            std::path::PathBuf::from("/dev/shm/x"),
        )])
        .unwrap();
        let cargo = Measured::of("host", 0, &record(Some(placement.clone()))).unwrap();
        let plain = Measured::of("host", 0, &record(None)).unwrap();
        assert_eq!(
            cargo.key, plain.key,
            "a placement moved a record out of its row"
        );
        assert_eq!(
            cargo.placed, None,
            "a Cargo record's placement placed something"
        );
        let built = crate::identity::Built {
            shikumi: Text::new("/nix/store/0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-shikumi").unwrap(),
            toolchain: Text::new("/nix/store/1mdqa9w1p6cmli6976v4wi0sw9r4p5pr-toolchain").unwrap(),
            builder: Text::new("/nix/store/2mdqa9w1p6cmli6976v4wi0sw9r4p5pr-builder").unwrap(),
            tree: shikumi_contract::Sha256::from_bytes([0; 32]),
        };
        let placed = candidate(Some(&built), Some(&placement)).unwrap();
        let unplaced = candidate(Some(&built), None).unwrap();
        assert_eq!(placed, format!("{unplaced}-placed-state"));
    }

    /// rounds of both candidates, Shikumi's walls then Cargo's, one pair a round.
    fn paired(ours: &[u64], theirs: &[u64]) -> Vec<Measured> {
        let mut all = Vec::new();
        for (round, (ours, theirs)) in (0..).zip(ours.iter().zip(theirs)) {
            all.push(measured(false, round, *ours, Vec::new()));
            all.push(measured(true, round, *theirs, Vec::new()));
        }
        all
    }

    // a row's counts set Shikumi's beside Cargo's, per crate the scenario builds, each the median
    // of its counted rounds. an operation neither made is left out, and a scenario that builds
    // nothing says so rather than dividing by it.
    #[test]
    fn counts_are_shown_per_crate_beside_cargo_s() {
        use shikumi_sandbox::count::Operation;
        let build = |cargo: bool, built: u32, fsyncs: u64| CountedBuild {
            key: measured(cargo, 0, 0, Vec::new()).key,
            cargo,
            candidate: None,
            built,
            operations: crate::counts::Operations::try_from(
                Operation::ALL
                    .iter()
                    .map(|&op| (op, if op == Operation::Fsync { fsyncs } else { 0 }))
                    .collect::<BTreeMap<_, _>>(),
            )
            .unwrap(),
        };
        let shown = render_counts(&[
            build(true, 4, 0),
            build(false, 4, 10),
            build(false, 4, 30),
            build(false, 4, 20),
        ]);
        let lines: Vec<&str> = shown.lines().skip(2).collect();
        assert_eq!(lines.len(), 1, "{shown}");
        assert!(
            row_has(lines[0], &["fsyncs", "0", "0.0", "20", "5.0"]),
            "{shown}"
        );
        let none = render_counts(&[build(true, 0, 1), build(false, 0, 2)]);
        assert!(
            row_has(&none, &["1", "none built", "2", "none built"]),
            "{none}"
        );
    }

    // a paired median above zero fails, however close and whatever the ranges. a paired median of
    // zero ties, and one below meets.
    #[test]
    fn a_paired_median_above_zero_fails_and_only_zero_ties() {
        let verdict = |ours, theirs| rows(&paired(ours, theirs), &[])[0].verdict.clone();
        assert_eq!(
            verdict(&[21, 22, 40], &[10, 21, 30]),
            Verdict::Failed(Failure::SlowerThanCargo, Vec::new())
        );
        assert_eq!(verdict(&[19, 21, 22], &[5, 21, 40]), Verdict::Tie);
        assert_eq!(verdict(&[10, 20, 31], &[19, 21, 30]), Verdict::Met);
    }

    // a row is judged on its pairs, never on the two sides' own medians: load that slows a round
    // slows both of its builds, so rounds where Shikumi's median is above Cargo's can still be
    // rounds Shikumi won pair by pair, and the other way round. a round only one side built isn't
    // a pair, and a row with no pair fails for it.
    #[test]
    fn a_row_s_verdict_comes_from_its_pairs_not_its_medians() {
        let verdict = |ours, theirs| rows(&paired(ours, theirs), &[])[0].verdict.clone();
        // medians 30 against 25 would fail. the pairs differ by -1, -1 and +7.
        assert_eq!(verdict(&[10, 30, 32], &[11, 31, 25]), Verdict::Met);
        // medians 20 against 25 would meet. the pairs differ by +1, +1 and -15.
        assert_eq!(
            verdict(&[12, 20, 30], &[11, 19, 45]),
            Verdict::Failed(Failure::SlowerThanCargo, Vec::new())
        );
        let row = &rows(&paired(&[12, 20, 30], &[11, 19, 45]), &[])[0];
        assert_eq!(
            row.paired,
            Some(Paired {
                median_ns: 1,
                min_ns: -15,
                max_ns: 1
            })
        );
        let shown = render(std::slice::from_ref(row));
        assert!(
            row_has(&shown, &["slower by 0.00 s"]) && row_has(&shown, &["-0.00 to +0.00"]),
            "{shown}"
        );
        let mut unpaired = vec![measured(false, 0, 10, Vec::new())];
        unpaired.push(measured(true, 1, 20, Vec::new()));
        assert_eq!(
            rows(&unpaired, &[])[0].verdict,
            Verdict::Failed(Failure::Unpaired, Vec::new())
        );
    }

    // each round's conditions are read across both candidates' builds in it: the outside cores
    // over their walls, the least memory and swap, and the stalls summed. a round none of whose
    // records say is left out.
    #[test]
    fn a_round_s_conditions_are_read_across_its_builds() {
        let at = |available: u64, stall: u64| crate::record::Conditions {
            memory_available_bytes: available << 30,
            memory_free_bytes: 0,
            memory_available_least_bytes: Some(available << 30),
            swap_total_bytes: 8 << 30,
            swap_free_bytes: 4 << 30,
            swapped_in_pages: 1,
            swapped_out_pages: 2,
            memory_stall: Some(crate::record::Stall {
                some_us: stall,
                full_us: stall,
            }),
            io_stall: None,
        };
        // two builds of 2 s each beside 6 s of the rest of the machine's CPU: 1.5 cores outside.
        let mut cargo = measured(true, 0, 2_000_000_000, Vec::new());
        cargo.conditions = Some(at(20, 500_000));
        cargo.outside_ns = Some(4_000_000_000);
        let mut ours = measured(false, 0, 2_000_000_000, Vec::new());
        ours.conditions = Some(at(18, 250_000));
        ours.outside_ns = Some(2_000_000_000);
        let unread = measured(false, 1, 1, Vec::new());
        let table = render_conditions(&[cargo, ours, unread]);
        let rows: Vec<&str> = table.lines().skip(2).collect();
        assert_eq!(rows.len(), 1, "{table}");
        assert!(
            row_has(
                rows[0],
                &["0", "2", "1.50", "18.0", "4.0", "2/4", "0.750", "not read"]
            ),
            "{table}"
        );
    }

    // a build that started and ended with room and dipped low between says the dip: the column is
    // the least read while the builds ran, not as they started. a record with no such reading says
    // nothing.
    #[test]
    fn a_round_s_least_available_is_the_dip_inside_its_builds() {
        let at = |started: u64, least: Option<u64>| crate::record::Conditions {
            memory_available_bytes: started << 30,
            memory_free_bytes: 0,
            memory_available_least_bytes: least.map(|least| least << 30),
            swap_total_bytes: 8 << 30,
            swap_free_bytes: 4 << 30,
            swapped_in_pages: 0,
            swapped_out_pages: 0,
            memory_stall: None,
            io_stall: None,
        };
        let mut cargo = measured(true, 0, 2_000_000_000, Vec::new());
        cargo.conditions = Some(at(22, Some(18)));
        let mut ours = measured(false, 0, 2_000_000_000, Vec::new());
        ours.conditions = Some(at(23, Some(3)));
        let table = render_conditions(&[cargo.clone(), ours]);
        let row = table.lines().nth(2).unwrap();
        assert!(row_has(row, &["3.0", "4.0"]), "{table}");
        let mut older = measured(false, 0, 2_000_000_000, Vec::new());
        older.conditions = Some(at(23, None));
        let table = render_conditions(&[cargo, older]);
        let row = table.lines().nth(2).unwrap();
        assert!(row_has(row, &["not read", "4.0"]), "{table}");
    }

    // the cold build is a judged row, as every edit is.
    #[test]
    fn the_cold_build_is_judged() {
        assert!(judged(Scenario::Cold) && judged(Scenario::BackToBackHubEdit));
        let mut all = paired(&[30], &[10]);
        for one in &mut all {
            one.key.scenario = Scenario::Cold;
        }
        let rows = rows(&all, &[]);
        assert_eq!(rows[0].scenario, Scenario::Cold);
        assert_eq!(
            rows[0].verdict,
            Verdict::Failed(Failure::SlowerThanCargo, Vec::new())
        );
    }

    // a row slower than the same row in the last campaign fails, by any amount. one no slower
    // than it is judged on the rest, and a row the last campaign didn't have has nothing to be
    // slower than.
    #[test]
    fn a_row_slower_than_the_last_campaign_s_fails_without_a_margin() {
        let now = paired(&[20, 21, 22], &[30, 30, 30]);
        let last = |median| paired(&[median - 1, median, median + 1], &[30, 30, 30]);
        let slower = rows(&now, &last(20));
        assert_eq!(
            slower[0].verdict,
            Verdict::Failed(Failure::SlowerThanLast, Vec::new())
        );
        assert_eq!(slower[0].last.as_ref().unwrap().median_ns, 20);
        assert_eq!(rows(&now, &last(21))[0].verdict, Verdict::Met);
        assert_eq!(rows(&now, &[])[0].last, None);
        assert!(row_has(
            &render(&rows(&now, &[])),
            &["not measured", "not measured"]
        ));
    }

    // two Shikumi builds timed in the same rounds beside one Cargo are two rows, each paired with
    // Cargo's walls alone: neither row takes the other candidate's wall for its own, and their
    // difference is only a diagnostic, first minus second within each round.
    #[test]
    fn a_round_never_pairs_one_candidate_s_wall_with_the_other_s() {
        let candidate = |name: &str, wall: u64, round: u32| Measured {
            candidate: Some(name.to_owned()),
            ..measured(false, round, wall, Vec::new())
        };
        let mut all = Vec::new();
        for round in 0..3 {
            all.push(measured(true, round, 20, Vec::new()));
            all.push(candidate("a", 10 + u64::from(round), round));
            all.push(candidate("b", 30, round));
        }
        let rows = rows(&all, &[]);
        assert_eq!(rows.len(), 2, "two candidates made {} rows", rows.len());
        let row = |name: &str| {
            rows.iter()
                .find(|row| row.candidate.as_deref() == Some(name))
                .unwrap()
        };
        assert_eq!(row("a").paired.unwrap().median_ns, -9);
        assert_eq!(row("a").cargo.median_ns, 20);
        assert_eq!(row("b").paired.unwrap().median_ns, 10);
        assert_eq!((row("a").pairs, row("b").pairs), (3, 3));
        let between = between(&all);
        assert_eq!(between.len(), 1);
        assert_eq!(
            (between[0].first.as_str(), between[0].second.as_str()),
            ("a", "b")
        );
        assert_eq!(between[0].paired.median_ns, -19);
    }

    // a row's rounds split across two jobs number from zero in each, as a cell run again for its
    // remaining rounds does. every round of both counts, each paired within its own job.
    #[test]
    fn rounds_of_one_row_from_two_jobs_are_all_paired() {
        let mut all = paired(&[20, 20, 20, 20], &[30, 30, 30, 30]);
        all.extend(
            paired(&[40, 40, 40], &[10, 10, 10])
                .into_iter()
                .map(|mut one| {
                    one.job = 1;
                    one
                }),
        );
        let rows = rows(&all, &[]);
        assert_eq!(rows[0].pairs, 7);
        assert_eq!(rows[0].shikumi.rounds, 7);
        assert_eq!(rows[0].paired.unwrap().median_ns, -10);
    }

    // an older record's critical path charged its waits as its version did, so the gap read from
    // one says which version it was and what that version charged a wait to. a current record's
    // says nothing more. a retired step on an older path is named as it was, and is a finding.
    #[test]
    fn a_gap_read_from_an_older_record_names_its_version() {
        let mut all = paired(&[100], &[200]);
        let queued = stretch(
            Critical::Queued {
                resource: Resource::UnitWork,
            },
            5,
        );
        all[0].path = Some(vec![compile(60), queued]);
        let current = render(&rows(&all, &[]));
        assert!(!current.contains("record:"), "{current}");
        all[0].read = ReadRecord::Fourteen;
        all[0].path.as_mut().unwrap().push(Stretch {
            on: crate::retired::OnPath::Retired(crate::retired::RetiredCritical::Step {
                step: crate::retired::RetiredStep::Eviction,
            }),
            ns: 7_000_000,
        });
        let older = render(&rows(&all, &[]));
        assert!(
            older.contains(&format!(
                "(a 14.0 record: {})",
                ReadRecord::Fourteen.meaning()
            )),
            "the gap from a 14.0 record didn't name its version: {older}"
        );
        assert!(
            older.contains("eviction 7.000 ms, a finding"),
            "the retired step wasn't named: {older}"
        );
    }

    // the floor is the compiler's and the linker's own time along the median round's critical
    // path. a planted step that isn't either, and isn't a full resource, is named a finding with
    // its time. a path of only the tools' runs and a queue for a slot names none.
    #[test]
    fn a_step_on_the_critical_path_that_isn_t_the_compiler_is_named() {
        let mut all = paired(&[100], &[200]);
        let link = stretch(Critical::Tool { step: Step::Link }, 20);
        let slot = stretch(
            Critical::Queued {
                resource: Resource::BuildSlot,
            },
            5,
        );
        all[0].path = Some(vec![compile(60), link, slot]);
        let clean = rows(&all, &[]);
        assert_eq!(clean[0].floor_ns(), 80_000_000);
        assert_eq!(clean[0].findings().count(), 0);
        assert!(!render(&clean).contains("a finding"), "{}", render(&clean));
        let planning = stretch(
            Critical::Step {
                step: Step::Planning,
            },
            15,
        );
        all[0].path.as_mut().unwrap().push(planning);
        let planted = rows(&all, &[]);
        assert_eq!(planted[0].findings().collect::<Vec<_>>(), [&planning]);
        let table = render(&planted);
        assert!(
            table.contains("planning 15.000 ms, a finding"),
            "the planted planning step wasn't named: {table}"
        );
    }

    // a record write queued for the write lock behind the build's write before it, which its
    // trace names, is named on the gap's line by what that holder did, not as a wait with no
    // holder.
    #[test]
    fn a_wait_behind_a_named_holder_is_named_by_it() {
        use shikumi_trace::{Release, Span, SpanId, Tail};
        let ms = crate::MS;
        let span = |at: u32| -> SpanId { serde_json::from_value(serde_json::json!(at)).unwrap() };
        let lock = Resource::WriteLock;
        let spans = [
            Span::new(Step::Planning, None, 0, 10 * ms, vec![Release::Start]).unwrap(),
            Span::new(
                Step::State,
                None,
                10 * ms,
                40 * ms,
                vec![Release::After { span: span(0) }],
            )
            .unwrap(),
            Span::new(
                Step::State,
                None,
                40 * ms,
                50 * ms,
                vec![
                    Release::After { span: span(0) },
                    Release::Queued {
                        resource: lock,
                        asked_ns: 10 * ms,
                        granted_ns: 40 * ms,
                        asked_runtime_thread: None,
                        granted_runtime_thread: None,
                    },
                    Release::HeldBy {
                        resource: lock,
                        span: span(1),
                        start_ns: 10 * ms,
                        end_ns: 40 * ms,
                    },
                ],
            )
            .unwrap(),
        ];
        let mut all = paired(&[100], &[200]);
        all[0].path = Some(Stretch::path(
            &spans,
            &[],
            &[],
            (0, 50 * ms),
            Tail::default(),
        ));
        let table = render(&rows(&all, &[]));
        assert!(
            table.contains("waiting for write-lock behind file-work 30.000 ms"),
            "the write lock's wait wasn't named by its holder: {table}"
        );
        assert!(!table.contains("no holder recorded"), "{table}");
    }

    // a compile span on the path is split into rustc's own run, the floor, and the builder's work
    // around it, which the table gives beside the floor and names a finding. a compile whose
    // program didn't say when rustc ran can't be split, so its row isn't measured, however fast.
    #[test]
    fn a_compile_span_is_reported_only_with_rustc_s_own_run() {
        let mut all = paired(&[100], &[200]);
        let around = stretch(
            Critical::Step {
                step: Step::Compile,
            },
            7,
        );
        all[0].path = Some(vec![compile(60), around]);
        let split = rows(&all, &[]);
        assert_eq!(split[0].verdict, Verdict::Met);
        assert_eq!(split[0].floor_ns(), 60_000_000);
        assert_eq!(split[0].around_tools_ns(), 7_000_000);
        assert_eq!(split[0].findings().collect::<Vec<_>>(), [&around]);
        assert!(
            row_has(&render(&split), &["0.06", "0.01"]),
            "{}",
            render(&split)
        );
        all[0].path = Some(vec![stretch(
            Critical::Untimed {
                step: Step::Compile,
            },
            67,
        )]);
        let untimed = rows(&all, &[]);
        assert_eq!(untimed[0].floor_ns(), 0);
        assert_eq!(
            untimed[0].verdict,
            Verdict::Failed(Failure::Unmeasured, Vec::new())
        );
    }

    // every current record of Shikumi's says what its build waited for and its critical path.
    // one that doesn't, as a record that lost them would, fails its row instead of passing with
    // no floor and no findings. Cargo's say neither, and that's no failure.
    #[test]
    fn a_shikumi_record_without_its_waits_or_path_fails_its_row() {
        let mut all = paired(&[10], &[20]);
        assert_eq!(rows(&all, &[])[0].verdict, Verdict::Met);
        all[0].path = None;
        assert_eq!(
            rows(&all, &[])[0].verdict,
            Verdict::Failed(Failure::Unmeasured, Vec::new())
        );
    }

    // both candidates are charged the job's CPU, their cgroup's and the daemon's, never their
    // process tree's or the machine's, and a record without the job's is counted as none.
    #[test]
    fn both_sides_cpu_is_the_job_s() {
        use crate::record::CpuTime;
        let time = |ns| CpuTime {
            user_ns: ns,
            system_ns: 1,
        };
        let cargo = Cpu::ProcessTree {
            process_tree: time(5),
            job: Some(time(7)),
            machine: time(9),
        };
        let shikumi = Cpu::Job {
            job: Some(time(7)),
            machine: time(11),
        };
        assert_eq!(counted(&cargo), Some(8));
        assert_eq!(counted(&cargo), counted(&shikumi));
        assert_eq!(
            counted(&Cpu::Job {
                job: None,
                machine: time(9)
            }),
            None
        );
    }

    // the rounds are pairs: the win count is over the rounds both candidates built.
    #[test]
    fn a_row_counts_the_rounds_shikumi_won() {
        let mut all = paired(&[10, 30, 9], &[12, 11, 13]);
        // a round only one candidate built isn't a pair.
        all.push(measured(false, 3, 1, Vec::new()));
        let rows = rows(&all, &[]);
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].wins, rows[0].pairs), (2, 3));
        assert!(row_has(&render(&rows), &["2 of 3"]), "{}", render(&rows));
    }

    // the verdict opens by saying it in words: how many rows met the bar and failed, and for a
    // failing row why, its medians and which way it went. its table lines up, the verdict column
    // under its header.
    #[test]
    fn the_verdict_opens_with_its_result_and_a_failing_row_s_cause() {
        let rows = rows(&paired(&[3_000_000_000; 3], &[2_000_000_000; 3]), &[]);
        assert_eq!(
            rows[0].verdict,
            Verdict::Failed(Failure::SlowerThanCargo, Vec::new())
        );
        let shown = render(&rows);
        let opening = shown.split("\nEach row's verdict").next().unwrap();
        let words = opening.split_whitespace().collect::<Vec<_>>().join(" ");
        for expected in [
            "The verdict over 1 row(s): 0 met the bar, 1 failed and 0 tied.",
            "failed: Shikumi was slower than Cargo in its typical round.",
            "Shikumi's median was 3.00 s against Cargo's 2.00 s, slower by 1.00 s",
        ] {
            assert!(words.contains(expected), "no {expected:?} in:\n{opening}");
        }
        assert!(
            opening
                .lines()
                .all(|line| line.chars().count() <= crate::table::WIDTH),
            "{opening}"
        );
        let table: Vec<&str> = shown
            .lines()
            .skip_while(|line| !line.starts_with("row "))
            .take_while(|line| !line.is_empty())
            .collect();
        assert!(
            shown.ends_with(&crate::table::Terms::Verdict.line()),
            "the verdict doesn't say where its terms are defined"
        );
        let column = table[0].find("verdict");
        assert!(
            table[2..]
                .iter()
                .all(|line| line.find("failed: slower than Cargo") == column),
            "the verdict column doesn't line up:\n{}",
            table.join("\n")
        );
    }

    // a build that waited for what its trace didn't say fails its row, however fast it was, and
    // the table names the step. the same row with only real waits is judged by its times.
    #[test]
    fn a_late_step_fails_its_row_and_is_named() {
        let late = LateStep {
            step: Step::Connect.into(),
            unit: None,
            what: shikumi_trace::Lateness::Started,
            by_ns: 40_000_000,
            cpu_wait_ns: None,
        };
        let fast = |late: Vec<LateStep>| {
            vec![
                measured(false, 0, 1, late),
                measured(true, 0, 100, Vec::new()),
            ]
        };
        assert_eq!(rows(&fast(Vec::new()), &[])[0].verdict, Verdict::Met);
        let failed = rows(&fast(vec![late]), &[]);
        assert_eq!(
            failed[0].verdict,
            Verdict::Failed(Failure::Late, Vec::new())
        );
        let table = render(&failed);
        assert!(
            table.contains("connect of the build Started 40.000 ms late"),
            "{table}"
        );
    }

    // a poll that held its worker past the late bound fails its row whatever its steps' times,
    // and the table names where its task was spawned.
    #[test]
    fn a_held_poll_fails_its_row_and_is_named() {
        let poll = crate::record::HeldPoll {
            site: Some(shikumi_trace::WakeSite {
                file: "crates/engine/src/schedule.rs".into(),
                line: std::num::NonZeroU32::new(42).unwrap(),
            }),
            at_ns: 1_000_000,
            held_ns: 30_000_000,
            cpu_wait: shikumi_trace::CpuWait::new(1_000_000, 2_000_000),
            unfinished_wait_ns: None,
        };
        // one whose readings could put all but 3 ms of it on a wait for a CPU fails it too.
        let unsure = crate::record::HeldPoll {
            at_ns: 40_000_000,
            cpu_wait: shikumi_trace::CpuWait::new(1_000_000, 27_000_000),
            ..poll.clone()
        };
        let mut ours = measured(false, 0, 1, Vec::new());
        ours.held = Some(vec![poll, unsure]);
        let failed = rows(&[ours, measured(true, 0, 100, Vec::new())], &[]);
        assert_eq!(
            failed[0].verdict,
            Verdict::Failed(Failure::Held, Vec::new())
        );
        let table = render(&failed);
        assert!(
            table.contains(
                "a poll of the task spawned at crates/engine/src/schedule.rs:42 held its worker \
                 30.000 ms, 1.000 to 2.000 ms of it waiting for a CPU\n"
            ) && table.contains(
                "held its worker 30.000 ms, 1.000 to 27.000 ms of it waiting for a CPU, unsure \
                 whether past the bound\n"
            ),
            "{table}"
        );
        // the row's verdict counts its unsure polls apart from those surely past the bound.
        let words = table.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            words.contains("held its worker past the late bound: 1 past it, 1 unsure"),
            "{table}"
        );
    }

    // a poll still under way as its trace ended, whose worker may only have been waiting for its
    // CPU then, fails no row. the report still counts it and names it.
    #[test]
    fn a_poll_that_may_have_been_waiting_as_its_trace_ended_is_named_and_fails_no_row() {
        let waiting = crate::record::HeldPoll {
            site: Some(shikumi_trace::WakeSite {
                file: "crates/engine/src/schedule.rs".into(),
                line: std::num::NonZeroU32::new(42).unwrap(),
            }),
            at_ns: 1_000_000,
            held_ns: 6_000_000,
            cpu_wait: shikumi_trace::CpuWait::new(0, 0),
            unfinished_wait_ns: std::num::NonZeroU64::new(5_000_000),
        };
        let mut ours = measured(false, 0, 1, Vec::new());
        ours.held = Some(vec![waiting]);
        let met = rows(&[ours, measured(true, 0, 100, Vec::new())], &[]);
        assert_eq!(met[0].verdict, Verdict::Met);
        let words = render(&met)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            words.contains("1 poll was still under way past the late bound as its trace ended"),
            "{words}"
        );
        assert!(
            words.contains(
                "a poll of the task spawned at crates/engine/src/schedule.rs:42 held its worker \
                 6.000 ms, 0.000 to 0.000 ms of it waiting for a CPU, still under way as its \
                 trace ended"
            ),
            "{words}"
        );
    }

    // a row is failed by a step late once its wait for a CPU is taken off, and by no other: a
    // step 20 ms past its reasons that waited 20 ms for a CPU passes, one that waited none fails,
    // and one that waited 12 ms of 20 fails by its 8 ms park, not one of 15 with 3 ms parked. the
    // row says its late steps beside those the bound alone counts, and its wait for a CPU.
    #[test]
    fn a_row_is_late_only_by_what_its_steps_parked() {
        let step = |by_ms: u64, waited_ms: Option<u64>| LateStep {
            step: Step::Connect.into(),
            unit: None,
            what: shikumi_trace::Lateness::Started,
            by_ns: by_ms * crate::MS,
            cpu_wait_ns: waited_ms.map(|ms| ms * crate::MS),
        };
        let judged = |late: Vec<LateStep>| {
            rows(
                &[
                    measured(false, 0, 1, late),
                    measured(true, 0, 100, Vec::new()),
                ],
                &[],
            )
        };
        let failing = Verdict::Failed(Failure::Late, Vec::new());
        assert_eq!(judged(vec![step(20, Some(20))])[0].verdict, Verdict::Met);
        assert_eq!(judged(vec![step(20, Some(0))])[0].verdict, failing);
        assert_eq!(judged(vec![step(20, Some(12))])[0].verdict, failing);
        assert_eq!(judged(vec![step(15, Some(12))])[0].verdict, Verdict::Met);
        // a record written before steps said their wait is judged by each step's whole lateness.
        assert_eq!(judged(vec![step(20, None)])[0].verdict, failing);
        let rows = judged(vec![step(20, Some(20)), step(20, Some(12))]);
        assert_eq!(rows[0].verdict, failing);
        let table = render(&rows);
        for line in [
            ": 1 late steps, of 2 past the bound before each one's wait for a CPU is taken off\n",
            ": 32.000 ms of those steps' lateness waiting for a CPU\n",
            "connect of the build Started 20.000 ms late, 20.000 ms of it waiting for a CPU; not \
             late once its wait for a CPU is taken off\n",
            "connect of the build Started 20.000 ms late, 12.000 ms of it waiting for a CPU\n",
        ] {
            assert!(table.contains(line), "no {line:?} in {table}");
        }
    }

    // a fixture names its row by what it's made from, so a campaign that salts it afresh still
    // lines up with the last one, and two shapes don't share a row.
    #[test]
    fn a_fixture_names_its_row_by_its_shape_not_its_seed() {
        use shikumi_fixtures::rust_workspace::{Percent, RustWorkspaceParams};
        let nz = |n| std::num::NonZeroU32::new(n).unwrap();
        let params = |crates| RustWorkspaceParams {
            crates: nz(crates),
            depth: nz(2),
            dependencies_per_crate: nz(1),
            modules_per_crate: nz(2),
            functions_per_module: nz(4),
            generic_percent: Percent::new(25).unwrap(),
            large_crate: None,
        };
        let fixture = |seed, crates| Fixture::RustWorkspace {
            seed,
            parameters: params(crates),
            digest: shikumi_contract::Sha256::of(b""),
        };
        assert_eq!(fixture_name(&fixture(1, 3)), fixture_name(&fixture(2, 3)));
        assert_ne!(fixture_name(&fixture(1, 3)), fixture_name(&fixture(1, 4)));
    }
}
