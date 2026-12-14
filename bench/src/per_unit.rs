//! the per-unit compiler comparison: each unit's rustc under Shikumi against the same unit's under
//! Cargo, from the timer's runs over several rounds of cold builds of one workspace, both tools on
//! one comparison toolchain. per unit, the median and spread of its wall and CPU under each tool;
//! which differ, and how; where the seconds Shikumi loses go, on its critical path and off it; the
//! units only one tool built; and the flags and variables that differ between two tools' runs of
//! one unit.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use shikumi_trace::{Line, Span};

use crate::rustc_runs::{RustcRun, Unit};

/// every round a bar kept in `traces` for the cold row: Cargo's stderr and the Shikumi build
/// `candidate`'s trace and stderr, as the bar names them, from round 0 until the first round
/// missing either.
pub fn rounds_in(traces: &Path, candidate: &str) -> Result<Vec<Round>, String> {
    let read = |path: &str| {
        std::fs::read_to_string(path).map_err(|error| format!("reading {path}: {error}"))
    };
    let cold = crate::record::Scenario::Cold;
    let mut rounds = Vec::new();
    for number in 0.. {
        let cargo = format!(
            "{}.stderr",
            crate::bar::kept_as(traces, false, number, cold, "cargo")
        );
        let shikumi = crate::bar::kept_as(traces, false, number, cold, candidate);
        if !Path::new(&cargo).exists() || !Path::new(&format!("{shikumi}.stderr")).exists() {
            break;
        }
        let (_, lines) = crate::traces::read(&read(&format!("{shikumi}.jsonl"))?)?;
        let shikumi_runs = crate::rustc_runs::runs(&read(&format!("{shikumi}.stderr"))?)?;
        let on_path = on_path(&shikumi_runs, &path_stretches(&lines));
        rounds.push(Round {
            shikumi: shikumi_runs,
            cargo: crate::rustc_runs::runs(&read(&cargo)?)?,
            on_path,
        });
    }
    Ok(rounds)
}

/// a Shikumi build's critical path as the comparison places runs on it.
#[derive(Debug, Default)]
struct OnPath {
    /// each stretch, from its span's start to where the path leaves it, on the machine's
    /// monotonic clock: a span's times are from the trace's start, which its header puts there.
    stretches: Vec<(u64, u64)>,
    /// the package and version of each unit a span on the path names, the package as rustc names
    /// its crate, with `_` for `-`.
    packages: BTreeSet<(String, String)>,
}

/// a Shikumi unit's name, `<package>-<version>-<part>...`, as the package rustc names its crate
/// and its version: the version is the last part that starts with a digit and has a dot, since a
/// package's name and a unit's parts may hold `-` too. none for a name with no version.
fn package_of(unit: &str) -> Option<(String, String)> {
    let parts: Vec<&str> = unit.split('-').collect();
    let at = parts
        .iter()
        .rposition(|part| part.starts_with(|c: char| c.is_ascii_digit()) && part.contains('.'))?;
    (at > 0).then(|| (parts[..at].join("_"), parts[at].to_owned()))
}

fn path_stretches(lines: &[Line]) -> OnPath {
    let started = lines
        .iter()
        .find_map(|line| match line {
            Line::Header(header) => Some(header.started_at_monotonic_ns),
            _ => None,
        })
        .unwrap_or(0);
    let spans: Vec<Span> = lines
        .iter()
        .filter_map(|line| match line {
            Line::Span(span) => Some(span.clone()),
            _ => None,
        })
        .collect();
    let mut path = OnPath::default();
    for leg in shikumi_trace::path(&spans) {
        let span = &spans[leg.span];
        path.stretches
            .push((started + span.start_ns(), started + leg.until_ns));
        path.packages
            .extend(span.unit().and_then(|unit| package_of(unit.as_str())));
    }
    path
}

/// the units on `path`: its spans name the run's package and version, and the run spent most of
/// its wall inside the path's stretches, on the clock the timer and the trace share. a unit beside
/// the path overlaps it in time without being named, and a package's test or binary is named with
/// its library, so it takes both.
fn on_path(runs: &[RustcRun], path: &OnPath) -> BTreeSet<Unit> {
    runs.iter()
        .filter_map(|run| Some((run, run.unit()?)))
        .filter(|(run, unit)| {
            let package = unit
                .package
                .as_ref()
                .map_or_else(|| unit.name.clone(), |package| package.replace('-', "_"));
            let named = unit
                .version
                .as_ref()
                .is_some_and(|version| path.packages.contains(&(package, version.clone())));
            let (start, end) = (run.start_ns, run.start_ns.saturating_add(run.wall_ns));
            let inside: u64 = path
                .stretches
                .iter()
                .map(|&(from, to)| to.min(end).saturating_sub(from.max(start)))
                .sum();
            named && inside.saturating_mul(2) > run.wall_ns
        })
        .map(|(_, unit)| unit)
        .collect()
}

/// the fewest rounds a per-unit verdict is given from: below it a unit's spread is two or three
/// readings, which no difference can be told against.
pub const MIN_ROUNDS: usize = 5;

/// a spread is named wide when it's this many times the other tool's spread of the same unit...
const WIDE_FACTOR: u64 = 3;

/// ...and wider by this much, so two short units' few milliseconds of noise aren't named.
const WIDE_FLOOR_NS: u64 = 50_000_000;

/// one round: each tool's timer runs from its cold build, and the units on Shikumi's critical
/// path in that build.
#[derive(Debug, Clone, Default)]
pub struct Round {
    pub shikumi: Vec<RustcRun>,
    pub cargo: Vec<RustcRun>,
    pub on_path: BTreeSet<Unit>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tool {
    Shikumi,
    Cargo,
}

/// a quantity over the rounds: its median and its spread, the highest less the lowest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Spread {
    pub median: u64,
    pub spread: u64,
}

