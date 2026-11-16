//! what let each step of a build start, and the check that holds a build to it: a step starts as
//! soon as the data it needs exists, and waits otherwise only for a bounded resource that's full.
//! the rule, and why it's checked rather than reviewed, is in docs/explanation/architecture.md,
//! under Execution.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use shikumi_contract::Text;

use crate::{Interval, Span, Step};

/// a span's place among a trace's spans, in the order they're written, which is the order they
/// were recorded: a span is recorded when it ends, so whatever released one was recorded first.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(transparent)]
pub struct SpanId(pub(crate) u32);

impl SpanId {
    pub fn index(self) -> usize {
        self.0 as usize
    }
}

/// declares [`Resource`] once: the enum, [`Resource::ALL`] and [`Resource::name`] come from the
/// one list below.
macro_rules! resources {
    ($($(#[doc = $doc:literal])* $resource:ident = $name:literal,)*) => {
        /// a bounded resource a step can queue for once the data it needs exists. these and data
        /// are the only reasons a step may wait.
        #[derive(
            Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
            JsonSchema,
        )]
        pub enum Resource {
            $($(#[doc = $doc])* #[serde(rename = $name)] $resource,)*
        }

        impl Resource {
            /// every resource, in the list's order.
            pub const ALL: &'static [Resource] = &[$(Resource::$resource,)*];

            /// the resource's name, as traces and records write it.
            pub const fn name(self) -> &'static str {
                match self {
                    $(Self::$resource => $name,)*
                }
            }
        }
    };
}

resources! {
    /// a thread of the data-parallel pool or the runtime's blocking pool.
    Core = "core",
    /// a pooled connection to the daemon.
    Connection = "connection",
    /// the state database's write lock.
    WriteLock = "write-lock",
    /// one of the engine's build slots, which bound how many units' processes run at once: a
    /// slot is held only for its process's run.
    BuildSlot = "build-slot",
    /// the engine's room for units' work around their processes' runs, outside any build slot:
    /// seeding, setting up, waiting for inputs and addressing and queueing outputs.
    UnitWork = "unit-work",
    /// the build's quiet: while any of its units' processes runs, Shikumi does no file work of
    /// its own that can wait, so such work queues for the last one to end.
    Quiet = "quiet",
    /// the build's room for the owned outputs it holds until its units are done.
    OutputRoom = "output-room",
    /// the lock on one key's warm session in the worktree.
    SessionLock = "session-lock",
    /// the worktree's ingest owner, adding what an earlier build in it returned before its adds
    /// landed, which a build waits for before it reads the worktree's generations.
    Ingest = "ingest",
}

/// one reason a step started when it did.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Release {
    /// the command's start: the step needs nothing another step makes.
    Start,
    /// data another step made, which exists once that step's span ends.
    After { span: SpanId },
    /// data another unit's step wrote part way through its run, as a fused pair's process writes
    /// its metadata, at `at_ns`: as written, nanoseconds after the trace started, inside a span of
    /// that step and unit, which may be written later, since the step is still running.
    Partway { step: Step, unit: Text, at_ns: u64 },
    /// a bounded resource that was full. as written, both times are nanoseconds after the trace
    /// started; [`crate::Trace::record`] takes them as monotonic-clock readings.
    Queued {
        resource: Resource,
        asked_ns: u64,
        granted_ns: u64,
    },
}

impl Release {
    /// the release with each of its times, monotonic-clock readings or offsets from a trace's
    /// start, passed through `map`, or `None` if `map` gives none for one.
    pub fn map_times(&self, map: impl Fn(u64) -> Option<u64>) -> Option<Release> {
        Some(match *self {
            Release::Queued {
                resource,
                asked_ns,
                granted_ns,
            } => Release::Queued {
                resource,
                asked_ns: map(asked_ns)?,
                granted_ns: map(granted_ns)?,
            },
            Release::Partway {
                step,
                ref unit,
                at_ns,
            } => Release::Partway {
                step,
                unit: unit.clone(),
                at_ns: map(at_ns)?,
            },
            Release::Start | Release::After { .. } => self.clone(),
        })
    }
}

/// what releases the next step of a sequence: the data it waits for, and any resource it queued
/// for since. recording a step through it, with [`crate::Trace::step`] or
/// [`crate::Trace::time_step`], makes that step the data the next one waits for, so a sequence of
/// steps names each one's reason without restating it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chain {
    released: Vec<Release>,
}

