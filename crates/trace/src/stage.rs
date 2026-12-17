//! the parts of a build's pipeline a timeline reports its steps under: the one closed set, and the
//! one rule that places a span in it, which every reader and page reads.

use crate::{Span, Step};

shikumi_contract::closed_set! {
    /// a part of a build's pipeline, in the order a build runs them.
    Stage {
        Start = "start": "what the build does before it runs a unit: its state, planning, the source scan, its connections and holds, and its derivations",
        Inputs = "inputs": "getting the units' inputs into the store: adding sources, writing derivations, fetching downloads and asking what's valid",
        Units = "units": "each unit's run: its sandbox, its tool, and its output's add",
        Sessions = "sessions": "each unit's incremental state, seeded before its run and kept after it",
        End = "end": "what the build does once every unit is done: handing its outputs over, its results, rooting and installing",
    }
}

/// the stage `span` is part of. `quiet_ns` is when the build's units were all done, its quiet's
/// grant, if the trace has one: the steps a build takes at both ends, its state and its holds,
/// are its end's once they start after it.
pub fn stage(span: &Span, quiet_ns: Option<u64>) -> Stage {
    let after_quiet = quiet_ns.is_some_and(|quiet| span.start_ns() >= quiet);
    match span.step() {
        Step::IncrementalState
        | Step::SeedWait
        | Step::KeepWalk
        | Step::KeepHash
        | Step::KeepQueue
        | Step::KeepLock
        | Step::KeepGroup
        | Step::KeepRecord
        | Step::KeepCommit
        | Step::KeepCheckpoint
        | Step::KeepSync
        | Step::KeepWriteback
        | Step::KeepMark => Stage::Sessions,
        Step::ProcessStart
        | Step::SandboxSetup
        | Step::Compile
        | Step::Link
        | Step::Unpack
        | Step::ReadsKey
        | Step::OutputAdd
        | Step::Readdress => Stage::Units,
        // a derivation's build is a unit's when it names one, and otherwise one of the build's
        // fetches, an input.
        Step::Build if span.unit().is_some() => Stage::Units,
        Step::Build
        | Step::SourceAdd
        | Step::DrvWrite
        | Step::ValidityQuery
        | Step::Substitution
        | Step::KeyedStage
        | Step::KeyedPlace
        | Step::KeyedRegister
        | Step::EvaluationStore
        | Step::RealLocation
        | Step::TwinMirror => Stage::Inputs,
        Step::State | Step::Hold if after_quiet => Stage::End,
        Step::State
        | Step::Hold
        | Step::Connect
        | Step::ClientConfiguration
        | Step::Evaluation
        | Step::Planning
        | Step::SourceScan
        | Step::DrvSynthesis
        | Step::RunSetup => Stage::Start,
        Step::Results
        | Step::OwnerStart
        | Step::DaemonRead
        | Step::Rooting
        | Step::RootingFiles
        | Step::SetAside
        | Step::Checkpoint
        | Step::ProjectModel
        | Step::CallerVariables
        | Step::Naming
        | Step::Install
        | Step::GarbageCollection
        | Step::CacheUpkeep
        | Step::MemorySweep
        | Step::Landing
        | Step::CacheSweep
        | Step::Eviction => Stage::End,
    }
}

/// when a trace's units were all done: the grant of the first queue for the build's quiet any
/// span names, none in a trace with no units or written before quiets were queued.
pub fn quiet_ns(spans: &[Span]) -> Option<u64> {
    spans
        .iter()
        .flat_map(Span::released)
        .filter_map(|release| match *release {
            crate::Release::Queued {
                resource: crate::Resource::Quiet,
                granted_ns,
                ..
            } => Some(granted_ns),
            _ => None,
        })
        .min()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Release, Resource};

    fn span(step: Step, unit: Option<&str>, start_ns: u64) -> Span {
        Span::new(
            step,
            unit.map(|unit| shikumi_contract::Text::new(unit).unwrap()),
            start_ns,
            start_ns + 1,
            vec![Release::Start],
        )
        .unwrap()
    }

    // a build's state and holds are its start's before its units are done and its end's after.
    // a derivation build is a unit's when it names one and an input when it's a fetch. every
    // step has one stage, so none is left out of the timeline.
    #[test]
    fn a_span_s_stage_follows_its_step_and_the_build_s_quiet() {
        let quiet = Some(100);
        assert_eq!(stage(&span(Step::State, None, 10), quiet), Stage::Start);
        assert_eq!(stage(&span(Step::State, None, 150), quiet), Stage::End);
        assert_eq!(stage(&span(Step::Hold, None, 150), quiet), Stage::End);
        assert_eq!(stage(&span(Step::State, None, 150), None), Stage::Start);
        assert_eq!(
            stage(&span(Step::Build, Some("u"), 50), quiet),
            Stage::Units
        );
        assert_eq!(stage(&span(Step::Build, None, 50), quiet), Stage::Inputs);
        assert_eq!(
            stage(&span(Step::IncrementalState, Some("u"), 150), quiet),
            Stage::Sessions
        );
        for &step in Step::ALL {
            let _ = stage(&span(step, None, 0), quiet);
        }
    }

    // the build's quiet is the earliest grant of a queue for it any span names.
    #[test]
    fn the_build_s_quiet_is_its_first_grant() {
        let queued = |granted_ns| Release::Queued {
            resource: Resource::Quiet,
            asked_ns: 0,
            granted_ns,
            asked_runtime_thread: None,
            granted_runtime_thread: None,
        };
        let spans = [
            Span::new(
                Step::State,
                None,
                300,
                301,
                vec![Release::Start, queued(300)],
            )
            .unwrap(),
            Span::new(
                Step::IncrementalState,
                None,
                200,
                201,
                vec![Release::Start, queued(200)],
            )
            .unwrap(),
            span(Step::Planning, None, 0),
        ];
        assert_eq!(quiet_ns(&spans), Some(200));
        assert_eq!(quiet_ns(&spans[2..]), None);
    }
}
