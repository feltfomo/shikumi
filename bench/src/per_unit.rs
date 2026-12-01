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

impl Tool {
    fn name(self) -> &'static str {
        match self {
            Self::Shikumi => "shikumi",
            Self::Cargo => "cargo",
        }
    }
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

fn ms(ns: u64) -> String {
    format!("{:.1}", ns as f64 / 1e6)
}

fn signed_ms(ns: i64) -> String {
    format!("{:+.1}", ns as f64 / 1e6)
}

/// the comparison as a person reads it.
pub fn render(comparison: &Comparison) -> String {
    let mut out = format!(
        "per-unit compiler comparison over {} round(s){}\n\n",
        comparison.rounds,
        if comparison.rounds < MIN_ROUNDS {
            format!(": fewer than {MIN_ROUNDS}, so no unit gets a verdict")
        } else {
            String::new()
        }
    );
    out.push_str(&format!(
        "lost by Shikumi: {} ms over every unit, {} ms over its critical path's; {} unit(s) lost \
         anything, the five that lost most {:.0}% of it\n\n",
        signed_ms(comparison.lost_ns),
        signed_ms(comparison.path_lost_ns),
        comparison.losing,
        comparison.top_five_share * 100.0
    ));
    out.push_str(
        "| unit | path | lost ms | shikumi wall ms (spread) | cargo wall ms (spread) | shikumi cpu ms \
         (spread) | cargo cpu ms (spread) | reading | wide |\n|---|---|---|---|---|---|---|---|---|\n",
    );
    for unit in &comparison.units {
        let reading = match unit.reading {
            None => "-".to_owned(),
            Some(Reading::Same) => "same".to_owned(),
            Some(Reading::Waited { slower }) => format!("{} waited in rustc", slower.name()),
            Some(Reading::Work { more }) => format!("{} did more work", more.name()),
        };
        out.push_str(&format!(
            "| {} | {} | {} | {} ({}) | {} ({}) | {} ({}) | {} ({}) | {reading} | {} |\n",
            unit.unit,
            if unit.on_path { "on" } else { "off" },
            signed_ms(unit.lost_ns),
            ms(unit.shikumi.wall.median),
            ms(unit.shikumi.wall.spread),
            ms(unit.cargo.wall.median),
            ms(unit.cargo.wall.spread),
            ms(unit.shikumi.cpu.median),
            ms(unit.shikumi.cpu.spread),
            ms(unit.cargo.cpu.median),
            ms(unit.cargo.cpu.spread),
            unit.wide.map_or("-", Tool::name),
        ));
    }
    for (tool, unit) in &comparison.only {
        out.push_str(&format!("\nfinding: only {} built {unit}", tool.name()));
    }
    for (tool, unit) in &comparison.twice {
        out.push_str(&format!(
            "\nfinding: {} ran rustc for {unit} more than once in a round",
            tool.name()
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
        out.push_str(&format!(
            "\n\nflags that differ for {whose} (shikumi | cargo):"
        ));
        for arg in &flags.only_shikumi {
            out.push_str(&format!("\n  only under shikumi: {arg}"));
        }
        for arg in &flags.only_cargo {
            out.push_str(&format!("\n  only under cargo: {arg}"));
        }
        for var in &flags.env {
            out.push_str(&format!("\n  {var}"));
        }
    }
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;

    /// a run of the unit `name` that took `wall` and `cpu` ms, with `args` after its name.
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
                        &["-C", "opt-level=0", "--out-dir", "/w/target/deps"],
                    ),
                    run("b", 1, 1, &[]),
                ],
            )
        }));
        let flags = &c.flags[&unit("a")];
        assert_eq!(flags.only_shikumi, ["-C opt-level=1"]);
        assert_eq!(flags.only_cargo, ["-C opt-level=0"]);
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
        let shown = render(&c);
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
        let text = concat!(
            r#"{"kind":"header","schema_version":{"major":13,"minor":8},"started_at_unix_ms":1,"#,
            r#""started_at_monotonic_ns":5000000000}"#,
            "\n",
            r#"{"kind":"span","step":"compile","unit":"a-1.0.0-codegen","start_ns":10,"end_ns":30,"#,
            r#""released":[{"kind":"start"}],"runtime_thread":null,"stopped":false,"task":null}"#,
            "\n",
        );
        let lines = shikumi_trace::read(text).unwrap();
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
        assert!(render(&four).contains("fewer than 5, so no unit gets a verdict"));
        let five = compare(&rounds(5, each));
        assert!(five.units[0].reading.is_some());
        assert!(!render(&five).contains("no unit gets a verdict"));
    }
}
