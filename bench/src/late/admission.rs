//! each wait for admission on a build's critical path, and what it waited behind, read from the
//! build's trace. docs/bench/admission.md says what each reading means.

use std::collections::{BTreeMap, HashMap, HashSet, btree_map};

use shikumi_trace::{Line, Release, Resource, Span};

/// a unit that held an admission over part of a wait.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holder {
    pub unit: String,
    /// the height its claims were ordered by. none in a trace before 15.3.
    pub height: Option<u32>,
    pub from_ns: u64,
    pub to_ns: u64,
    /// when it took its place for unit work under this admission, and so began to set up. none
    /// if it gave the admission back without one.
    pub placed_ns: Option<u64>,
    /// how much of the wait it held its admission still waiting for its place, set up in nothing.
    pub unplaced_ns: u64,
    /// how much of the wait it spent setting up: from its place to its ask for a build slot.
    pub setting_up_ns: u64,
    /// how much of the wait it spent set up and waiting for a build slot.
    pub set_up_ns: u64,
    /// how much of the wait it held its admission in its slot.
    pub in_slot_ns: u64,
    /// its whole setup, from its place to its ask for a slot. none if it never asked.
    pub setup_ns: Option<u64>,
    pub place: Place,
    /// how many of its admissions over the whole build it set up under: one by the design, since
    /// nothing takes an admission back.
    pub setups: usize,
}

/// which kind of place an admission held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    Open,
    /// a lead place, with the line it was granted against.
    Lead(LineAt),
}

/// the line at an instant as the build's trace shows it: the least urgent unit of the build
/// holding an open place, by height, since the queue leaves the unit's stage and place in its
/// plan out of the line. another build's holders in the same engine aren't in the trace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineAt {
    Height(u32),
    /// no unit of the build held an open place: the queue grants no lead place then, so a lead
    /// granted against no line was granted against another build's holder, which the trace
    /// can't show.
    NoOpenHolder,
    /// an open place's holder has no height recorded.
    Unrecorded,
}

impl LineAt {
    /// whether a unit `height` tall breaks the rule that a lead place goes only to a unit strictly
    /// above the line. none where the trace can't say.
    pub fn at_or_below(self, height: Option<u32>) -> Option<bool> {
        match (self, height) {
            (Self::Height(line), Some(height)) => Some(height <= line),
            _ => None,
        }
    }
}

/// an admission granted, while a waiter waited, to a unit shorter than the waiter at an instant
/// a lead place was free.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShorterGrant {
    pub unit: String,
    pub height: u32,
    pub granted_ns: u64,
    /// the line then. the waiter strictly above it would have had the free lead place in the same
    /// pass, ending its wait, so a grant like this with the waiter above the line is a defect.
    pub line: LineAt,
}

impl ShorterGrant {
    /// whether the waiter, `waiter` tall, was strictly above the line. none where the trace can't
    /// say.
    pub fn waiter_above(&self, waiter: u32) -> Option<bool> {
        self.line.at_or_below(Some(waiter)).map(|below| !below)
    }
}

/// a wait for admission split by what it waited behind, as docs/bench/admission.md, under what it
/// waited behind, says. the parts and the remainder add up to the wait.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Parts {
    /// behind holders set up and waiting for a slot, shorter than the waiter.
    pub shorter_set_up_ns: u64,
    /// behind holders set up and waiting for a slot, as tall as the waiter or taller.
    pub taller_set_up_ns: u64,
    /// behind holders set up and waiting for a slot, whose height or the waiter's isn't recorded.
    pub unknown_set_up_ns: u64,
    /// behind holders waiting for their place or setting up.
    pub setting_up_ns: u64,
    /// behind holders in their slots.
    pub in_slot_ns: u64,
    /// every open place held and a lead place free, with the line or the waiter's height
    /// unrecorded, so the trace can't say whether the free place was one it could take.
    pub line_unread_ns: u64,
    /// a place it could take free, until another unit was granted one: a place handed on to a
    /// more urgent waiter.
    pub handed_on_ns: u64,
    pub remainder_ns: u64,
}

impl std::ops::AddAssign for Parts {
    fn add_assign(&mut self, other: Self) {
        self.shorter_set_up_ns += other.shorter_set_up_ns;
        self.taller_set_up_ns += other.taller_set_up_ns;
        self.unknown_set_up_ns += other.unknown_set_up_ns;
        self.setting_up_ns += other.setting_up_ns;
        self.in_slot_ns += other.in_slot_ns;
        self.line_unread_ns += other.line_unread_ns;
        self.handed_on_ns += other.handed_on_ns;
        self.remainder_ns += other.remainder_ns;
    }
}

/// an admission granted to another unit while the waiter waited.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Granted {
    pub unit: String,
    pub height: Option<u32>,
    /// when it asked, if a step of its recorded the ask.
    pub asked_ns: Option<u64>,
    pub granted_ns: u64,
}

/// one admission given back while the waiter waited: the build slot whose release let its
/// holder take one, its give-back as that holder's slot was granted, and the admission granted
/// next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Turnover {
    /// the unit whose build slot was given back last at or before the admission was, and when.
    /// none if no slot was given back before it.
    pub slot_freed: Option<(String, u64)>,
    pub gave_back: String,
    pub gave_back_ns: u64,
    /// the unit granted an admission first at or after the give-back, and when.
    pub next: Option<(String, u64)>,
}

/// what a wait for admission waited behind.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Behind {
    pub height: Option<u32>,
    /// when the waiter asked, if its step recorded the ask.
    pub asked_ns: Option<u64>,
    /// the build's open places: the most open admissions its units held at once, which the trace
    /// doesn't name. the engine has as many lead places.
    pub bound: u32,
    pub parts: Parts,
    /// every other unit holding an admission over part of the wait, by the start of its hold.
    pub holders: Vec<Holder>,
    /// every admission granted to another unit inside the wait, in grant order.
    pub granted: Vec<Granted>,
    /// those of `granted` that went to a unit shorter than the waiter with a lead place free, in
    /// grant order.
    pub shorter_with_lead_free: Vec<ShorterGrant>,
    /// every admission given back inside the wait, in order.
    pub turnovers: Vec<Turnover>,
    /// each build slot granted inside the wait to a unit shorter than the waiter, with when, in
    /// grant order.
    pub shorter_slots: Vec<(String, u64)>,
    /// the waiter's time from its admission to its build slot, where it was granted one.
    pub to_slot_ns: Option<u64>,
    /// how much of the wait every build slot was held by a unit at least as tall as the waiter:
    /// time no admission would have spent in a slot, which is the slots' wait, not admission's.
    pub saturated_ns: u64,
}