impl Spread {
    fn of(values: &mut [u64]) -> Self {
        values.sort_unstable();
        let n = values.len();
        let median = if n % 2 == 1 {
            values[n / 2]
        } else {
            values[n / 2 - 1] / 2 + values[n / 2] / 2
        };
        Self {
            median,
            spread: values[n - 1] - values[0],
        }
    }

    /// whether the medians differ by more than both spreads.
    fn differs(self, other: Self) -> bool {
        self.median.abs_diff(other.median) > self.spread.max(other.spread)
    }
}

/// one tool's runs of a unit over the rounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timed {
    pub wall: Spread,
    pub cpu: Spread,
    pub rounds: usize,
}

/// what a unit's two medians say, given past [`MIN_ROUNDS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reading {
    /// neither wall nor CPU differs past both spreads.
    Same,
    /// wall differs at equal CPU: the slower tool's rustc waited inside rustc.
    Waited { slower: Tool },
    /// CPU differs: the tools' rustc did different work, the one named more of it.
    Work { more: Tool },
}

/// one unit built by both tools.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Compared {
    pub unit: Unit,
    pub shikumi: Timed,
    pub cargo: Timed,
    /// Shikumi's median wall less Cargo's: what Shikumi lost on the unit, negative where it gained.
    pub lost_ns: i64,
    /// on Shikumi's critical path in any round.
    pub on_path: bool,
    /// none below [`MIN_ROUNDS`].
    pub reading: Option<Reading>,
    /// the tool whose spread is much wider than the other's, if one is.
    pub wide: Option<Tool>,
}

/// what differs between two tools' runs of one unit, cut to what isn't where each keeps its
/// files: the arguments only one has, and the variables that differ, a variable only one side has
/// named without its value, since the caller's environment reaches Cargo's rustc whole.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Flags {
    pub only_shikumi: Vec<String>,
    pub only_cargo: Vec<String>,
    pub env: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Comparison {
    pub rounds: usize,
    /// ranked by seconds lost, most first.
    pub units: Vec<Compared>,
    /// units only one tool built in any round.
    pub only: Vec<(Tool, Unit)>,
    /// units one tool ran rustc for more than once in one round, which no join can pair.
    pub twice: Vec<(Tool, Unit)>,
    /// what differs alike for every unit both tools built, such as the caller's environment that
    /// reaches Cargo's rustc whole: said once rather than under each unit.
    pub common: Flags,
    /// what else differs, by unit.
    pub flags: BTreeMap<Unit, Flags>,
    /// what Shikumi lost summed over every unit, and over its critical path's alone.
    pub lost_ns: i64,
    pub path_lost_ns: i64,
    /// how many units lost anything, and the five that lost most's share of what they lost.
    pub losing: usize,
    pub top_five_share: f64,
}

/// the comparison of `rounds`.
pub fn compare(rounds: &[Round]) -> Comparison {
    let mut timed: BTreeMap<(Tool, Unit), (Vec<u64>, Vec<u64>)> = BTreeMap::new();
    let mut first: BTreeMap<(Tool, Unit), &RustcRun> = BTreeMap::new();
    let mut twice = BTreeSet::new();
    let mut on_path = BTreeSet::new();
    for round in rounds {
        on_path.extend(round.on_path.iter().cloned());
        for (tool, runs) in [(Tool::Shikumi, &round.shikumi), (Tool::Cargo, &round.cargo)] {
            let mut seen = BTreeSet::new();
            for (run, unit) in runs.iter().zip(crate::rustc_runs::joined_units(runs)) {
                let Some(unit) = unit else { continue };
                if !seen.insert(unit.clone()) {
                    twice.insert((tool, unit));
                    continue;
                }
                let entry = timed.entry((tool, unit.clone())).or_default();
                entry.0.push(run.wall_ns);
                entry.1.push(run.cpu_ns());
                first.entry((tool, unit)).or_insert(run);
            }
        }
    }
    let units: BTreeSet<&Unit> = timed.keys().map(|(_, unit)| unit).collect();
    let mut compared = Vec::new();
    let mut only = Vec::new();
    let mut flags: BTreeMap<Unit, Flags> = BTreeMap::new();
    for unit in units {
        let of = |tool: Tool| {
            timed.get(&(tool, unit.clone())).map(|(walls, cpus)| Timed {
                wall: Spread::of(&mut walls.clone()),
                cpu: Spread::of(&mut cpus.clone()),
                rounds: walls.len(),
            })
        };
        match (of(Tool::Shikumi), of(Tool::Cargo)) {
            (Some(shikumi), Some(cargo)) => {
                let lost_ns = i64::try_from(shikumi.wall.median).unwrap_or(i64::MAX)
                    - i64::try_from(cargo.wall.median).unwrap_or(i64::MAX);
                let reading = (rounds.len() >= MIN_ROUNDS).then(|| read(shikumi, cargo));
                compared.push(Compared {
                    unit: unit.clone(),
                    shikumi,
                    cargo,
                    lost_ns,
                    on_path: on_path.contains(&unit.base()),
                    reading,
                    wide: wide(shikumi.wall.spread, cargo.wall.spread),
                });
                flags.insert(
                    unit.clone(),
                    flags_of(
                        first[&(Tool::Shikumi, unit.clone())],
                        first[&(Tool::Cargo, unit.clone())],
                    ),
                );
            }
            (Some(_), None) => only.push((Tool::Shikumi, unit.clone())),
            (None, Some(_)) => only.push((Tool::Cargo, unit.clone())),
            (None, None) => unreachable!("every unit here was timed under a tool"),
        }
    }
    compared.sort_by(|a, b| b.lost_ns.cmp(&a.lost_ns).then_with(|| a.unit.cmp(&b.unit)));
    let lost_ns = compared.iter().map(|unit| unit.lost_ns).sum();
    let path_lost_ns = compared
        .iter()
        .filter(|unit| unit.on_path)
        .map(|unit| unit.lost_ns)
        .sum();
    let losses: Vec<i64> = compared
        .iter()
        .map(|unit| unit.lost_ns)
        .filter(|lost| *lost > 0)
        .collect();
    let all_lost: i64 = losses.iter().sum();
    let top_five: i64 = losses.iter().take(5).sum();
    let (common, flags) = shared(flags);
    Comparison {
        rounds: rounds.len(),
        units: compared,
        only,
        twice: twice.into_iter().collect(),
        common,
        flags,
        lost_ns,
        path_lost_ns,
        losing: losses.len(),
        top_five_share: if all_lost > 0 {
            top_five as f64 / all_lost as f64
        } else {
            0.0
        },
    }
}

