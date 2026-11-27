//! each gate run's times: its wall, the time before its first build starts and each derivation's
//! build, kept for the last green run under the checkout's `.runtime/`, and what grew against it.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::time::Duration;

use nixlog::shown_name;

/// a part grows when it took more than this much longer than in the last green run, as a fraction.
const GROWTH: f64 = 0.10;

/// and by more than this: a build of under a second moves by a tenth from scheduling alone, so
/// its ratio would name noise every run.
const FLOOR: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Times {
    pub(crate) wall: Duration,
    /// Nix's evaluation of the checks and its fetches; `None` when nothing was built.
    pub(crate) before_first_build: Option<Duration>,
    /// by the derivation's shown name, so a run compares with another over a changed tree, whose
    /// derivations have other hashes.
    pub(crate) builds: BTreeMap<String, Built>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Built {
    /// how many builds had this name, such as a VM test's `closure-info`s.
    pub(crate) count: u32,
    /// their walls summed.
    pub(crate) wall: Duration,
}

/// the build activities seen so far in one run, by Nix's activity id.
#[derive(Debug, Default)]
pub(crate) struct Timing {
    first_build: Option<Duration>,
    running: HashMap<u64, (String, Duration)>,
    builds: BTreeMap<String, Built>,
}

impl Timing {
    pub(crate) fn start(&mut self, id: u64, derivation: &str, at: Duration) {
        self.first_build.get_or_insert(at);
        self.running
            .insert(id, (shown_name(derivation).to_owned(), at));
    }

    /// a stop for an id that isn't a running build is another activity's, and changes nothing.
    pub(crate) fn stop(&mut self, id: u64, at: Duration) {
        if let Some((name, started)) = self.running.remove(&id) {
            let built = self.builds.entry(name).or_insert(Built {
                count: 0,
                wall: Duration::ZERO,
            });
            built.count += 1;
            built.wall += at.saturating_sub(started);
        }
    }

    pub(crate) fn running_name(&self, id: u64) -> Option<&str> {
        self.running.get(&id).map(|(name, _)| name.as_str())
    }

    /// a build still running when Nix's log ended, as on an interrupted run, has no wall and is
    /// left out.
    pub(crate) fn finish(self, wall: Duration) -> Times {
        Times {
            wall,
            before_first_build: self.first_build,
            builds: self.builds,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Part<'a> {
    BeforeFirstBuild,
    Build(&'a str),
}

impl fmt::Display for Part<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Part::BeforeFirstBuild => f.write_str("before the first build"),
            Part::Build(name) => f.write_str(name),
        }
    }
}

#[derive(Debug, PartialEq)]
pub(crate) struct Grown<'a> {
    pub(crate) part: Part<'a>,
    pub(crate) last: Duration,
    pub(crate) this: Duration,
}

impl Times {
    fn parts(&self) -> impl Iterator<Item = (Part<'_>, Duration)> {
        let before = self
            .before_first_build
            .map(|at| (Part::BeforeFirstBuild, at));
        before.into_iter().chain(
            self.builds
                .iter()
                .map(|(name, built)| (Part::Build(name.as_str()), built.wall)),
        )
    }

    /// every part this run shares with `last` that grew past both bounds, the largest rise first.
    pub(crate) fn grown_from<'a>(&'a self, last: &Times) -> Vec<Grown<'a>> {
        let before: BTreeMap<_, _> = last.parts().collect();
        let mut grown: Vec<_> = self
            .parts()
            .filter_map(|(part, this)| {
                let last = *before.get(&part)?;
                let rise = this.saturating_sub(last);
                (rise > FLOOR && rise.as_secs_f64() > last.as_secs_f64() * GROWTH)
                    .then_some(Grown { part, last, this })
            })
            .collect();
        grown.sort_by_key(|g| std::cmp::Reverse(g.this - g.last));
        grown
    }

    /// builds `last` didn't have that took longer than the floor, longest first.
    pub(crate) fn new_since<'a>(&'a self, last: &Times) -> Vec<(&'a str, Duration)> {
        let mut new: Vec<_> = self
            .builds
            .iter()
            .filter(|(name, built)| !last.builds.contains_key(*name) && built.wall > FLOOR)
            .map(|(name, built)| (name.as_str(), built.wall))
            .collect();
        new.sort_by_key(|(_, wall)| std::cmp::Reverse(*wall));
        new
    }
}

/// the last green run's times as the gate keeps them, with when that run ended.
#[derive(Debug, PartialEq)]
pub(crate) struct Kept {
    /// seconds since the Unix epoch.
    pub(crate) ended: u64,
    pub(crate) times: Times,
}

/// the kept file's first line; a file with any other is from another format and is not compared.
const HEADER: &str = "shikumi-gate-times 1";