impl Chain {
    /// a sequence the command's start releases.
    pub fn start() -> Self {
        Self {
            released: vec![Release::Start],
        }
    }

    /// a sequence `span`'s data releases.
    pub fn after(span: SpanId) -> Self {
        Self {
            released: vec![Release::After { span }],
        }
    }

    /// a sequence released by each of `released`.
    pub fn of(released: Vec<Release>) -> Self {
        Self { released }
    }

    pub fn released(&self) -> &[Release] {
        &self.released
    }

    /// the next step waits for `release` too.
    pub fn wait(&mut self, release: Release) {
        if !self.released.contains(&release) {
            self.released.push(release);
        }
    }

    /// the next step waits for a resource it asked for at `asked_ns` and was granted at
    /// `granted_ns`, both monotonic-clock readings.
    pub fn queued(&mut self, resource: Resource, asked_ns: u64, granted_ns: u64) {
        self.wait(Release::Queued {
            resource,
            asked_ns,
            granted_ns,
        });
    }

    /// the next step waits for `span`'s data too.
    pub fn wait_for(&mut self, span: SpanId) {
        self.wait(Release::After { span });
    }

    /// the next step waits for everything `other` waits for too.
    pub fn join(&mut self, other: &Chain) {
        self.join_all([other]);
    }

    /// the next step waits for everything each of `others` waits for too, each reason once, in
    /// one pass: a unit waits for every library below it, so a pairwise check would grow with
    /// the square of its inputs.
    pub fn join_all<'a>(&mut self, others: impl IntoIterator<Item = &'a Chain>) {
        let mut seen: std::collections::HashSet<Release> = self.released.iter().cloned().collect();
        for other in others {
            for release in &other.released {
                if seen.insert(release.clone()) {
                    self.released.push(release.clone());
                }
            }
        }
    }

    /// `span` was just recorded from this chain: the next step waits for its data alone.
    pub fn followed(&mut self, span: SpanId) {
        self.released.clear();
        self.released.push(Release::After { span });
    }
}

/// how late a step may start after what released it, for the runtime to schedule its task and
/// for the bookkeeping no span names in between. a later start means the step waited for
/// something it didn't record.
pub const SCHEDULING_BOUND_NS: u64 = 5_000_000;

/// a step that started later than its recorded reasons allow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Late {
    pub span: SpanId,
    pub step: Step,
    pub unit: Option<Text>,
    pub what: Lateness,
    /// when the reasons let it start, or ask, in nanoseconds after the trace started.
    pub allowed_ns: u64,
    /// when it started, or asked.
    pub at_ns: u64,
}

/// which moment of a step was late.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Lateness {
    /// the step started later than its data and any resource it queued for allow.
    Started,
    /// the step asked for a resource later than its data allows.
    Asked,
}

impl std::fmt::Display for Late {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let what = match self.what {
            Lateness::Started => "started",
            Lateness::Asked => "queued",
        };
        write!(f, "span {} ({}", self.span.0, self.step.name())?;
        if let Some(unit) = &self.unit {
            write!(f, " of {}", unit.as_str())?;
        }
        write!(
            f,
            ") {what} {:.3} ms after its recorded reasons allowed",
            (self.at_ns - self.allowed_ns) as f64 / 1e6
        )
    }
}

/// every step in `spans` that started, or asked for a resource, more than
/// [`SCHEDULING_BOUND_NS`] after its recorded reasons allow. `spans` are a read trace's, whose
/// releases [`crate::read`] has checked name earlier spans.
pub fn late(spans: &[Span]) -> Vec<Late> {
    let mut late = Vec::new();
    for (index, span) in spans.iter().enumerate() {
        let data = span
            .released()
            .iter()
            .filter_map(|release| match release {
                Release::Start => Some(0),
                Release::After { span } => Some(spans[span.index()].end_ns()),
                Release::Partway { at_ns, .. } => Some(*at_ns),
                Release::Queued { .. } => None,
            })
            .max()
            .unwrap_or(0);
        // resources taken in turn, as a slot and then a token, are released in that order: each
        // is asked for once the data exists and every resource before it was granted.
        let mut allowed = data;
        for release in span.released() {
            if let Release::Queued {
                asked_ns,
                granted_ns,
                ..
            } = *release
            {
                if asked_ns > allowed + SCHEDULING_BOUND_NS {
                    late.push(Late {
                        span: SpanId(index as u32),
                        step: span.step(),
                        unit: span.unit().cloned(),
                        what: Lateness::Asked,
                        allowed_ns: allowed,
                        at_ns: asked_ns,
                    });
                }
                allowed = allowed.max(granted_ns);
            }
        }
        if span.start_ns() > allowed + SCHEDULING_BOUND_NS {
            late.push(Late {
                span: SpanId(index as u32),
                step: span.step(),
                unit: span.unit().cloned(),
                what: Lateness::Started,
                allowed_ns: allowed,
                at_ns: span.start_ns(),
            });
        }
    }
    late
}