/// a build's admissions, as its trace's unit lines hold them.
struct Admissions<'a> {
    /// each admission held, as (unit, granted, given back), in grant order.
    held: Vec<(&'a str, u64, u64)>,
    /// the admissions held on lead places, by their unit and grant.
    leads: HashSet<(&'a str, u64)>,
    /// each unit's grants of its place for unit work, in time order.
    places: HashMap<&'a str, Vec<u64>>,
}

impl<'a> Admissions<'a> {
    fn of(lines: &'a [Line]) -> Self {
        let mut read = Self {
            held: Vec::new(),
            leads: HashSet::new(),
            places: HashMap::new(),
        };
        for unit in lines.iter().filter_map(|line| match line {
            Line::Unit(unit) => Some(unit),
            _ => None,
        }) {
            let name = unit.unit.as_str();
            for hold in &unit.holds {
                match hold.resource {
                    Resource::Admission => read.held.push((name, hold.start_ns, hold.end_ns)),
                    Resource::LeadAdmission => {
                        read.held.push((name, hold.start_ns, hold.end_ns));
                        read.leads.insert((name, hold.start_ns));
                    }
                    Resource::UnitWork => {
                        read.places.entry(name).or_default().push(hold.start_ns);
                    }
                    _ => {}
                }
            }
        }
        read.held
            .sort_unstable_by_key(|&(unit, granted, _)| (granted, unit));
        for times in read.places.values_mut() {
            times.sort_unstable();
        }
        read
    }

    /// how many admissions each unit set up under: it sets up under one when it takes its place
    /// inside it. its place taken again as its process exits comes after its slot, outside every
    /// admission.
    fn setups(&self) -> HashMap<&'a str, usize> {
        let mut setups: HashMap<&str, usize> = HashMap::new();
        for &(unit, granted, back) in &self.held {
            if first_in(self.places.get(unit), granted, back).is_some() {
                *setups.entry(unit).or_default() += 1;
            }
        }
        setups
    }
}

/// the first of a unit's `times`, in time order, inside its admission held from `granted` to
/// `back`.
fn first_in(times: Option<&Vec<u64>>, granted: u64, back: u64) -> Option<u64> {
    times.and_then(|times| {
        times
            .get(times.partition_point(|&at| at < granted))
            .copied()
            .filter(|&at| at <= back)
    })
}

/// each unit of the build whose trace is `lines` that set up under more than one admission, with
/// how many, by name: none by the design, since nothing takes an admission back.
pub fn set_up_again(lines: &[Line]) -> Vec<(String, usize)> {
    let mut again: Vec<(String, usize)> = Admissions::of(lines)
        .setups()
        .into_iter()
        .filter(|&(_, setups)| setups > 1)
        .map(|(unit, setups)| (unit.to_owned(), setups))
        .collect();
    again.sort_unstable();
    again
}