/// what every unit's differences hold alike, and each unit's that are left once that's taken out,
/// units with none left dropped.
fn shared(flags: BTreeMap<Unit, Flags>) -> (Flags, BTreeMap<Unit, Flags>) {
    let every = |part: fn(&Flags) -> &Vec<String>| -> Vec<String> {
        let mut units = flags.values();
        let Some(first) = units.next() else {
            return Vec::new();
        };
        let rest: Vec<&Flags> = units.collect();
        part(first)
            .iter()
            .filter(|line| rest.iter().all(|other| part(other).contains(line)))
            .cloned()
            .collect()
    };
    let common = Flags {
        only_shikumi: every(|flags| &flags.only_shikumi),
        only_cargo: every(|flags| &flags.only_cargo),
        env: every(|flags| &flags.env),
    };
    let without = |lines: Vec<String>, common: &[String]| -> Vec<String> {
        lines
            .into_iter()
            .filter(|line| !common.contains(line))
            .collect()
    };
    let left = flags
        .into_iter()
        .map(|(unit, flags)| {
            let flags = Flags {
                only_shikumi: without(flags.only_shikumi, &common.only_shikumi),
                only_cargo: without(flags.only_cargo, &common.only_cargo),
                env: without(flags.env, &common.env),
            };
            (unit, flags)
        })
        .filter(|(_, flags)| *flags != Flags::default())
        .collect();
    (common, left)
}

fn read(shikumi: Timed, cargo: Timed) -> Reading {
    let higher = |a: u64, b: u64| if a > b { Tool::Shikumi } else { Tool::Cargo };
    if shikumi.cpu.differs(cargo.cpu) {
        Reading::Work {
            more: higher(shikumi.cpu.median, cargo.cpu.median),
        }
    } else if shikumi.wall.differs(cargo.wall) {
        Reading::Waited {
            slower: higher(shikumi.wall.median, cargo.wall.median),
        }
    } else {
        Reading::Same
    }
}

fn wide(shikumi: u64, cargo: u64) -> Option<Tool> {
    let wider = |a: u64, b: u64| a >= WIDE_FACTOR.saturating_mul(b) && a - b >= WIDE_FLOOR_NS;
    if wider(shikumi, cargo) {
        Some(Tool::Shikumi)
    } else if wider(cargo, shikumi) {
        Some(Tool::Cargo)
    } else {
        None
    }
}

fn flags_of(shikumi: &RustcRun, cargo: &RustcRun) -> Flags {
    let (s, c) = (shikumi.normalized_args(), cargo.normalized_args());
    let (se, ce) = (shikumi.normalized_env(), cargo.normalized_env());
    let names: BTreeSet<&String> = se.keys().chain(ce.keys()).collect();
    let env = names
        .into_iter()
        .filter_map(|name| match (se.get(name), ce.get(name)) {
            (Some(a), Some(b)) if a != b => Some(format!("{name}: {a} | {b}")),
            (Some(_), None) => Some(format!("{name}: (set) | (unset)")),
            (None, Some(_)) => Some(format!("{name}: (unset) | (set)")),
            _ => None,
        })
        .collect();
    Flags {
        only_shikumi: s.iter().filter(|arg| !c.contains(arg)).cloned().collect(),
        only_cargo: c.iter().filter(|arg| !s.contains(arg)).cloned().collect(),
        env,
    }
}

/// a difference in wall time below which two tools count as taking the same: a few milliseconds
/// of a rustc run is noise a reader shouldn't be sent after.
const SAME_NS: u64 = 5_000_000;

/// `lost_ns`, Shikumi's time less Cargo's, as a reader says it: which way, and by how much.
fn direction(lost_ns: i64) -> String {
    let by = crate::table::seconds(lost_ns.unsigned_abs());
    match lost_ns {
        lost if lost.unsigned_abs() < SAME_NS => "the same".to_owned(),
        lost if lost > 0 => format!("Shikumi slower by {by} s"),
        _ => format!("Shikumi faster by {by} s"),
    }
}

/// what a unit's reading says, in words, with a spread wide enough to name.
fn reading_of(unit: &Compared) -> String {
    let reading = match unit.reading {
        None => String::new(),
        Some(Reading::Same) => "same wall and CPU".to_owned(),
        Some(Reading::Waited { slower }) => format!("{} waited inside rustc", name(slower)),
        Some(Reading::Work { more }) => format!("{}'s rustc did more work", name(more)),
    };
    match unit.wide {
        None => reading,
        Some(tool) if reading.is_empty() => format!("{}'s spread wide", name(tool)),
        Some(tool) => format!("{reading}; {}'s spread wide", name(tool)),
    }
}

fn name(tool: Tool) -> &'static str {
    match tool {
        Tool::Shikumi => "Shikumi",
        Tool::Cargo => "Cargo",
    }
}