/// each unit's spans of each step, which a release part way through one names: a release looks
/// among its own unit's few rather than every span of the build.
pub(crate) struct Covering<'a> {
    of: std::collections::HashMap<(Step, &'a str), Vec<(usize, &'a Span)>>,
}

impl<'a> Covering<'a> {
    pub(crate) fn new(spans: impl IntoIterator<Item = &'a Span>) -> Self {
        let mut of: std::collections::HashMap<(Step, &str), Vec<(usize, &Span)>> =
            std::collections::HashMap::new();
        for (index, span) in spans.into_iter().enumerate() {
            if let Some(unit) = span.unit() {
                of.entry((span.step(), unit.as_str()))
                    .or_default()
                    .push((index, span));
            }
        }
        Self { of }
    }

    /// the span of `step` for `unit` that `at_ns` falls in, by its place among the spans: after
    /// its start, since the step had to start before it said anything, and no later than its end.
    /// a span can't cover a release at its own start, so following releases part way never
    /// comes back to a span.
    pub(crate) fn covering(&self, step: Step, unit: &Text, at_ns: u64) -> Option<usize> {
        self.of
            .get(&(step, unit.as_str()))?
            .iter()
            .find(|(_, span)| span.start_ns() < at_ns && at_ns <= span.end_ns())
            .map(|(index, _)| *index)
    }
}

/// what a stretch of a build's critical path was spent on.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Critical {
    /// before the build's trace started: the command starting up, which no step of its trace
    /// covers.
    Startup,
    /// a step's own run: for a compile or a link whose program said when its tool ran, the
    /// program's work around the tool.
    Step { step: Step },
    /// the tool a compile or link runs, such as rustc, from its start to its exit as its program
    /// said: the only time on the path nothing Shikumi does around it can make shorter.
    Tool { step: Step },
    /// a compile or link whose program didn't say when its tool ran, so its time can't be told
    /// apart into the tool's and the program's.
    Untimed { step: Step },
    /// a bounded resource that was full.
    Queued { resource: Resource },
    /// between what released a step and its start: a wait its trace doesn't say.
    Unrecorded,
    /// after the build's last step ended, until the build did.
    Ended,
}

impl Critical {
    /// whether the time is the compiler's or the linker's own, which nothing Shikumi does
    /// around them can make shorter: the floor a build's wall time is held to. a compile's span
    /// counts only for the part its tool ran.
    pub fn floor(self) -> bool {
        matches!(self, Self::Tool { .. })
    }

    /// what a step's run on the path counts as, in the stretch from `from` to `to` of a run of
    /// `step` whose unit's tool ran over `tool`, if its program said: a compile's or a link's split
    /// into its tool's part and the rest, and any other step's whole.
    fn split(step: Step, tool: Option<Interval>, from: u64, to: u64) -> [(Self, u64); 2] {
        let whole = to.saturating_sub(from);
        if !matches!(step, Step::Compile | Step::Link) {
            return [(Self::Step { step }, whole), (Self::Step { step }, 0)];
        }
        match tool {
            Some(tool) => {
                let ran = to.min(tool.end_ns).saturating_sub(from.max(tool.start_ns));
                [
                    (Self::Tool { step }, ran),
                    (Self::Step { step }, whole - ran),
                ]
            }
            None => [(Self::Untimed { step }, whole), (Self::Untimed { step }, 0)],
        }
    }

    /// whether the time is a finding: neither the floor nor a full resource, so Shikumi added it
    /// and can take it away.
    pub fn finding(self) -> bool {
        !self.floor() && !matches!(self, Self::Queued { .. })
    }
}