/// what each of `waits`, [`admission`]'s of `lines`, its build's trace, waited behind, in order.
/// the trace's holds are indexed once, so each wait costs a pass over the admissions alone.
pub fn behind(lines: &[Line], waits: &[AdmissionWait]) -> Vec<Behind> {
    let read = Admissions::of(lines);
    let setups = read.setups();
    let Admissions {
        held: admissions,
        leads,
        places,
    } = read;
    let mut heights: HashMap<&str, u32> = HashMap::new();
    // each build slot held, as (granted, given back, unit).
    let mut slot_holds: Vec<(u64, u64, &str)> = Vec::new();
    // each build slot given back, as (given back, unit), in time order once sorted.
    let mut slots: Vec<(u64, &str)> = Vec::new();
    // each unit's build slots granted, and its asks for one, in time order once sorted.
    let mut slot_grants: HashMap<&str, Vec<u64>> = HashMap::new();
    let mut slot_asks: HashMap<&str, Vec<u64>> = HashMap::new();
    // each recorded ask for an admission, by its unit and its grant.
    let mut asks: HashMap<(&str, u64), u64> = HashMap::new();
    for line in lines {
        match line {
            Line::Unit(unit) => {
                let name = unit.unit.as_str();
                if let Some(height) = unit.height {
                    heights.insert(name, height);
                }
                for hold in &unit.holds {
                    if hold.resource == Resource::BuildSlot {
                        slots.push((hold.end_ns, name));
                        slot_holds.push((hold.start_ns, hold.end_ns, name));
                        slot_grants.entry(name).or_default().push(hold.start_ns);
                    }
                }
            }
            Line::Span(span) => {
                let Some(unit) = span.unit() else { continue };
                for release in span.released() {
                    if let Release::Queued {
                        resource,
                        asked_ns,
                        granted_ns,
                        ..
                    } = release
                    {
                        match resource {
                            Resource::Admission => {
                                asks.insert((unit.as_str(), *granted_ns), *asked_ns);
                            }
                            Resource::BuildSlot => {
                                slot_asks.entry(unit.as_str()).or_default().push(*asked_ns);
                            }
                            _ => {}
                        }
                    }
                }
            }
            _ => {}
        }
    }
    slots.sort_unstable();
    for times in slot_grants.values_mut().chain(slot_asks.values_mut()) {
        times.sort_unstable();
    }
    let height = |unit: &str| heights.get(unit).copied();
    slot_holds.sort_unstable();
    // each of the build's kinds of place, as one timeline every reading of it walks.
    let slots_held = held_over(
        &slot_holds
            .iter()
            .map(|&(granted, back, unit)| (granted, back, height(unit)))
            .collect::<Vec<_>>(),
    );
    let slots_bound = most_at_once(&slots_held);
    let (open, lead): (Vec<_>, Vec<_>) = admissions
        .iter()
        .partition(|&&(unit, granted, _)| !leads.contains(&(unit, granted)));
    let open_held = held_over(
        &open
            .iter()
            .map(|&&(unit, granted, back)| (granted, back, height(unit)))
            .collect::<Vec<_>>(),
    );
    let bound = most_at_once(&open_held);
    let leads_held = held_over(
        &lead
            .iter()
            .map(|&&(_, granted, back)| (granted, back, None))
            .collect::<Vec<_>>(),
    );
    // the engine has as many lead places as build slots, and the build's slots are the most its
    // units held at once.
    let lead_free =
        |at: u64| at_instant(&leads_held, at).map_or(0, |held| held.count) < slots_bound as usize;
    let line = |at: u64| at_instant(&open_held, at).map_or(LineAt::NoOpenHolder, |held| held.line);
    waits
        .iter()
        .map(|wait| {
            let waiter = wait.unit.as_deref();
            let (from, to) = (wait.from_ns, wait.to_ns);
            let others = || {
                admissions
                    .iter()
                    .filter(move |&&(unit, _, _)| Some(unit) != waiter)
            };
            let mut states: Vec<Held> = Vec::new();
            let holders: Vec<Holder> = others()
                .filter(|&&(_, granted, back)| granted < to && back > from)
                .map(|&(unit, granted, back)| {
                    // the place a unit takes after its admission, while it still holds it, then
                    // its ask for a slot and the slot, whose grant gives the admission back.
                    let placed = first_in(places.get(unit), granted, back);
                    let asked = placed.and(first_in(slot_asks.get(unit), granted, back));
                    let slot = asked.and(first_in(slot_grants.get(unit), granted, back));
                    let spans = held_states(granted, back, placed, asked, slot);
                    let over = |state: State| {
                        spans
                            .iter()
                            .filter(|span| span.2 == state)
                            .map(|&(a, b, _)| b.min(to).saturating_sub(a.max(from)))
                            .sum::<u64>()
                    };
                    let on_lead = leads.contains(&(unit, granted));
                    states.push(Held {
                        height: height(unit),
                        lead: on_lead,
                        spans,
                    });
                    Holder {
                        unit: unit.to_owned(),
                        height: height(unit),
                        from_ns: granted,
                        to_ns: back,
                        placed_ns: placed,
                        unplaced_ns: over(State::Unplaced),
                        setting_up_ns: over(State::SettingUp),
                        set_up_ns: over(State::SetUp),
                        in_slot_ns: over(State::InSlot),
                        setup_ns: placed.zip(asked).map(|(at, ask)| ask.saturating_sub(at)),
                        place: if on_lead {
                            Place::Lead(line(granted))
                        } else {
                            Place::Open
                        },
                        setups: setups.get(unit).copied().unwrap_or(0),
                    }
                })
                .collect();
            let parts = split((from, to), bound, (waiter.and_then(height), &line), &states);
            let granted: Vec<Granted> = others()
                .filter(|&&(_, at, _)| at > from && at < to)
                .map(|&(unit, at, _)| Granted {
                    unit: unit.to_owned(),
                    height: height(unit),
                    asked_ns: asks.get(&(unit, at)).copied(),
                    granted_ns: at,
                })
                .collect();
            let shorter_with_lead_free = waiter
                .and_then(height)
                .map(|tall| {
                    granted
                        .iter()
                        .filter_map(|grant| {
                            let short = grant.height.filter(|&h| h < tall)?;
                            lead_free(grant.granted_ns).then(|| ShorterGrant {
                                unit: grant.unit.clone(),
                                height: short,
                                granted_ns: grant.granted_ns,
                                line: line(grant.granted_ns),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            let mut given_back: Vec<(u64, &str)> = others()
                .filter(|&&(_, _, back)| back > from && back <= to)
                .map(|&(unit, _, back)| (back, unit))
                .collect();
            given_back.sort_unstable();
            // each admission given back goes to the next grant not already paired with one
            // given back before it: the queue grants one admission per one returned.
            let mut next = 0;
            let turnovers = given_back
                .into_iter()
                .map(|(back, unit)| {
                    next += admissions[next..].partition_point(|&(_, at, _)| at < back);
                    let paired = admissions
                        .get(next)
                        .map(|&(unit, at, _)| (unit.to_owned(), at));
                    next = (next + 1).min(admissions.len());
                    let freed = slots.partition_point(|&(at, _)| at <= back);
                    Turnover {
                        slot_freed: freed
                            .checked_sub(1)
                            .map(|last| (slots[last].1.to_owned(), slots[last].0)),
                        gave_back: unit.to_owned(),
                        gave_back_ns: back,
                        next: paired,
                    }
                })
                .collect();
            Behind {
                height: waiter.and_then(height),
                asked_ns: waiter.and_then(|unit| asks.get(&(unit, to)).copied()),
                bound,
                parts,
                holders,
                granted,
                shorter_with_lead_free,
                turnovers,
                shorter_slots: shorter_slots(&slot_holds, waiter.and_then(height), &height, wait),
                to_slot_ns: waiter
                    .and_then(|unit| first_in(slot_grants.get(unit), to, u64::MAX))
                    .map(|at| at - to),
                saturated_ns: saturated(&slots_held, slots_bound, waiter.and_then(height), wait),
            }
        })
        .collect()
}

/// the build slots in `holds`, (granted, given back, unit) in grant order, granted inside `wait`
/// to a unit shorter than the waiter, `tall` high. none where the waiter's height isn't recorded.
fn shorter_slots(
    holds: &[(u64, u64, &str)],
    tall: Option<u32>,
    height: &impl Fn(&str) -> Option<u32>,
    wait: &AdmissionWait,
) -> Vec<(String, u64)> {
    let Some(tall) = tall else {
        return Vec::new();
    };
    holds
        .iter()
        .filter(|&&(granted, _, _)| granted > wait.from_ns && granted < wait.to_ns)
        .filter(|&&(_, _, unit)| height(unit).is_some_and(|h| h < tall))
        .map(|&(granted, _, unit)| (unit.to_owned(), granted))
        .collect()
}

/// how much of `wait` all `bound` build slots, as the build's slot timeline `slots` has them, were
/// held by units at least `tall` high: every holder's height recorded, and the least of them that
/// high.
fn saturated(slots: &[(u64, Placed)], bound: u32, tall: Option<u32>, wait: &AdmissionWait) -> u64 {
    let (Some(tall), true) = (tall, bound > 0) else {
        return 0;
    };
    stretches_over(slots, wait.from_ns, wait.to_ns)
        .filter(|(_, _, held)| {
            held.is_some_and(|held| {
                u32::try_from(held.count).unwrap_or(u32::MAX) >= bound
                    && matches!(held.line, LineAt::Height(least) if least >= tall)
            })
        })
        .map(|(start, end, _)| end - start)
        .sum()
}

/// what a build's places of one kind held at an instant: how many, and the line their holders
/// make.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Placed {
    count: usize,
    line: LineAt,
}

/// what `holds`, (taken, given back, the holder's height), held after every take and give-back at
/// each of their instants, in time order: the one timeline every reading of a build's places walks.
/// at an instant with both, every give-back comes first, as the queue puts a place back before
/// the pass that grants the next.
fn held_over(holds: &[(u64, u64, Option<u32>)]) -> Vec<(u64, Placed)> {
    let mut edges: Vec<(u64, bool, Option<u32>)> = holds
        .iter()
        .flat_map(|&(taken, back, height)| [(back, false, height), (taken, true, height)])
        .collect();
    edges.sort_unstable();
    let mut heights: BTreeMap<u32, usize> = BTreeMap::new();
    let mut unrecorded = 0usize;
    let mut count = 0usize;
    let mut out: Vec<(u64, Placed)> = Vec::with_capacity(edges.len());
    for (at, taken, height) in edges {
        count = if taken {
            count + 1
        } else {
            count.saturating_sub(1)
        };
        match (taken, height) {
            (true, Some(height)) => *heights.entry(height).or_default() += 1,
            (true, None) => unrecorded += 1,
            (false, Some(height)) => {
                if let btree_map::Entry::Occupied(mut held) = heights.entry(height) {
                    *held.get_mut() -= 1;
                    if *held.get() == 0 {
                        held.remove();
                    }
                }
            }
            (false, None) => unrecorded = unrecorded.saturating_sub(1),
        }
        let line = match (unrecorded, heights.keys().next()) {
            (0, Some(&least)) => LineAt::Height(least),
            (0, None) => LineAt::NoOpenHolder,
            _ => LineAt::Unrecorded,
        };
        push_at(&mut out, at, Placed { count, line });
    }
    out
}

/// each stretch of `timeline` from `from` to `to`, with what was held over it: the first from
/// `from`, the rest from each change inside, the last to `to`. none where the wait is empty.
fn stretches_over(
    timeline: &[(u64, Placed)],
    from: u64,
    to: u64,
) -> impl Iterator<Item = (u64, u64, Option<Placed>)> + '_ {
    let inside = timeline[timeline.partition_point(|&(at, _)| at <= from)..]
        .iter()
        .take_while(move |&&(at, _)| at < to);
    let starts = std::iter::once((from, at_instant(timeline, from)))
        .chain(inside.clone().map(|&(at, held)| (at, Some(held))));
    let ends = inside.map(|&(at, _)| at).chain(std::iter::once(to));
    starts
        .zip(ends)
        .filter(|((start, _), end)| start < end)
        .map(|((start, held), end)| (start, end, held))
}

/// `value` as what holds from `at` on, replacing the last entry's where it's at the same instant.
fn push_at<T>(out: &mut Vec<(u64, T)>, at: u64, value: T) {
    match out.last_mut() {
        Some(last) if last.0 == at => last.1 = value,
        _ => out.push((at, value)),
    }
}

/// what `timeline`, in time order, says at `at`, once every change there is made. none before its
/// first.
fn at_instant<T: Copy>(timeline: &[(u64, T)], at: u64) -> Option<T> {
    timeline[..timeline.partition_point(|&(from, _)| from <= at)]
        .last()
        .map(|&(_, value)| value)
}

/// an admission's four states, each as the stretch from its start to its end, in order.
type Stretches = [(u64, u64, State); 4];

/// where a unit holding an admission was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Unplaced,
    SettingUp,
    SetUp,
    InSlot,
}

/// an admission held from `granted` to `back` as its four states' stretches, each empty where the
/// unit never reached it: waiting for its place, setting up until it asked for a slot, set up until
/// the slot, and in its slot.
fn held_states(
    granted: u64,
    back: u64,
    placed: Option<u64>,
    asked: Option<u64>,
    slot: Option<u64>,
) -> Stretches {
    let placed = placed.unwrap_or(back);
    let asked = asked.unwrap_or(back).max(placed);
    let slot = slot.unwrap_or(back).max(asked);
    [
        (granted, placed, State::Unplaced),
        (placed, asked, State::SettingUp),
        (asked, slot, State::SetUp),
        (slot, back, State::InSlot),
    ]
}

/// an admission held over part of a wait: its holder's height, whether it's a lead place, and its
/// states' stretches.
struct Held {
    height: Option<u32>,
    lead: bool,
    spans: Stretches,
}

/// the wait from `from` to `to` split as [`Parts`] says, over `states`, with `open` open places
/// and as many lead places, the waiter `height` tall, and `line` the line at an instant.
fn split(
    (from, to): (u64, u64),
    open: u32,
    (height, line): (Option<u32>, &dyn Fn(u64) -> LineAt),
    states: &[Held],
) -> Parts {
    let mut edges: Vec<u64> = states
        .iter()
        .flat_map(|held| held.spans.iter().flat_map(|&(a, b, _)| [a, b]))
        .filter(|&at| at > from && at < to)
        .chain([from, to])
        .collect();
    edges.sort_unstable();
    edges.dedup();
    // each other holder's grant, the instant a free place went to it.
    let mut grants: Vec<u64> = states.iter().map(|held| held.spans[0].0).collect();
    grants.sort_unstable();
    let mut parts = Parts::default();
    // a run of free stretches is settled where it ends: handed on if another unit was granted a
    // place there, the remainder otherwise.
    let mut free = 0;
    let settle = |parts: &mut Parts, free: &mut u64, at: u64| {
        if grants.binary_search(&at).is_ok() {
            parts.handed_on_ns += *free;
        } else {
            parts.remainder_ns += *free;
        }
        *free = 0;
    };
    for pair in edges.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        let length = b - a;
        // each holder's place and state over the stretch, which no edge falls inside.
        let here: Vec<(Option<u32>, bool, State)> = states
            .iter()
            .filter_map(|held| {
                held.spans
                    .iter()
                    .find(|&&(start, end, _)| start <= a && b <= end && start < end)
                    .map(|&(_, _, state)| (held.height, held.lead, state))
            })
            .collect();
        let leads = here.iter().filter(|(_, lead, _)| *lead).count();
        let opens = here.len() - leads;
        if opens == 0 || opens < open as usize {
            free += length;
            continue;
        }
        // every open place held: a lead place is one the waiter can take only strictly above the
        // line, so it waits behind the lead places' holders too only where it could take one.
        let above = line(a).at_or_below(height).map(|below| !below);
        let leads_free = leads < open as usize;
        if leads_free && above == Some(true) {
            free += length;
            continue;
        }
        settle(&mut parts, &mut free, a);
        let behind: Vec<(Option<u32>, State)> = match (leads_free, above) {
            (true, None) => {
                parts.line_unread_ns += length;
                continue;
            }
            (_, Some(false)) => here
                .iter()
                .filter(|(_, lead, _)| !lead)
                .map(|&(tall, _, state)| (tall, state))
                .collect(),
            // every lead place held too. a lead place free above the line was counted free.
            _ => here.iter().map(|&(tall, _, state)| (tall, state)).collect(),
        };
        let held = u64::try_from(behind.len()).unwrap_or(u64::MAX);
        let mut shared = 0;
        for (tall, state) in &behind {
            let share = length / held;
            shared += share;
            let part = match (state, tall.zip(height)) {
                (State::Unplaced | State::SettingUp, _) => &mut parts.setting_up_ns,
                (State::InSlot, _) => &mut parts.in_slot_ns,
                (State::SetUp, Some((tall, waiter))) if tall < waiter => {
                    &mut parts.shorter_set_up_ns
                }
                (State::SetUp, Some(_)) => &mut parts.taller_set_up_ns,
                (State::SetUp, None) => &mut parts.unknown_set_up_ns,
            };
            *part += share;
        }
        // what an even share's division leaves, under a nanosecond per holder.
        parts.remainder_ns += length - shared;
    }
    settle(&mut parts, &mut free, to);
    parts
}

/// one wait for admission on the critical path, and the build slots over it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmissionWait {
    /// the unit whose step waited, none for a step of the build's own.
    pub unit: Option<String>,
    pub from_ns: u64,
    pub to_ns: u64,
    /// how long at least one slot was free over the wait.
    pub free_ns: u64,
    /// the longest stretch with a slot free: a slot handed from one unit to the next is free for
    /// a moment, and a stretch longer than that is a slot left idle.
    pub longest_free_ns: u64,
    /// the free slots summed over the wait: a slot free for 1 ms is 1 ms.
    pub free_slot_ns: u64,
    /// the fewest slots held at any instant of the wait.
    pub fewest_held: u32,
}

/// a build's critical-path waits for admission, with how many build slots it had: the most its
/// units' holds held at once, since the trace doesn't say how many it was given.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Admission {
    pub slots: u32,
    pub waits: Vec<AdmissionWait>,
}