/// the kept file's line kinds, one per line after the header, each a word and its values.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Key {
    Ended,
    Wall,
    BeforeFirstBuild,
    Build,
}

impl Key {
    const ALL: [Key; 4] = [Key::Ended, Key::Wall, Key::BeforeFirstBuild, Key::Build];

    fn word(self) -> &'static str {
        match self {
            Key::Ended => "ended",
            Key::Wall => "wall",
            Key::BeforeFirstBuild => "before-first-build",
            Key::Build => "build",
        }
    }
}

#[derive(Debug, PartialEq)]
pub(crate) struct UnreadRecord(String);

impl fmt::Display for UnreadRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UnreadRecord {}

impl Kept {
    /// one line per entry; a derivation's name never holds whitespace, so a line splits on it.
    pub(crate) fn render(&self) -> String {
        let seconds = |d: Duration| format!("{:.3}", d.as_secs_f64());
        let mut out = format!("{HEADER}\n");
        out += &format!("{} {}\n", Key::Ended.word(), self.ended);
        out += &format!("{} {}\n", Key::Wall.word(), seconds(self.times.wall));
        if let Some(at) = self.times.before_first_build {
            out += &format!("{} {}\n", Key::BeforeFirstBuild.word(), seconds(at));
        }
        for (name, built) in &self.times.builds {
            out += &format!(
                "{} {} {} {name}\n",
                Key::Build.word(),
                built.count,
                seconds(built.wall)
            );
        }
        out
    }

    pub(crate) fn parse(text: &str) -> Result<Kept, UnreadRecord> {
        let mut lines = text.lines();
        if lines.next() != Some(HEADER) {
            return Err(UnreadRecord(format!("its first line isn't `{HEADER}`")));
        }
        let (mut ended, mut wall, mut before_first_build) = (None, None, None);
        let mut builds = BTreeMap::new();
        for line in lines {
            let bad = || UnreadRecord(format!("line `{line}` doesn't parse"));
            let seconds = |word: Option<&str>| -> Result<Duration, UnreadRecord> {
                let s: f64 = word.ok_or_else(bad)?.parse().map_err(|_| bad())?;
                Duration::try_from_secs_f64(s).map_err(|_| bad())
            };
            let mut words = line.split_whitespace();
            let word = words.next().ok_or_else(bad)?;
            let key = Key::ALL
                .into_iter()
                .find(|key| key.word() == word)
                .ok_or_else(bad)?;
            match key {
                Key::Ended => {
                    ended = Some(words.next().ok_or_else(bad)?.parse().map_err(|_| bad())?)
                }
                Key::Wall => wall = Some(seconds(words.next())?),
                Key::BeforeFirstBuild => before_first_build = Some(seconds(words.next())?),
                Key::Build => {
                    let count = words.next().ok_or_else(bad)?.parse().map_err(|_| bad())?;
                    let wall = seconds(words.next())?;
                    let name = words.next().ok_or_else(bad)?;
                    builds.insert(name.to_owned(), Built { count, wall });
                }
            }
            if words.next().is_some() {
                return Err(bad());
            }
        }
        let missing = |key: Key| UnreadRecord(format!("it has no `{}` line", key.word()));
        Ok(Kept {
            ended: ended.ok_or_else(|| missing(Key::Ended))?,
            times: Times {
                wall: wall.ok_or_else(|| missing(Key::Wall))?,
                before_first_build,
                builds,
            },
        })
    }
}

/// what the gate prints after Nix: this run's wall against the last green run's, then every part
/// that grew and every new build.
pub(crate) fn report(this: &Times, last: &Kept, now: u64) -> Vec<String> {
    let ago = now.saturating_sub(last.ended) as f64 / 3600.0;
    let mut lines = vec![format!(
        "gate: {:.1} s, against {:.1} s for the last green gate {ago:.1} h ago, {}",
        this.wall.as_secs_f64(),
        last.times.wall.as_secs_f64(),
        change(last.times.wall, this.wall)
    )];
    let grown = this.grown_from(&last.times);
    if grown.is_empty() {
        lines.push("gate: no part grew by more than 10%".to_owned());
    }
    for g in grown {
        lines.push(format!(
            "gate: grew by more than 10%: {}, {:.1} s against {:.1} s, {}",
            g.part,
            g.this.as_secs_f64(),
            g.last.as_secs_f64(),
            change(g.last, g.this)
        ));
    }
    for (name, wall) in this.new_since(&last.times) {
        lines.push(format!(
            "gate: new since the last green gate: {name}, {:.1} s",
            wall.as_secs_f64()
        ));
    }
    lines
}