/// a build's critical path, summed by what each stretch was spent on, in [`Critical`]'s order:
/// `before_ns` from the build's start to its trace's, then from the span that ended last back
/// through whatever released each span last, then what's left of the build after it until
/// `wall_ns`, the build's whole time. a span released part way through another counts that one
/// only up to the release, and a compile or link counts its tool's run, by `tools`, each unit's,
/// apart from the rest. the stretches sum to `wall_ns`, or to the path's end if that's later.
pub fn critical(
    spans: &[Span],
    tools: &std::collections::HashMap<&str, Interval>,
    before_ns: u64,
    wall_ns: u64,
) -> Vec<(Critical, u64)> {
    let mut spent: std::collections::BTreeMap<Critical, u64> = std::collections::BTreeMap::new();
    let mut add = |on: Critical, ns: u64| {
        if ns > 0 {
            *spent.entry(on).or_default() += ns;
        }
    };
    add(Critical::Startup, before_ns);
    let traced_ns = wall_ns.saturating_sub(before_ns);
    let Some(last) = (0..spans.len()).max_by_key(|&index| spans[index].end_ns()) else {
        add(Critical::Ended, traced_ns);
        return spent.into_iter().collect();
    };
    add(
        Critical::Ended,
        traced_ns.saturating_sub(spans[last].end_ns()),
    );
    let covering = Covering::new(spans);
    let (mut at, mut until) = (last, spans[last].end_ns());
    loop {
        let span = &spans[at];
        let tool = span
            .unit()
            .and_then(|unit| tools.get(unit.as_str()))
            .copied();
        let to = until.min(span.end_ns());
        for (on, ns) in Critical::split(span.step(), tool, span.start_ns(), to) {
            add(on, ns);
        }
        // the data that came last, and the span it leads back to: an earlier one, or one that
        // started earlier, so the walk ends.
        let mut data: (u64, Option<usize>) = (0, None);
        let mut queued: Option<(Resource, u64)> = None;
        for release in span.released() {
            let (time, next) = match *release {
                Release::Start => (0, None),
                Release::After { span } => (spans[span.index()].end_ns(), Some(span.index())),
                Release::Partway {
                    step,
                    ref unit,
                    at_ns,
                } => (at_ns, covering.covering(step, unit, at_ns)),
                Release::Queued {
                    resource,
                    granted_ns,
                    ..
                } => {
                    if queued.is_none_or(|(_, granted)| granted_ns > granted) {
                        queued = Some((resource, granted_ns));
                    }
                    continue;
                }
            };
            if time > data.0 || data.1.is_none() && next.is_some() && time == data.0 {
                data = (time, next);
            }
        }
        let allowed = match queued {
            Some((resource, granted)) if granted > data.0 => {
                add(Critical::Queued { resource }, granted - data.0);
                granted
            }
            _ => data.0,
        };
        add(
            Critical::Unrecorded,
            span.start_ns().saturating_sub(allowed),
        );
        match data.1 {
            Some(next) => (at, until) = (next, data.0),
            None => {
                // a release that names no span, such as one part way through a step the trace
                // doesn't have, leaves what came before it unexplained.
                add(Critical::Unrecorded, data.0);
                break;
            }
        }
    }
    spent.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(start: u64, end: u64, released: Vec<Release>) -> Span {
        Span::new(Step::Compile, None, start, end, released).unwrap()
    }

    // a unit joins the chain of every library below it, which overlap: each reason is kept once,
    // in the order it was first given, whatever chain gave it.
    #[test]
    fn joining_many_chains_keeps_each_reason_once_in_order() {
        let after = |index| Release::After {
            span: SpanId(index),
        };
        let mut chain = Chain::of(vec![after(0)]);
        let inputs = [
            Chain::of(vec![after(1), after(0)]),
            Chain::of(vec![after(2), after(1)]),
            Chain::start(),
        ];
        chain.join_all(&inputs);
        assert_eq!(
            chain.released(),
            &[after(0), after(1), after(2), Release::Start]
        );
    }

    // the planted wait: a step that needs nothing but the command's start, joined behind an
    // unrelated one, is caught; a step that started when its data and its slot allowed isn't.
    #[test]
    fn a_step_held_by_something_it_didnt_record_is_late() {
        let ms = 1_000_000;
        let unrelated = span(0, 40 * ms, vec![Release::Start]);
        let joined = span(40 * ms, 41 * ms, vec![Release::Start]);
        let found = late(&[unrelated.clone(), joined]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].span, SpanId(1));
        assert_eq!(found[0].what, Lateness::Started);
        let after = span(40 * ms, 41 * ms, vec![Release::After { span: SpanId(0) }]);
        let queued = span(
            50 * ms,
            51 * ms,
            vec![
                Release::After { span: SpanId(0) },
                Release::Queued {
                    resource: Resource::BuildSlot,
                    asked_ns: 40 * ms,
                    granted_ns: 50 * ms,
                },
            ],
        );
        assert_eq!(late(&[unrelated, after, queued]), Vec::new());
    }

    #[test]
    fn a_step_that_asked_for_a_resource_late_is_late() {
        let ms = 1_000_000;
        let data = span(0, ms, vec![Release::Start]);
        let asked_late = span(
            30 * ms,
            31 * ms,
            vec![
                Release::After { span: SpanId(0) },
                Release::Queued {
                    resource: Resource::Connection,
                    asked_ns: 29 * ms,
                    granted_ns: 30 * ms,
                },
            ],
        );
        let found = late(&[data, asked_late]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].what, Lateness::Asked);
    }

    // a step that takes two resources in turn, as a run takes its slot and then its token, asks
    // for the second once the first is granted, which isn't late; asking for it later than that
    // is.
    #[test]
    fn a_resource_taken_after_another_is_asked_for_once_the_first_is_granted() {
        let ms = 1_000_000;
        let data = span(0, ms, vec![Release::Start]);
        let queued = |token_asked_ns| {
            span(
                50 * ms,
                51 * ms,
                vec![
                    Release::After { span: SpanId(0) },
                    Release::Queued {
                        resource: Resource::BuildSlot,
                        asked_ns: ms,
                        granted_ns: 20 * ms,
                    },
                    Release::Queued {
                        resource: Resource::Core,
                        asked_ns: token_asked_ns,
                        granted_ns: 50 * ms,
                    },
                ],
            )
        };
        assert_eq!(late(&[data.clone(), queued(20 * ms)]), Vec::new());
        let found = late(&[data, queued(45 * ms)]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].what, Lateness::Asked);
    }

    // a trace whose spans release each other part way at one instant, or a span itself, is one
    // the reader refuses, and the walk ends on it anyway: each part-way step goes to a span that
    // started strictly earlier. bounded, so a walk that cycles fails here rather than hanging.
    #[test]
    fn a_part_way_release_at_its_own_start_neither_reads_nor_cycles() {
        let unit = |name: &str| Some(Text::new(name).unwrap());
        let partway = |name: &str, at_ns| Release::Partway {
            step: Step::Compile,
            unit: Text::new(name).unwrap(),
            at_ns,
        };
        let itself =
            vec![Span::new(Step::Compile, unit("a"), 10, 20, vec![partway("a", 10)]).unwrap()];
        let each_other = vec![
            Span::new(Step::Compile, unit("a"), 10, 20, vec![partway("b", 10)]).unwrap(),
            Span::new(Step::Compile, unit("b"), 10, 20, vec![partway("a", 10)]).unwrap(),
        ];
        for spans in [itself, each_other] {
            let read = crate::partway(&spans.iter().collect::<Vec<_>>());
            let (walked, walking) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                walked
                    .send(critical(&spans, &Default::default(), 0, 30))
                    .unwrap()
            });
            let path = walking
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("the critical path's walk didn't end");
            assert_eq!(path.iter().map(|(_, ns)| ns).sum::<u64>(), 30);
            assert!(read.is_err(), "a release at its own span's start was read");
        }
    }

    // the path runs back from the span that ended last through whatever released each span
    // last: a compile released part way through another unit's, a slot queued for, and time no
    // release accounts for, each named, and the build's end after its last step.
    #[test]
    fn the_critical_path_follows_what_released_each_step_last() {
        let ms = 1_000_000;
        let unit = |name: &str| Some(Text::new(name).unwrap());
        let spans = [
            Span::new(Step::Planning, None, 0, 10 * ms, vec![Release::Start]).unwrap(),
            Span::new(
                Step::Compile,
                unit("a"),
                10 * ms,
                50 * ms,
                vec![Release::After { span: SpanId(0) }],
            )
            .unwrap(),
            // released at 30 ms, part way through a's compile; it queued for a slot until 32 ms
            // and started at 40 ms.
            Span::new(
                Step::Compile,
                unit("b"),
                40 * ms,
                60 * ms,
                vec![
                    Release::Partway {
                        step: Step::Compile,
                        unit: Text::new("a").unwrap(),
                        at_ns: 30 * ms,
                    },
                    Release::Queued {
                        resource: Resource::BuildSlot,
                        asked_ns: 30 * ms,
                        granted_ns: 32 * ms,
                    },
                ],
            )
            .unwrap(),
            // beside the path, ending before b does.
            Span::new(Step::State, None, 20 * ms, 55 * ms, vec![Release::Start]).unwrap(),
        ];
        let step = |step| Critical::Step { step };
        assert_eq!(
            critical(&spans, &Default::default(), 0, 65 * ms),
            [
                (step(Step::Planning), 10 * ms),
                (
                    Critical::Untimed {
                        step: Step::Compile
                    },
                    40 * ms
                ),
                (
                    Critical::Queued {
                        resource: Resource::BuildSlot
                    },
                    2 * ms
                ),
                (Critical::Unrecorded, 8 * ms),
                (Critical::Ended, 5 * ms),
            ]
        );
    }

    // a compile on the path counts its tool's run apart from the program's work around it, as far
    // as the path takes the span, and only the tool's part is the floor; a compile whose program
    // said nothing of its tool can't be counted as the compiler's, so it's neither.
    #[test]
    fn a_compile_counts_its_tool_s_run_as_the_floor_and_only_that() {
        let ms = 1_000_000;
        let compile = |name: &str, start, end, released| {
            Span::new(
                Step::Compile,
                Some(Text::new(name).unwrap()),
                start,
                end,
                released,
            )
            .unwrap()
        };
        let spans = [
            compile("a", 10 * ms, 50 * ms, vec![Release::Start]),
            compile(
                "b",
                40 * ms,
                60 * ms,
                vec![Release::Partway {
                    step: Step::Compile,
                    unit: Text::new("a").unwrap(),
                    at_ns: 30 * ms,
                }],
            ),
        ];
        let interval = |start: u64, end: u64| Interval {
            start_ns: start * ms,
            end_ns: end * ms,
        };
        let tools =
            std::collections::HashMap::from([("a", interval(15, 45)), ("b", interval(42, 58))]);
        let path = critical(&spans, &tools, 0, 60 * ms);
        let spent = |on: Critical| {
            path.iter()
                .find(|(found, _)| *found == on)
                .map_or(0, |(_, ns)| *ns)
        };
        // b's whole span, 16 ms of it rustc's; a's up to the release, 15 ms of it rustc's.
        assert_eq!(
            spent(Critical::Tool {
                step: Step::Compile
            }),
            31 * ms
        );
        assert_eq!(
            spent(Critical::Step {
                step: Step::Compile
            }),
            9 * ms
        );
        let floor: u64 = path
            .iter()
            .filter(|(on, _)| on.floor())
            .map(|(_, ns)| *ns)
            .sum();
        assert_eq!(floor, 31 * ms);
        let untimed = critical(&spans, &Default::default(), 0, 60 * ms);
        assert!(
            untimed.iter().all(|(on, _)| !on.floor()),
            "a compile with no tool's run counted as the floor"
        );
        assert!(untimed.contains(&(
            Critical::Untimed {
                step: Step::Compile
            },
            40 * ms
        )));
    }

    #[test]
    fn a_start_within_the_bound_is_on_time() {
        let data = span(0, 10, vec![Release::Start]);
        let next = span(
            10 + SCHEDULING_BOUND_NS,
            20 + SCHEDULING_BOUND_NS,
            vec![Release::After { span: SpanId(0) }],
        );
        assert_eq!(late(&[data.clone(), next]), Vec::new());
        let past = span(
            11 + SCHEDULING_BOUND_NS,
            20 + SCHEDULING_BOUND_NS,
            vec![Release::After { span: SpanId(0) }],
        );
        assert_eq!(late(&[data, past]).len(), 1);
    }
}