/// each wait for admission on `lines`' critical path, as [`shikumi_trace::path`] charges it, with
/// the build slots its units held over it.
pub fn admission(lines: &[Line]) -> Admission {
    // the path's walk takes the spans as a trace's reading holds them, side by side.
    let spans: Vec<Span> = lines
        .iter()
        .filter_map(|line| match line {
            Line::Span(span) => Some(span.clone()),
            _ => None,
        })
        .collect();
    let holds: Vec<(u64, u64, Option<u32>)> = lines
        .iter()
        .filter_map(|line| match line {
            Line::Unit(unit) => Some(unit),
            _ => None,
        })
        .flat_map(|unit| &unit.holds)
        .filter(|hold| hold.resource == Resource::BuildSlot)
        .map(|hold| (hold.start_ns, hold.end_ns, None))
        .collect();
    let held = held_over(&holds);
    let slots = most_at_once(&held);
    let mut waits = Vec::new();
    for leg in shikumi_trace::path(&spans) {
        let span = &spans[leg.span];
        for wait in leg.waits {
            if wait.resource == Resource::Admission {
                waits.push(over(
                    &held,
                    slots,
                    span.unit().map(|unit| unit.as_str().to_owned()),
                    wait.from,
                    wait.to,
                ));
            }
        }
    }
    waits.reverse();
    Admission { slots, waits }
}