/// what differs for one unit beyond what differs for every unit, in a few words.
/// one unit the summary names, as lines: which way it went and by how much, its walls and CPU
/// times and reading, then the flags only it was given, one a line so none runs off a terminal.
fn carrying(comparison: &Comparison, unit: &Compared) -> String {
    use crate::table::seconds;
    let mut out = format!(
        "  {}\n    {}: wall {} s against {} s, CPU {} s against {} s",
        unit.unit,
        direction(unit.lost_ns),
        seconds(unit.shikumi.wall.median),
        seconds(unit.cargo.wall.median),
        seconds(unit.shikumi.cpu.median),
        seconds(unit.cargo.cpu.median)
    );
    match reading_of(unit) {
        reading if reading.is_empty() => out.push_str(".\n"),
        reading => out.push_str(&format!("; {reading}.\n")),
    }
    // a unit's own flags are what a reader came for, so the summary names them rather than send
    // the reader to a block hundreds of lines down; past a handful it names the first few.
    const NAMED: usize = 8;
    let Some(flags) = comparison.flags.get(&unit.unit) else {
        out.push_str("    no flags of its own differ; only those that differ for every unit\n");
        return out;
    };
    let each: Vec<String> = flags
        .only_shikumi
        .iter()
        .map(|arg| format!("only under Shikumi: {arg}"))
        .chain(
            flags
                .only_cargo
                .iter()
                .map(|arg| format!("only under Cargo: {arg}")),
        )
        .chain(flags.env.iter().cloned())
        .collect();
    out.push_str("    the flags that differ for it alone:\n");
    for flag in each.iter().take(NAMED) {
        out.push_str(&format!("      {flag}\n"));
    }
    if each.len() > NAMED {
        out.push_str(&format!(
            "      and {} more, listed below\n",
            each.len() - NAMED
        ));
    }
    out
}

/// one round of the cold row: the Shikumi build's wall and Cargo's, as the job recorded them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Walls {
    pub round: u32,
    pub shikumi_ns: u64,
    pub cargo_ns: u64,
}

/// each round of the cold row in `records` that holds both the Shikumi build `candidate`, as the
/// job's rows name it, and Cargo's, in round order.
pub fn walls_in(records: &[crate::record::Record], candidate: &str) -> Vec<Walls> {
    use crate::record::Mechanism;
    let cold = records
        .iter()
        .filter(|record| record.scenario().name() == "cold");
    let mut shikumi = BTreeMap::new();
    let mut cargo = BTreeMap::new();
    for record in cold {
        if record.candidate().mechanism == Mechanism::Cargo {
            cargo.insert(record.iteration(), record.wall_time_ns());
        } else if record.built().is_some_and(|built| {
            crate::placement::candidate(built, record.placement()) == candidate
        }) {
            shikumi.insert(record.iteration(), record.wall_time_ns());
        }
    }
    shikumi
        .into_iter()
        .filter_map(|(round, shikumi_ns)| {
            Some(Walls {
                round,
                shikumi_ns,
                cargo_ns: *cargo.get(&round)?,
            })
        })
        .collect()
}

/// the median of `values`, the lower middle of an even count, 0 for none.
fn median(mut values: Vec<u64>) -> u64 {
    values.sort_unstable();
    values
        .get(values.len().saturating_sub(1) / 2)
        .copied()
        .unwrap_or(0)
}