fn change(last: Duration, this: Duration) -> String {
    if last.is_zero() {
        return "from nothing".to_owned();
    }
    let percent = (this.as_secs_f64() / last.as_secs_f64() - 1.0) * 100.0;
    format!("{percent:+.1}%")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(seconds: f64) -> Duration {
        Duration::from_secs_f64(seconds)
    }

    fn times(wall: f64, before: f64, builds: &[(&str, f64)]) -> Times {
        Times {
            wall: s(wall),
            before_first_build: Some(s(before)),
            builds: builds
                .iter()
                .map(|(name, wall)| {
                    let built = Built {
                        count: 1,
                        wall: s(*wall),
                    };
                    ((*name).to_owned(), built)
                })
                .collect(),
        }
    }

    // a planted pair from g25 and g29's records: the time before the first build and the binaries'
    // compile grew past a tenth and are named, largest rise first; clippy moved under a tenth and a
    // lint by more than a tenth but under the floor, so neither is named.
    #[test]
    fn a_part_that_grew_by_more_than_a_tenth_is_named() {
        let last = times(
            457.45,
            35.58,
            &[
                ("shikumi-binaries-0.1.0", 259.98),
                ("clippy", 80.0),
                ("lint-pipes", 0.04),
            ],
        );
        let this = times(
            599.54,
            128.43,
            &[
                ("shikumi-binaries-0.1.0", 320.92),
                ("clippy", 87.08),
                ("lint-pipes", 0.40),
            ],
        );
        let named: Vec<_> = this
            .grown_from(&last)
            .into_iter()
            .map(|g| g.part.to_string())
            .collect();
        assert_eq!(named, ["before the first build", "shikumi-binaries-0.1.0"]);
    }

    // the same parts, each within a tenth of the last green run or shorter, name nothing.
    #[test]
    fn a_run_where_nothing_grew_by_a_tenth_names_nothing() {
        let last = times(
            450.0,
            35.58,
            &[("shikumi-binaries-0.1.0", 259.98), ("nextest", 182.93)],
        );
        let this = times(
            470.0,
            38.0,
            &[("shikumi-binaries-0.1.0", 280.0), ("nextest", 150.0)],
        );
        assert_eq!(this.grown_from(&last), []);
        let report = report(
            &this,
            &Kept {
                ended: 0,
                times: last,
            },
            7200,
        );
        assert_eq!(
            report,
            [
                "gate: 470.0 s, against 450.0 s for the last green gate 2.0 h ago, +4.4%",
                "gate: no part grew by more than 10%",
            ]
        );
    }

    // a build the last green run didn't have isn't growth, but one past the floor is named as new.
    #[test]
    fn a_new_build_past_the_floor_is_named_new() {
        let last = times(10.0, 1.0, &[("clippy", 5.0)]);
        let this = times(
            10.0,
            1.0,
            &[
                ("clippy", 5.0),
                ("vm-test-run-x", 90.0),
                ("closure-info", 0.1),
            ],
        );
        assert_eq!(this.grown_from(&last), []);
        assert_eq!(this.new_since(&last), [("vm-test-run-x", s(90.0))]);
    }

    // builds of one name add up; a stop for another activity, or a build left running, adds
    // nothing; the first build's start is the time before it.
    #[test]
    fn timing_sums_builds_by_name() {
        let mut timing = Timing::default();
        timing.start(1, "/nix/store/a-closure-info.drv", s(10.0));
        timing.start(2, "/nix/store/b-closure-info.drv", s(11.0));
        timing.start(3, "/nix/store/c-nextest.drv", s(12.0));
        timing.stop(1, s(12.0));
        timing.stop(9, s(13.0));
        timing.stop(2, s(14.0));
        let times = timing.finish(s(20.0));
        assert_eq!(times.before_first_build, Some(s(10.0)));
        assert_eq!(
            times.builds.into_iter().collect::<Vec<_>>(),
            [(
                "closure-info".to_owned(),
                Built {
                    count: 2,
                    wall: s(5.0)
                }
            )]
        );
    }

    // what the gate keeps reads back as it was, to the millisecond it's written at.
    #[test]
    fn a_kept_record_reads_back() {
        let kept = Kept {
            ended: 1_764_000_000,
            times: times(599.54, 128.43, &[("clippy", 87.08), ("nextest", 229.31)]),
        };
        assert_eq!(Kept::parse(&kept.render()), Ok(kept));
    }

    // a file from another format, or one cut short, isn't compared with.
    #[test]
    fn a_broken_record_is_refused() {
        for text in [
            "",
            "shikumi-gate-times 2\nended 1\nwall 1.0\n",
            "shikumi-gate-times 1\nwall 1.0\n",
            "shikumi-gate-times 1\nended 1\nwall x\n",
            "shikumi-gate-times 1\nended 1\nwall 1.0\nbuild 1 2.0\n",
            "shikumi-gate-times 1\nended 1\nwall 1.0 extra\n",
            "shikumi-gate-times 1\nended 1\nwall -1.0\n",
        ] {
            assert!(Kept::parse(text).is_err(), "{text:?}");
        }
    }
}