/// the most of a timeline's places held at one instant. a give-back sorts before a take at the
/// same instant, so a slot given back and taken again at once was held by one unit at a time.
fn most_at_once(timeline: &[(u64, Placed)]) -> u32 {
    let most = timeline
        .iter()
        .map(|(_, held)| held.count)
        .max()
        .unwrap_or(0);
    u32::try_from(most).unwrap_or(u32::MAX)
}

/// the build slots, as the build's slot timeline `held` has them, over the wait from `from` to
/// `to`.
fn over(
    held: &[(u64, Placed)],
    slots: u32,
    unit: Option<String>,
    from: u64,
    to: u64,
) -> AdmissionWait {
    let mut wait = AdmissionWait {
        unit,
        from_ns: from,
        to_ns: to,
        free_ns: 0,
        longest_free_ns: 0,
        free_slot_ns: 0,
        fewest_held: u32::MAX,
    };
    let mut free_since: Option<u64> = None;
    for (at, next, held) in stretches_over(held, from, to) {
        let holding = held.map_or(0, |held| u32::try_from(held.count).unwrap_or(u32::MAX));
        wait.fewest_held = wait.fewest_held.min(holding);
        let free = slots.saturating_sub(holding);
        if free > 0 {
            wait.free_ns += next - at;
            wait.free_slot_ns += u64::from(free) * (next - at);
            let since = *free_since.get_or_insert(at);
            wait.longest_free_ns = wait.longest_free_ns.max(next - since);
        } else {
            free_since = None;
        }
    }
    if wait.fewest_held == u32::MAX {
        wait.fewest_held = 0;
    }
    wait
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::MS;

    fn lines(text: &str) -> Vec<Line> {
        let header = crate::trace_text::trace(1, &[]);
        shikumi_trace::read(&format!("{header}{text}")).unwrap()
    }

    /// a compile span of `unit` over `stretch`, released by `released`, as its line's text.
    fn compile(unit: &str, stretch: (u64, u64), released: Vec<Release>) -> String {
        let compile = shikumi_trace::Step::Compile;
        let span = crate::trace_text::span(compile, Some(unit), stretch, released);
        serde_json::to_string(&Line::Span(span)).expect("a span serializes")
    }

    /// a queue for `resource`, asked at `asked_ns` and granted at `granted_ns`.
    fn queued(resource: Resource, asked_ns: u64, granted_ns: u64) -> Release {
        Release::Queued {
            resource,
            asked_ns,
            granted_ns,
            asked_runtime_thread: None,
            granted_runtime_thread: None,
        }
    }

    // a chain whose last unit waited for admission from 10 ms to 40 ms, with the build's two
    // slots both held until 20 ms and one from then: the wait had a slot free for its last 20
    // ms, 20 slot-ms in all, and never fewer than one held. a queue off the path, and a wait for
    // another resource on it, aren't admission waits on the path.
    #[test]
    fn a_slot_free_over_an_admission_wait_on_the_path_is_counted() {
        let text = format!(
            "{}\n{}\n{}\n{}\n{}\n{}\n",
            compile("a", (0, crate::ms_ns(10)), vec![Release::Start]),
            compile(
                "b",
                (crate::ms_ns(45), crate::ms_ns(90)),
                vec![
                    crate::trace_text::after(0),
                    queued(Resource::Admission, crate::ms_ns(5), crate::ms_ns(40)),
                    queued(Resource::BuildSlot, crate::ms_ns(40), crate::ms_ns(45)),
                ],
            ),
            compile(
                "c",
                (crate::ms_ns(30), crate::ms_ns(50)),
                vec![
                    Release::Start,
                    queued(Resource::Admission, 0, crate::ms_ns(30))
                ],
            ),
            format_args!(
                r#"{{"kind":"unit","unit":"x","outcome":{{"kind":"written"}},"holds":[{{"resource":"build-slot","start_ns":0,"end_ns":{},"thread":null}}]}}"#,
                crate::ms_ns(20)
            ),
            format_args!(
                r#"{{"kind":"unit","unit":"y","outcome":{{"kind":"written"}},"holds":[{{"resource":"build-slot","start_ns":0,"end_ns":{},"thread":null}}]}}"#,
                crate::ms_ns(60)
            ),
            format_args!(
                r#"{{"kind":"unit","unit":"b","outcome":{{"kind":"written"}},"holds":[{{"resource":"build-slot","start_ns":{},"end_ns":{},"thread":null}}]}}"#,
                crate::ms_ns(60),
                crate::ms_ns(90)
            ),
        );
        let admission = admission(&lines(&text));
        assert_eq!(admission.slots, 2);
        assert_eq!(
            admission.waits,
            [AdmissionWait {
                unit: Some("b".to_owned()),
                from_ns: crate::ms_ns(10),
                to_ns: crate::ms_ns(40),
                free_ns: crate::ms_ns(20),
                longest_free_ns: crate::ms_ns(20),
                free_slot_ns: crate::ms_ns(20),
                fewest_held: 1,
            }]
        );
    }

    // w, height 10, waits for admission on the path from 10 ms to 40 ms. h1, taller, holds one
    // until its slot at 25 ms, freed by x at 24 ms. s, shorter, asked at 12 ms, is granted that
    // one at 25 ms and gives it back at its slot, 38 ms, freed by y at 37 ms, and w is granted it
    // at 40 ms. h2, shorter, holds one from 5 ms still waiting for its place until 30 ms, and gives
    // it back at its slot, 40 ms, freed by z at 39 ms, with no grant after it. the reading names
    // each holder with its height and its time unplaced over the wait, s's grant, and each turn.
    #[test]
    fn a_wait_names_its_holders_their_heights_and_each_turn_of_a_slot() {
        let hold = |resource: &str, from: u64, to: u64| {
            format!(
                r#"{{"resource":"{resource}","start_ns":{},"end_ns":{},"thread":null}}"#,
                crate::ms_ns(from),
                crate::ms_ns(to)
            )
        };
        let unit = |name: &str, height: u32, holds: &[String]| {
            format!(
                r#"{{"kind":"unit","unit":"{name}","outcome":{{"kind":"written"}},"holds":[{}],"height":{height}}}"#,
                holds.join(",")
            )
        };
        let text = [
            compile("a", (0, crate::ms_ns(10)), vec![Release::Start]),
            compile(
                "w",
                (crate::ms_ns(45), crate::ms_ns(90)),
                vec![
                    crate::trace_text::after(0),
                    queued(Resource::Admission, crate::ms_ns(10), crate::ms_ns(40)),
                    queued(Resource::BuildSlot, crate::ms_ns(40), crate::ms_ns(45)),
                ],
            ),
            compile(
                "s",
                (crate::ms_ns(38), crate::ms_ns(50)),
                vec![
                    Release::Start,
                    queued(Resource::Admission, crate::ms_ns(12), crate::ms_ns(25)),
                ],
            ),
            unit(
                "w",
                10,
                &[hold("admission", 40, 45), hold("build-slot", 45, 90)],
            ),
            unit(
                "h1",
                20,
                &[
                    hold("unit-work", 2, 25),
                    hold("admission", 0, 25),
                    hold("build-slot", 25, 60),
                ],
            ),
            unit(
                "h2",
                3,
                &[
                    hold("unit-work", 30, 40),
                    hold("admission", 5, 40),
                    hold("build-slot", 40, 70),
                ],
            ),
            unit(
                "s",
                4,
                &[
                    hold("unit-work", 26, 38),
                    hold("admission", 25, 38),
                    hold("build-slot", 38, 50),
                ],
            ),
            unit("x", 1, &[hold("build-slot", 0, 24)]),
            unit("y", 1, &[hold("build-slot", 0, 37)]),
            unit("z", 1, &[hold("build-slot", 0, 39)]),
        ]
        .join("\n");
        let lines = lines(&format!("{text}\n"));
        let found = admission(&lines);
        assert_eq!(found.waits.len(), 1, "{found:?}");
        let behind = behind(&lines, &found.waits).remove(0);
        let holder = |unit: &str, height, (from, to), placed, (unplaced, setting_up)| Holder {
            unit: unit.to_owned(),
            height: Some(height),
            from_ns: crate::ms_ns(from),
            to_ns: crate::ms_ns(to),
            placed_ns: Some(crate::ms_ns(placed)),
            unplaced_ns: crate::ms_ns(unplaced),
            setting_up_ns: crate::ms_ns(setting_up),
            set_up_ns: 0,
            in_slot_ns: 0,
            setup_ns: None,
            place: Place::Open,
            setups: 1,
        };
        let named = |unit: &str, at| Some((unit.to_owned(), crate::ms_ns(at)));
        // both open places were held until 38 ms, but w, 10 tall, was above the line, 3, with both
        // lead places free: a place it could take was free the whole wait, so all of it is the
        // remainder, and s's grant is the defect that shows.
        assert_eq!(
            behind,
            Behind {
                height: Some(10),
                asked_ns: Some(crate::ms_ns(10)),
                bound: 2,
                parts: Parts {
                    remainder_ns: crate::ms_ns(30),
                    ..Parts::default()
                },
                holders: vec![
                    holder("h1", 20, (0, 25), 2, (0, 15)),
                    holder("h2", 3, (5, 40), 30, (20, 10)),
                    holder("s", 4, (25, 38), 26, (1, 12)),
                ],
                granted: vec![Granted {
                    unit: "s".to_owned(),
                    height: Some(4),
                    asked_ns: Some(crate::ms_ns(12)),
                    granted_ns: crate::ms_ns(25),
                }],
                // the build holds no lead place, so s's grant came with each of them free, h1's
                // open place given back at that instant and h2, 3 tall, the line.
                shorter_with_lead_free: vec![ShorterGrant {
                    unit: "s".to_owned(),
                    height: 4,
                    granted_ns: crate::ms_ns(25),
                    line: LineAt::Height(3),
                }],
                turnovers: vec![
                    Turnover {
                        slot_freed: named("x", 24),
                        gave_back: "h1".to_owned(),
                        gave_back_ns: crate::ms_ns(25),
                        next: named("s", 25),
                    },
                    Turnover {
                        slot_freed: named("y", 37),
                        gave_back: "s".to_owned(),
                        gave_back_ns: crate::ms_ns(38),
                        next: named("w", 40),
                    },
                    Turnover {
                        slot_freed: named("z", 39),
                        gave_back: "h2".to_owned(),
                        gave_back_ns: crate::ms_ns(40),
                        next: None,
                    },
                ],
                // s, 4 tall, took its slot at 38 ms. no instant had every slot held by a unit
                // at least 10 tall.
                shorter_slots: vec![("s".to_owned(), crate::ms_ns(38))],
                to_slot_ns: Some(crate::ms_ns(5)),
                saturated_ns: 0,
            }
        );
    }

    // w, height 10, waits for admission from 10 to 30 ms, two open places and two lead places in
    // all, the lead places held by l1 and l2, 30 tall, setting up throughout, so w waits behind
    // all four holders. a, height 5, is set up and waiting for its slot from 5 ms to its slot at
    // 20 ms. b, height 15, waits from 2 ms to 30 ms. c, height 1, admitted at 20 ms, sets up until
    // it asks at 22 ms and has its slot at 25 ms. each instant is shared among its four holders:
    // 10 to 20 ms a's and b's set up and l1's and l2's setting up, 20 to 22 ms b's set up and c's,
    // l1's and l2's setting up, 22 to 25 ms b's and c's set up and l1's and l2's setting up. from
    // 25 ms an open place is free, so the rest of the wait is the remainder.
    #[test]
    fn a_wait_is_split_by_its_holders_state_and_height() {
        let hold = |resource: &str, from: u64, to: u64| {
            format!(
                r#"{{"resource":"{resource}","start_ns":{},"end_ns":{},"thread":null}}"#,
                crate::ms_ns(from),
                crate::ms_ns(to)
            )
        };
        let unit = |name: &str, height: u32, holds: &[String]| {
            format!(
                r#"{{"kind":"unit","unit":"{name}","outcome":{{"kind":"written"}},"holds":[{}],"height":{height}}}"#,
                holds.join(",")
            )
        };
        let slotted = |name: &str, (start, end): (u64, u64), asked: u64| {
            let slot = queued(
                Resource::BuildSlot,
                crate::ms_ns(asked),
                crate::ms_ns(start),
            );
            compile(
                name,
                (crate::ms_ns(start), crate::ms_ns(end)),
                vec![Release::Start, slot],
            )
        };
        let text = [
            compile("x", (0, crate::ms_ns(10)), vec![Release::Start]),
            compile(
                "w",
                (crate::ms_ns(30), crate::ms_ns(40)),
                vec![
                    crate::trace_text::after(0),
                    queued(Resource::Admission, crate::ms_ns(10), crate::ms_ns(30)),
                ],
            ),
            slotted("a", (20, 35), 5),
            slotted("b", (30, 39), 2),
            slotted("c", (25, 31), 22),
            unit(
                "w",
                10,
                &[hold("admission", 30, 30), hold("build-slot", 30, 40)],
            ),
            unit(
                "a",
                5,
                &[
                    hold("unit-work", 0, 20),
                    hold("admission", 0, 20),
                    hold("build-slot", 20, 35),
                ],
            ),
            unit(
                "b",
                15,
                &[
                    hold("unit-work", 0, 30),
                    hold("admission", 0, 30),
                    hold("build-slot", 30, 39),
                ],
            ),
            unit(
                "c",
                1,
                &[
                    hold("unit-work", 20, 25),
                    hold("admission", 20, 25),
                    hold("build-slot", 25, 31),
                ],
            ),
            unit(
                "l1",
                30,
                &[hold("lead-admission", 0, 40), hold("unit-work", 1, 40)],
            ),
            unit(
                "l2",
                30,
                &[hold("lead-admission", 0, 40), hold("unit-work", 1, 40)],
            ),
        ]
        .join("\n");
        let lines = lines(&format!("{text}\n"));
        let found = admission(&lines);
        assert_eq!(found.waits.len(), 1, "{found:?}");
        let behind = behind(&lines, &found.waits).remove(0);
        let us = |n: u64| n * 1_000;
        assert_eq!(
            behind.parts,
            Parts {
                shorter_set_up_ns: us(3_250),
                taller_set_up_ns: us(3_750),
                setting_up_ns: crate::ms_ns(8),
                remainder_ns: crate::ms_ns(5),
                ..Parts::default()
            }
        );
        let states: Vec<(&str, [u64; 4])> = behind
            .holders
            .iter()
            .map(|holder| {
                (
                    holder.unit.as_str(),
                    [
                        holder.unplaced_ns,
                        holder.setting_up_ns,
                        holder.set_up_ns,
                        holder.in_slot_ns,
                    ],
                )
            })
            .collect();
        assert_eq!(
            states,
            [
                ("a", [0, 0, crate::ms_ns(10), 0]),
                ("b", [0, 0, crate::ms_ns(20), 0]),
                ("l1", [0, crate::ms_ns(20), 0, 0]),
                ("l2", [0, crate::ms_ns(20), 0, 0]),
                ("c", [0, crate::ms_ns(2), crate::ms_ns(3), 0]),
            ]
        );
        // each holder's whole setup, place to slot ask, whatever of it the wait saw: a's 5 ms,
        // b's 2 ms and c's 2 ms. l1 and l2 never asked.
        let setups: Vec<Option<u64>> = behind.holders.iter().map(|h| h.setup_ns).collect();
        assert_eq!(
            setups,
            [
                Some(crate::ms_ns(5)),
                Some(crate::ms_ns(2)),
                None,
                None,
                Some(crate::ms_ns(2))
            ]
        );
    }

    // a wait over which every slot stays held has no free time, whatever the holds' edges.
    #[test]
    fn a_wait_with_every_slot_held_has_none_free() {
        let held = held_over(&[(0, 50, None), (0, 20, None), (20, 50, None)]);
        let wait = over(&held, 2, None, 10, 40);
        assert_eq!(
            (
                wait.free_ns,
                wait.longest_free_ns,
                wait.free_slot_ns,
                wait.fewest_held
            ),
            (0, 0, 0, 2)
        );
        // two free moments apart are two stretches, the longer of them the longest.
        let held = held_over(&[(0, 15, None), (0, 50, None), (16, 30, None), (34, 50, None)]);
        let wait = over(&held, 2, None, 10, 40);
        assert_eq!((wait.free_ns, wait.longest_free_ns), (5, 4));
    }

    /// a unit's holds, each its resource's name and its start and end in milliseconds.
    type Holds<'h> = &'h [(&'h str, u64, u64)];

    /// a trace of `units`, each a unit line of its name, height and holds, after a chain whose
    /// last unit, w, waits for admission from 10 to 40 ms and for its slot from 40 to 45 ms.
    fn waited_on(units: &[(&str, u32, Holds<'_>)]) -> Vec<Line> {
        let mut text = vec![
            compile("a", (0, crate::ms_ns(10)), vec![Release::Start]),
            compile(
                "w",
                (crate::ms_ns(45), crate::ms_ns(90)),
                vec![
                    crate::trace_text::after(0),
                    queued(Resource::Admission, crate::ms_ns(10), crate::ms_ns(40)),
                    queued(Resource::BuildSlot, crate::ms_ns(40), crate::ms_ns(45)),
                ],
            ),
        ];
        for (name, height, holds) in units {
            let holds: Vec<String> = holds
                .iter()
                .map(|(resource, from, to)| {
                    format!(
                        r#"{{"resource":"{resource}","start_ns":{},"end_ns":{},"thread":null}}"#,
                        crate::ms_ns(*from),
                        crate::ms_ns(*to)
                    )
                })
                .collect();
            text.push(format!(
                r#"{{"kind":"unit","unit":"{name}","outcome":{{"kind":"written"}},"holds":[{}],"height":{height}}}"#,
                holds.join(",")
            ));
        }
        lines(&format!("{}\n", text.join("\n")))
    }

    // w, 10 tall, waits for admission from 10 to 40 ms behind h1, 20 tall on a lead place, and
    // h2, 3 tall on an open one. meanwhile y, 2 tall, is granted a slot at 30 ms, a shorter unit
    // granted one while w waited, and h1, taller, at 25 ms, which isn't listed. w's own slot
    // comes 5 ms after its admission.
    #[test]
    fn a_wait_names_each_holder_s_place_and_the_slots_shorter_units_were_granted() {
        let lines = waited_on(&[
            ("w", 10, &[("admission", 40, 45), ("build-slot", 45, 90)]),
            (
                "h1",
                20,
                &[("lead-admission", 0, 25), ("build-slot", 25, 60)],
            ),
            ("h2", 3, &[("admission", 5, 40), ("build-slot", 40, 70)]),
            ("y", 2, &[("build-slot", 30, 50)]),
            ("t", 12, &[("build-slot", 0, 60)]),
        ]);
        let found = admission(&lines);
        assert_eq!(found.waits.len(), 1, "{found:?}");
        let behind = behind(&lines, &found.waits).remove(0);
        let places: Vec<(&str, Place)> = behind
            .holders
            .iter()
            .map(|holder| (holder.unit.as_str(), holder.place))
            .collect();
        assert_eq!(
            places,
            [
                ("h1", Place::Lead(LineAt::NoOpenHolder)),
                ("h2", Place::Open)
            ]
        );
        assert_eq!(behind.shorter_slots, [("y".to_owned(), 30 * MS)]);
        assert_eq!(behind.to_slot_ns, Some(5 * MS));
    }

    // w, 10 tall, waits from 10 to 40 ms while the build's two slots are held: from 0 to 25 ms by
    // t and u, both at least as tall, and from 25 ms by t and v, shorter. the slots were saturated
    // by units at least as tall for 15 ms of the wait.
    #[test]
    fn a_wait_counts_the_time_every_slot_was_held_by_a_unit_at_least_as_tall() {
        let lines = waited_on(&[
            ("w", 10, &[("admission", 40, 45), ("build-slot", 45, 90)]),
            ("h", 20, &[("admission", 0, 40)]),
            ("t", 12, &[("build-slot", 0, 60)]),
            ("u", 10, &[("build-slot", 0, 25)]),
            ("v", 4, &[("build-slot", 25, 44)]),
        ]);
        let found = admission(&lines);
        let behind = behind(&lines, &found.waits).remove(0);
        assert_eq!(behind.saturated_ns, 15 * MS);
    }

    // a build of two build slots, so two lead places. w, 10 tall, waits from 10 to 40 ms. o, 3
    // tall, holds an open place throughout, and d, 2 tall, holds one to 12 ms and another from
    // 12 ms, setting up under both. l, 20 tall, holds a lead place throughout. r, 2 tall, holds
    // one from 5 to 15 ms, granted against the line 2, at it. q, 5 tall, holds one from 30 ms
    // against the line 2, above it. s, 4 tall, is granted an open place at 20 ms with only l on a
    // lead place, so one free, while w, above the line, waited: a grant the queue would have
    // paired with w's.
    // d's grant at 12 ms came with both lead places held.
    #[test]
    fn a_wait_is_judged_against_the_queue_s_rules() {
        let lines = waited_on(&[
            ("w", 10, &[("admission", 40, 45), ("build-slot", 45, 90)]),
            ("o", 3, &[("admission", 0, 50), ("unit-work", 1, 50)]),
            (
                "d",
                2,
                &[
                    ("admission", 0, 12),
                    ("unit-work", 2, 6),
                    ("admission", 12, 50),
                    ("unit-work", 14, 50),
                ],
            ),
            ("l", 20, &[("lead-admission", 0, 50), ("unit-work", 1, 50)]),
            ("r", 2, &[("lead-admission", 5, 15), ("unit-work", 6, 15)]),
            ("q", 5, &[("lead-admission", 30, 50), ("unit-work", 31, 50)]),
            ("s", 4, &[("admission", 20, 45), ("unit-work", 22, 45)]),
            ("t", 12, &[("build-slot", 0, 45)]),
            ("u", 12, &[("build-slot", 0, 45)]),
        ]);
        let found = admission(&lines);
        assert_eq!(found.waits.len(), 1, "{found:?}");
        let behind = behind(&lines, &found.waits).remove(0);
        assert_eq!(
            behind.shorter_with_lead_free,
            [ShorterGrant {
                unit: "s".to_owned(),
                height: 4,
                granted_ns: 20 * MS,
                line: LineAt::Height(2),
            }]
        );
        assert_eq!(
            behind.shorter_with_lead_free[0].waiter_above(10),
            Some(true)
        );
        let held: Vec<(&str, u64, Place, usize)> = behind
            .holders
            .iter()
            .map(|holder| {
                (
                    holder.unit.as_str(),
                    holder.from_ns / MS,
                    holder.place,
                    holder.setups,
                )
            })
            .collect();
        assert_eq!(
            held,
            [
                ("d", 0, Place::Open, 2),
                ("l", 0, Place::Lead(LineAt::Height(2)), 1),
                ("o", 0, Place::Open, 1),
                ("r", 5, Place::Lead(LineAt::Height(2)), 1),
                ("d", 12, Place::Open, 2),
                ("s", 20, Place::Open, 1),
                ("q", 30, Place::Lead(LineAt::Height(2)), 1),
            ]
        );
        assert_eq!(LineAt::Height(2).at_or_below(Some(2)), Some(true));
        assert_eq!(LineAt::Height(2).at_or_below(Some(5)), Some(false));
        assert_eq!(LineAt::NoOpenHolder.at_or_below(Some(5)), None);
        assert_eq!(set_up_again(&lines), [("d".to_owned(), 2)]);
    }

    // two open places and as many lead places, l holding a lead place before the wait. w waits
    // from 10 to 40 ms with both open places held by o1 and o2, 5 and 6 tall, setting up, and
    // both lead places free. o1 gives its place back at 40 ms, as w takes it. 3 tall, w is at or
    // below the line, 5, so a lead place isn't one it can take: it waits behind o1 and o2 the
    // whole wait. 10 tall, above the line, it could have had a free lead place, and the whole wait
    // is the remainder.
    #[test]
    fn a_wait_behind_full_open_places_is_split_by_its_line() {
        let split = |waiter: u32| {
            let lines = waited_on(&[
                (
                    "w",
                    waiter,
                    &[("admission", 40, 45), ("build-slot", 45, 90)],
                ),
                ("o1", 5, &[("admission", 0, 40), ("unit-work", 1, 40)]),
                ("o2", 6, &[("admission", 0, 50), ("unit-work", 1, 50)]),
                ("l", 20, &[("lead-admission", 0, 5), ("unit-work", 1, 5)]),
            ]);
            let found = admission(&lines);
            assert_eq!(found.waits.len(), 1, "{found:?}");
            behind(&lines, &found.waits).remove(0).parts
        };
        assert_eq!(
            split(3),
            Parts {
                setting_up_ns: 30 * MS,
                ..Parts::default()
            }
        );
        assert_eq!(
            split(10),
            Parts {
                remainder_ns: 30 * MS,
                ..Parts::default()
            }
        );
    }

    // two open places: w, 3 tall and at or below the line, waits from 10 to 40 ms behind o1 and
    // o2. o1 gives its place back at 20 ms and o3, more urgent, takes it at 22 ms, so 20 to 22 ms
    // a place w could take was free until another unit was granted it: that's its own part, and
    // the rest of the wait is spent behind the holders.
    #[test]
    fn a_place_free_until_another_unit_takes_it_is_its_own_part() {
        let lines = waited_on(&[
            ("w", 3, &[("admission", 40, 45), ("build-slot", 45, 90)]),
            ("o1", 5, &[("admission", 0, 20), ("unit-work", 1, 20)]),
            ("o2", 6, &[("admission", 0, 40), ("unit-work", 1, 40)]),
            ("o3", 9, &[("admission", 22, 50), ("unit-work", 23, 50)]),
        ]);
        let found = admission(&lines);
        assert_eq!(found.waits.len(), 1, "{found:?}");
        assert_eq!(
            behind(&lines, &found.waits).remove(0).parts,
            Parts {
                setting_up_ns: 28 * MS,
                handed_on_ns: 2 * MS,
                ..Parts::default()
            }
        );
    }

    // the line follows the open places' holders: a place given back and another taken at one
    // instant leave the line the taker's, and with none held there's no line.
    #[test]
    fn the_line_is_the_least_open_holder_with_give_backs_first() {
        let held = held_over(&[(0, 10, Some(5)), (10, 20, Some(8)), (5, 10, None)]);
        let lines: Vec<(u64, LineAt)> = held.iter().map(|&(at, held)| (at, held.line)).collect();
        assert_eq!(at_instant(&lines, 0), Some(LineAt::Height(5)));
        assert_eq!(at_instant(&lines, 5), Some(LineAt::Unrecorded));
        assert_eq!(at_instant(&lines, 10), Some(LineAt::Height(8)));
        assert_eq!(at_instant(&lines, 20), Some(LineAt::NoOpenHolder));
        assert_eq!(at_instant(&lines[1..], 0), None);
    }
}