/// the comparison as a person reads it: a few sentences that say how far apart the builds were,
/// then the tools' rustc and which units carry it, then every unit in a table, then what only one
/// tool built and the flags that differ. `walls` are the rounds' builds, from the job's records.
pub fn render(comparison: &Comparison, walls: &[Walls]) -> String {
    use crate::table::{Align, Table, seconds, wrap};
    let mut out = wrap(&format!(
        "Shikumi against Cargo, unit by unit, over {} round(s) of the cold build{}.\n",
        comparison.rounds,
        if comparison.rounds < MIN_ROUNDS {
            format!(
                ": fewer than {MIN_ROUNDS}, so no unit gets a verdict on whether the tools differ"
            )
        } else {
            String::new()
        }
    ));
    let words = |lost: i64| match direction(lost) {
        same if same == "the same" => "took the same time as Cargo's".to_owned(),
        other => other.replacen("Shikumi ", "was ", 1),
    };
    out.push('\n');
    // the build's wall comes first: it's what a person waits on, and the rustc sums below only
    // say where it went.
    out.push_str(&wrap(&if walls.is_empty() {
        "The job's records hold no round of the cold row with both this build and Cargo's, so \
         the builds' walls aren't set against each other here."
            .to_owned()
    } else {
        let shikumi = median(walls.iter().map(|walls| walls.shikumi_ns).collect());
        let cargo = median(walls.iter().map(|walls| walls.cargo_ns).collect());
        format!(
            "The build: over {} round(s), Shikumi's cold build {}, {} s against Cargo's {} s{}.",
            walls.len(),
            words(
                i64::try_from(shikumi).unwrap_or(i64::MAX)
                    - i64::try_from(cargo).unwrap_or(i64::MAX)
            ),
            seconds(shikumi),
            seconds(cargo),
            if walls.len() > 1 { ", the medians" } else { "" }
        )
    }));
    out.push('\n');
    out.push_str(&wrap(&format!(
        "Its rustc: summed over the {} units both tools built, Shikumi's rustc {}. On Shikumi's \
         critical path it {}. These are rustc's own walls added up, which overlap across cores, \
         so they say where the build's time went rather than how long it took. {} unit(s) were \
         slower under Shikumi, and the five slowest carry {:.0}% of that.",
        comparison.units.len(),
        words(comparison.lost_ns),
        words(comparison.path_lost_ns),
        comparison.losing,
        comparison.top_five_share * 100.0
    )));
    // the units that carry the critical path's difference, the way it went: the path is what the
    // build's wall waits on, so its units are the ones worth reading first.
    let on_path: Vec<&Compared> = comparison.units.iter().filter(|u| u.on_path).collect();
    let pool = if on_path.is_empty() {
        comparison.units.iter().collect()
    } else {
        on_path
    };
    let slower = comparison.path_lost_ns >= 0;
    let mut carrying_units: Vec<&Compared> = pool
        .into_iter()
        .filter(|unit| (unit.lost_ns > 0) == slower && unit.lost_ns.unsigned_abs() >= SAME_NS)
        .collect();
    carrying_units.sort_by_key(|unit| std::cmp::Reverse(unit.lost_ns.unsigned_abs()));
    if !carrying_units.is_empty() {
        out.push_str("\nThe units that carry most of it:\n");
        for unit in carrying_units.iter().take(3) {
            out.push_str(&carrying(comparison, unit));
        }
    }
    let spreads = comparison.rounds > 1;
    let mut columns = vec![
        ("unit", Align::Left),
        ("path", Align::Left),
        ("Shikumi against Cargo", Align::Left),
        ("Shikumi wall (s)", Align::Right),
        ("Cargo wall (s)", Align::Right),
    ];
    if spreads {
        columns.extend([
            ("Shikumi spread (s)", Align::Right),
            ("Cargo spread (s)", Align::Right),
        ]);
    }
    columns.extend([
        ("Shikumi CPU (s)", Align::Right),
        ("Cargo CPU (s)", Align::Right),
    ]);
    // below five rounds no unit has a reading, and a column with nothing in it answers nothing.
    let readings = comparison
        .units
        .iter()
        .any(|unit| !reading_of(unit).is_empty());
    if readings {
        columns.push(("reading", Align::Left));
    }
    let mut table = Table::new(&columns);
    for unit in &comparison.units {
        let mut row = vec![
            unit.unit.to_string(),
            if unit.on_path { "on" } else { "off" }.to_owned(),
            direction(unit.lost_ns).replacen("Shikumi ", "", 1),
            seconds(unit.shikumi.wall.median),
            seconds(unit.cargo.wall.median),
        ];
        if spreads {
            row.extend([
                seconds(unit.shikumi.wall.spread),
                seconds(unit.cargo.wall.spread),
            ]);
        }
        row.extend([
            seconds(unit.shikumi.cpu.median),
            seconds(unit.cargo.cpu.median),
        ]);
        if readings {
            row.push(reading_of(unit));
        }
        table.row(row);
    }
    out.push_str("\nEvery unit both tools built, the most Shikumi lost first:\n\n");
    out.push_str(&table.render());
    if !comparison.only.is_empty() || !comparison.twice.is_empty() {
        out.push_str("\nUnits the tools didn't build alike:\n");
    }
    for (tool, unit) in &comparison.only {
        out.push_str(&format!("  only {} built {unit}\n", name(*tool)));
    }
    for (tool, unit) in &comparison.twice {
        out.push_str(&format!(
            "  {} ran rustc for {unit} more than once in a round\n",
            name(*tool)
        ));
    }
    let blocks = std::iter::once(("every unit".to_owned(), &comparison.common))
        .filter(|(_, flags)| **flags != Flags::default())
        .chain(
            comparison
                .flags
                .iter()
                .map(|(unit, flags)| (unit.to_string(), flags)),
        );
    for (whose, flags) in blocks {
        out.push_str(&format!("\nflags that differ for {whose}:\n"));
        for arg in &flags.only_shikumi {
            out.push_str(&format!("  only under Shikumi: {arg}\n"));
        }
        for arg in &flags.only_cargo {
            out.push_str(&format!("  only under Cargo: {arg}\n"));
        }
        for var in &flags.env {
            out.push_str(&format!("  {var}\n"));
        }
    }
    out.push_str(&crate::table::Terms::Comparison.line());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;

    /// a run of the unit `name` that took `wall` and `cpu` ms, with `args` after its name.
    // the comparison shows only what differs in what the tools asked rustc for. a package's
    // directory is named by the package, not where each tool keeps it, and a flag that spells
    // out rustc's default reads as leaving it off: jj's units differed by both alone, burying the
    // flags that did differ. a real difference still shows beside them.
    #[test]
    fn a_location_or_a_spelled_out_default_is_no_difference() {
        let with = |args: &[&str], dir: &str| RustcRun {
            env: vec![
                ("CARGO_PKG_NAME".to_owned(), "gix-attributes".to_owned()),
                ("CARGO_PKG_VERSION".to_owned(), "0.37.1".to_owned()),
                ("CARGO_MANIFEST_DIR".to_owned(), dir.to_owned()),
                (
                    "CARGO_MANIFEST_PATH".to_owned(),
                    format!("{dir}/Cargo.toml"),
                ),
            ],
            ..run("gix_attributes", 1, 1, args)
        };
        let shikumi = with(
            &[
                "-C",
                "opt-level=0",
                "-C",
                "debug-assertions=on",
                "-C",
                "overflow-checks=on",
                "--cfg",
                "x",
            ],
            "/nix/store/k84mnhm9mpj95r519545m0nn41di3rdq-gix-attributes-0.37.1-src",
        );
        let cargo = with(
            &[],
            "/home/u/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/gix-attributes-0.37.1",
        );
        assert_eq!(
            flags_of(&shikumi, &cargo),
            Flags {
                only_shikumi: vec!["--cfg x".to_owned()],
                only_cargo: Vec::new(),
                env: Vec::new(),
            }
        );
        // past opt-level 0, debug assertions are off unless asked for, so asking for them is a
        // difference.
        let optimized = with(&["-C", "opt-level=3", "-C", "debug-assertions=on"], "/a");
        let plain = with(&["-C", "opt-level=3"], "/b");
        assert_eq!(
            flags_of(&optimized, &plain).only_shikumi,
            ["-C debug-assertions=on"]
        );
    }

    /// `text`'s words with one space between, so a phrase reads the same wherever prose wrapped.
    fn words(text: &str) -> String {
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    fn run(name: &str, wall: u64, cpu: u64, args: &[&str]) -> RustcRun {
        let mut all = vec!["--crate-name".to_owned(), name.to_owned()];
        all.extend(args.iter().map(|arg| (*arg).to_owned()));
        RustcRun {
            args: all,
            env: vec![("CARGO_PKG_VERSION".to_owned(), "1.0.0".to_owned())],
            start_ns: 0,
            wall_ns: wall * MS,
            user_ns: cpu * MS,
            system_ns: 0,
            code: Some(0),
        }
    }

    /// the unit a lone run of `name` with no features or links joins as.
    fn unit(name: &str) -> Unit {
        crate::rustc_runs::joined_units(&[run(name, 0, 0, &[])])[0]
            .clone()
            .unwrap()
    }

    // two builds of one crate with the same features, each linking another build of a
    // dependency, are two units under either tool, as jj's pest and stacker were, and pair
    // across the tools by what they link, however each tool names its files.
    #[test]
    fn builds_of_one_crate_linking_other_builds_are_two_units() {
        let cargo = |name: &str, extra: &str, cfg: &[&str], externs: &[(&str, &str)]| {
            let mut args = vec!["-C".to_owned(), format!("extra-filename=-{extra}")];
            for feature in cfg {
                args.extend(["--cfg".to_owned(), format!("feature=\"{feature}\"")]);
            }
            for (crate_name, hash) in externs {
                args.extend([
                    "--extern".to_owned(),
                    format!("{crate_name}=/w/target/debug/deps/lib{crate_name}-{hash}.rmeta"),
                ]);
            }
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            run(name, 10, 10, &refs)
        };
        let shikumi = |name: &str, suffix: &str, cfg: &[&str], externs: &[(&str, &str)]| {
            let mut args = Vec::new();
            for feature in cfg {
                args.push(format!("--cfg=feature=\"{feature}\""));
            }
            for (crate_name, suffix) in externs {
                args.push(format!(
                    "--extern={crate_name}=/nix/store/.shikumi-{crate_name}-1.0.0-metadata{suffix}/lib{crate_name}.rmeta"
                ));
            }
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            let mut made = run(name, 20, 20, &refs);
            made.env.push((
                "out".to_owned(),
                format!("/nix/store/hash-{name}-1.0.0-codegen{suffix}"),
            ));
            made
        };
        let c = compare(&rounds(5, |_| {
            (
                vec![
                    shikumi("d", "", &["std"], &[]),
                    shikumi("d", "-v2", &["std", "extra"], &[]),
                    shikumi("p", "", &[], &[("d", "")]),
                    shikumi("p", "-v2", &[], &[("d", "-v2")]),
                ],
                vec![
                    cargo("d", "aa", &["std"], &[]),
                    cargo("d", "bb", &["std", "extra"], &[]),
                    cargo("p", "cc", &[], &[("d", "aa")]),
                    cargo("p", "dd", &[], &[("d", "bb")]),
                ],
            )
        }));
        assert!(c.twice.is_empty(), "{:?}", c.twice);
        assert!(c.only.is_empty(), "{:?}", c.only);
        assert_eq!(c.units.iter().filter(|u| u.unit.name == "p").count(), 2);
        assert_eq!(c.units.iter().filter(|u| u.unit.name == "d").count(), 2);
    }

    /// `count` rounds in which `each(round)` gives both tools' runs, nothing on the path.
    fn rounds(count: usize, each: impl Fn(u64) -> (Vec<RustcRun>, Vec<RustcRun>)) -> Vec<Round> {
        (0..count as u64)
            .map(|i| {
                let (shikumi, cargo) = each(i);
                Round {
                    shikumi,
                    cargo,
                    on_path: BTreeSet::new(),
                }
            })
            .collect()
    }

    fn of<'a>(comparison: &'a Comparison, name: &str) -> &'a Compared {
        comparison
            .units
            .iter()
            .find(|c| c.unit.name == name)
            .unwrap()
    }

    // a unit Shikumi's rustc took longer on at the same CPU waited inside rustc, and it's the
    // loss ranked first.
    #[test]
    fn a_slower_unit_at_equal_cpu_waited_in_rustc() {
        let c = compare(&rounds(5, |i| {
            (
                vec![
                    run("slow", 300 + i, 100 + i, &[]),
                    run("same", 100 + i, 100 + i, &[]),
                ],
                vec![
                    run("slow", 200 + i, 100 + i, &[]),
                    run("same", 100 + i, 100 + i, &[]),
                ],
            )
        }));
        assert_eq!(c.units[0].unit, unit("slow"));
        assert_eq!(c.units[0].lost_ns, (100 * MS) as i64);
        assert_eq!(
            c.units[0].reading,
            Some(Reading::Waited {
                slower: Tool::Shikumi
            })
        );
        assert_eq!(of(&c, "same").reading, Some(Reading::Same));
    }

    // more CPU at equal wall is different work, not waiting.
    #[test]
    fn more_cpu_at_equal_wall_is_more_work() {
        let c = compare(&rounds(5, |i| {
            (
                vec![run("a", 200 + i, 180 + i, &[])],
                vec![run("a", 200 + i, 100 + i, &[])],
            )
        }));
        assert_eq!(
            c.units[0].reading,
            Some(Reading::Work {
                more: Tool::Shikumi
            })
        );
    }

    // a flag one tool gives and the other doesn't is named, and nothing that differs only by
    // where each keeps its files is.
    #[test]
    fn a_differing_flag_is_named() {
        let c = compare(&rounds(5, |_| {
            (
                vec![
                    run("a", 1, 1, &["-C", "opt-level=1", "--out-dir", "/build/out"]),
                    run("b", 1, 1, &[]),
                ],
                vec![
                    run(
                        "a",
                        1,
                        1,
                        &["-C", "opt-level=2", "--out-dir", "/w/target/deps"],
                    ),
                    run("b", 1, 1, &[]),
                ],
            )
        }));
        let flags = &c.flags[&unit("a")];
        assert_eq!(flags.only_shikumi, ["-C opt-level=1"]);
        assert_eq!(flags.only_cargo, ["-C opt-level=2"]);
        assert!(flags.env.is_empty());
        assert!(!c.flags.contains_key(&unit("b")));
    }

    // what differs alike for every unit, such as the caller's environment Cargo's rustc inherits,
    // is said once, and each unit lists only what's left: under each unit it was jj's 37,132
    // lines, 250 units over again.
    #[test]
    fn what_every_unit_shares_is_said_once() {
        let with_env = |mut run: RustcRun, env: &[(&str, &str)]| {
            run.env
                .extend(env.iter().map(|(n, v)| ((*n).to_owned(), (*v).to_owned())));
            run
        };
        let c = compare(&rounds(5, |_| {
            (
                vec![
                    run("a", 1, 1, &["-C", "opt-level=1"]),
                    run("b", 1, 1, &["-C", "opt-level=1", "--cfg", "x"]),
                ],
                vec![
                    with_env(run("a", 1, 1, &[]), &[("EDITOR", "vi")]),
                    with_env(run("b", 1, 1, &[]), &[("EDITOR", "vi")]),
                ],
            )
        }));
        assert_eq!(c.common.only_shikumi, ["-C opt-level=1"]);
        assert_eq!(c.common.env, ["EDITOR: (unset) | (set)"]);
        assert!(!c.flags.contains_key(&unit("a")));
        assert_eq!(c.flags[&unit("b")].only_shikumi, ["--cfg x"]);
        let shown = render(&c, &[]);
        assert_eq!(shown.matches("EDITOR").count(), 1, "{shown}");
        assert!(
            shown.contains("flags that differ for every unit"),
            "{shown}"
        );
    }

    // a unit only one tool builds is a finding, not a row with a missing side.
    #[test]
    fn a_unit_only_one_tool_builds_is_a_finding() {
        let c = compare(&rounds(5, |_| {
            (
                vec![run("a", 1, 1, &[]), run("extra", 1, 1, &[])],
                vec![run("a", 1, 1, &[])],
            )
        }));
        assert_eq!(c.only, [(Tool::Shikumi, unit("extra"))]);
        assert!(c.units.iter().all(|u| u.unit.name != "extra"));
    }

    // a unit whose spread under one tool is much wider than under the other is named.
    #[test]
    fn a_unit_wide_under_one_tool_is_named() {
        let c = compare(&rounds(5, |i| {
            (
                vec![run("a", 200 + 60 * i, 100, &[])],
                vec![run("a", 200 + i, 100, &[])],
            )
        }));
        assert_eq!(c.units[0].wide, Some(Tool::Shikumi));
    }

    // a loss on the critical path can hide under a gain off it in the sum over every unit; the
    // path's own sum shows it.
    #[test]
    fn a_loss_on_the_path_hidden_by_a_gain_off_it_shows_in_the_path_s_sum() {
        let mut rounds = rounds(5, |i| {
            (
                vec![run("on", 300 + i, 100, &[]), run("off", 100 + i, 100, &[])],
                vec![run("on", 200 + i, 100, &[]), run("off", 200 + i, 100, &[])],
            )
        });
        for round in &mut rounds {
            round.on_path.insert(unit("on").base());
        }
        let c = compare(&rounds);
        assert_eq!(c.lost_ns, 0);
        assert_eq!(c.path_lost_ns, (100 * MS) as i64);
        assert!(of(&c, "on").on_path && !of(&c, "off").on_path);
    }

    // a loss spread thin across many units: the five that lost most hold a small share, beside
    // the count of units that lost anything.
    #[test]
    fn a_loss_spread_thin_is_a_small_top_five_share_of_many() {
        let c = compare(&rounds(5, |i| {
            let names: Vec<String> = (0..40).map(|n| format!("u{n}")).collect();
            (
                names.iter().map(|n| run(n, 110 + i, 100, &[])).collect(),
                names.iter().map(|n| run(n, 100 + i, 100, &[])).collect(),
            )
        }));
        assert_eq!(c.losing, 40);
        assert!(
            (c.top_five_share - 5.0 / 40.0).abs() < 1e-9,
            "{}",
            c.top_five_share
        );
    }

    // a run is on the path when the path names its package and most of its wall is inside the
    // path's stretches, by the clock the trace and the timer share: one mostly outside isn't, and
    // neither is one beside the path at the same time that the path doesn't name.
    #[test]
    fn a_run_the_path_names_and_mostly_inside_it_is_on_it() {
        let at = |name: &str, start: u64, wall: u64| RustcRun {
            start_ns: start * MS,
            ..run(name, wall, 1, &[])
        };
        let runs = [
            at("inside", 10, 100),
            at("edge", 80, 100),
            at("outside", 300, 50),
            at("beside", 10, 100),
        ];
        let path = OnPath {
            stretches: vec![(0, 120 * MS), (150 * MS, 160 * MS)],
            packages: ["inside", "edge", "outside"]
                .map(|name| (name.to_owned(), "1.0.0".to_owned()))
                .into(),
        };
        assert_eq!(on_path(&runs, &path), [unit("inside").base()].into());
        // a package's test binary has a crate name of its own: the path names the package.
        let mut test = at("runner", 10, 100);
        test.env
            .push(("CARGO_PKG_NAME".to_owned(), "inside".to_owned()));
        assert_eq!(on_path(std::slice::from_ref(&test), &path).len(), 1);
        assert_eq!(
            package_of("jj-lib-0.47.1-codegen"),
            Some(("jj_lib".to_owned(), "0.47.1".to_owned()))
        );
        assert_eq!(
            package_of("c0001-0.1.0-metadata-node"),
            Some(("c0001".to_owned(), "0.1.0".to_owned()))
        );
        assert_eq!(package_of("fetch"), None);
    }

    // a trace's span times are from its start, and the timer's from the machine's monotonic clock:
    // the path's stretches are put on the timer's clock by the header's start.
    #[test]
    fn the_path_s_stretches_are_on_the_monotonic_clock() {
        let (major, minor) = (
            shikumi_trace::TraceVersion::MAJOR,
            shikumi_trace::TraceVersion::MINOR,
        );
        let text = format!(
            r#"{{"kind":"header","schema_version":{{"major":{major},"minor":{minor}}},"started_at_unix_ms":1,"started_at_monotonic_ns":5000000000}}
{{"kind":"span","step":"compile","unit":"a-1.0.0-codegen","start_ns":10,"end_ns":30,"released":[{{"kind":"start"}}],"runtime_thread":null,"stopped":false,"task":null}}
"#
        );
        let lines = shikumi_trace::read(&text).unwrap();
        let path = path_stretches(&lines);
        assert_eq!(path.stretches, [(5_000_000_010, 5_000_000_030)]);
        assert_eq!(path.packages, [("a".to_owned(), "1.0.0".to_owned())].into());
    }

    // four rounds give no unit a verdict, and five do; the report says which.
    #[test]
    fn no_verdict_below_five_rounds_and_one_at_five() {
        let each = |i: u64| {
            (
                vec![run("a", 300 + i, 100, &[])],
                vec![run("a", 200 + i, 100, &[])],
            )
        };
        let four = compare(&rounds(4, each));
        assert_eq!(four.units[0].reading, None);
        assert!(words(&render(&four, &[])).contains("fewer than 5, so no unit gets a verdict"));
        let five = compare(&rounds(5, each));
        assert!(five.units[0].reading.is_some());
        assert!(!words(&render(&five, &[])).contains("no unit gets a verdict"));
    }

    // the report opens by saying how far apart the tools were, which way, and on which unit, so a
    // reader learns what the gap is before any table: a planted round where one unit on the
    // critical path took Shikumi 2 s longer names that unit, the 2 s, the direction in words and
    // the flag only it was given. its table lines up, cut to what answers the question: one round
    // has no spreads and no readings, so neither gets a column.
    #[test]
    fn the_summary_names_the_gap_its_direction_and_the_unit_that_carries_it() {
        let round = Round {
            shikumi: vec![
                run(
                    "slowlib",
                    3000,
                    2900,
                    &["--edition=2024", "-C", "opt-level=1"],
                ),
                run("quick", 400, 390, &["--edition=2024"]),
            ],
            cargo: vec![
                run("slowlib", 1000, 980, &["--edition", "2024"]),
                run("quick", 400, 390, &["--edition", "2024"]),
            ],
            on_path: [unit("slowlib").base()].into(),
        };
        let comparison = compare(&[round]);
        let walls = [Walls {
            round: 0,
            shikumi_ns: 12_500 * MS,
            cargo_ns: 10_000 * MS,
        }];
        let shown = render(&comparison, &walls);
        let opening = shown
            .split("\nThe units that carry most of it")
            .next()
            .unwrap();
        assert!(
            opening
                .lines()
                .all(|line| line.chars().count() <= crate::table::WIDTH),
            "the opening isn't wrapped to the terminal's width:\n{opening}"
        );
        let summary = words(opening);
        let build = "The build: over 1 round(s), Shikumi's cold build was slower by 2.50 s, 12.50 s \
                     against Cargo's 10.00 s.";
        let rustc = "Shikumi's rustc was slower by 2.00 s";
        assert!(
            summary.contains(build)
                && summary.find(build) < summary.find(rustc)
                && summary.contains("On Shikumi's critical path it was slower by 2.00 s"),
            "the build's wall doesn't come first: {summary}"
        );
        assert!(
            words(&render(&comparison, &[])).contains("hold no round of the cold row"),
            "a job with no walls to set against each other doesn't say so"
        );
        assert!(
            shown.ends_with(&crate::table::Terms::Comparison.line()),
            "the comparison doesn't say where its terms are defined"
        );
        assert!(
            shown.contains(&format!(
                "  {}\n    Shikumi slower by 2.00 s: wall 3.00 s against 1.00 s, CPU 2.90 s \
                 against 0.98 s.\n    the flags that differ for it alone:\n      only under \
                 Shikumi: -C opt-level=1\n",
                comparison.units[0].unit
            )),
            "{shown}"
        );
        let table: Vec<&str> = shown
            .lines()
            .skip_while(|line| !line.starts_with("unit "))
            .take_while(|line| !line.is_empty())
            .collect();
        assert_eq!(
            table[0]
                .split("  ")
                .filter(|title| !title.is_empty())
                .count(),
            7,
            "the table isn't cut to the seven columns a single round has: {}",
            table[0]
        );
        let at = |line: &str| line.find("slower").or_else(|| line.find("the same"));
        let column = at(table[0]
            .replace("Shikumi against Cargo", "slower           ")
            .as_str());
        assert!(
            table[2..].iter().all(|line| at(line) == column),
            "the direction column doesn't line up:\n{}",
            table.join("\n")
        );
    }
}
