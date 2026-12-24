//! one derivation per unit as an executor. the action's derivation is added and built by the
//! daemon, its output is re-addressed by content, and what the build says of its own sandbox
//! decides what vouches for it.

use std::collections::BTreeSet;
use std::sync::Arc;

use shikumi_action::word::Word;
use shikumi_action::{Action, OUTPUT, output};
use shikumi_derivation::{StoreDerivation, StorePath};
use shikumi_outputs::{Readdressed, readdress_with};
use shikumi_state::{
    Binding, Facts, Origin, OutputRecord, Provenance, Redistribution, StateError, Write,
};
use shikumi_trace::{Chain, Resource, SpanId, Step, Trace, UnitName};
use shikumi_transport::{Answer, BuildTarget, ClientOptions, Did, StoreTransport, Told};

use crate::queue::Holder;
use crate::{Core, EngineError};

/// why a derivation's build doesn't make its output built here, as the end of a sentence naming the
/// output or its unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unvouched {
    /// the store ran no builder for this request.
    NotBuilt(Did),
    /// the builder's first line wasn't its own word.
    Silent,
    /// the build could see more than its sandbox.
    Unlike(Word),
    /// a second build gave other bytes than the ones the store holds.
    Differs,
}

impl std::fmt::Display for Unvouched {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotBuilt(Did::Substituted) => {
                f.write_str("a binary cache gave it, so no build here says what it could see")
            }
            Self::NotBuilt(Did::Had | Did::Built) => f.write_str(
                "the store had it already, so no build for this request says what it could see",
            ),
            Self::Silent => f.write_str("its build said nothing of what it could see"),
            Self::Unlike(word) => write!(f, "its build didn't run in a sandbox alone: {word}"),
            Self::Differs => f.write_str("building it again gave other bytes"),
        }
    }
}

/// what vouches for a build the store did as `did`, whose builder said `word` first.
fn vouched(did: Did, word: Option<Word>) -> Result<(), Unvouched> {
    match (did, word) {
        (Did::Substituted | Did::Had, _) => Err(Unvouched::NotBuilt(did)),
        (Did::Built, None) => Err(Unvouched::Silent),
        (Did::Built, Some(word)) if word.sandboxed() => Ok(()),
        (Did::Built, Some(word)) => Err(Unvouched::Unlike(word)),
    }
}

/// what one derivation build gave.
#[derive(Debug)]
pub(crate) struct Derived {
    /// the record of the output the daemon registered.
    pub(crate) built: OutputRecord,
    /// the output's content-addressed form.
    pub(crate) readdressed: Readdressed,
    /// what the unit's own program printed, without the word its build starts with, and how many
    /// lines weren't kept. empty where the daemon ran no builder.
    pub(crate) printed: (String, usize),
    /// why the build itself doesn't make the output built here, where it doesn't.
    pub(crate) unvouched: Option<Unvouched>,
}

/// what one derivation build is of.
#[derive(Debug)]
pub(crate) struct Deriving<'a, 'p> {
    pub(crate) unit: &'a UnitName,
    pub(crate) action: &'a Action,
    pub(crate) drv: &'a StoreDerivation,
    /// whether an input rests on an output a source-reads hit gave the build. such an output
    /// stands for an action no sandbox ran, so it makes this output asserted whatever the inputs'
    /// records say.
    pub(crate) rests: bool,
    /// the build slot the daemon's build takes. only the build itself holds it. adding the
    /// derivation, holding its paths and recording what it gave work outside the slot.
    pub(crate) build_slot: crate::queue::Claim<'a>,
    /// the unit's place for unit work, given back as it queues for its build slot and taken again
    /// once the daemon's build returns. a confirmation's build has none.
    pub(crate) place: Option<&'a mut crate::queue::Place<'p>>,
    /// the engine's pool of tokens and how many the build takes after its slot, for a build
    /// whose cores this machine's other work shares.
    pub(crate) tokens: Option<(&'a crate::jobserver::Jobserver, usize)>,
    /// the outputs listed by the nodes among the action's inputs. no action made a node, so it
    /// counts as what it lists.
    pub(crate) listed: Vec<StorePath>,
    /// whether the output is built again where the store has it already. a confirmation needs that,
    /// since only a build says what it could see.
    pub(crate) again: bool,
}

/// the client's Nix configuration as the engine read it, once, for every derivation build after.
/// the span is in the trace of the build that read it, and only that trace may name it. the weak
/// handle keeps that trace's allocation, so no later trace can have its address while this lives.
#[derive(Debug)]
pub(crate) struct OptionsRead {
    options: ClientOptions,
    span: Option<SpanId>,
    reader: std::sync::Weak<Trace>,
}

impl<T: StoreTransport + Send + Sync + 'static> Core<T> {
    /// the client's Nix configuration, read through the host's `nix` the first time a derivation
    /// build needs it, released by that build's `chain`, and kept for every later one. a build
    /// that runs nothing as a derivation never reads it. the span that read it comes back only to
    /// a caller under the trace it's in. a build or confirmation on the same engine under another
    /// trace never waited for that read, and its own trace has no such span.
    async fn options(
        &self,
        trace: &Arc<Trace>,
        chain: &Chain,
    ) -> Result<(ClientOptions, Option<SpanId>), EngineError> {
        let read = self
            .options
            .get_or_try_init(|| async {
                let (options, span) = trace
                    .time_async(
                        Step::ClientConfiguration,
                        None,
                        chain.released(),
                        self.store.options(),
                    )
                    .await;
                Ok::<_, EngineError>(OptionsRead {
                    options: options?,
                    span,
                    reader: Arc::downgrade(trace),
                })
            })
            .await?;
        let same = std::ptr::eq(read.reader.as_ptr(), Arc::as_ptr(trace));
        Ok((read.options, read.span.filter(|_| same)))
    }

    /// builds `deriving`'s derivation, records its output and the action's entry, and
    /// re-addresses it into `hold`, all in one write after one path-info query.
    ///
    /// `within` runs in the same write, after the output's record and before the address carries
    /// one, as confirmation needs to compare what was asserted with what was built. what it
    /// returns comes back beside the build. `chain` is what released the build, and what releases
    /// a step that reads its output once it returns.
    pub(crate) async fn run_derivation<R: Send + 'static>(
        &self,
        deriving: Deriving<'_, '_>,
        hold: &T::Hold,
        trace: &Arc<Trace>,
        chain: &mut Chain,
        within: impl FnOnce(&Write<'_>, &OutputRecord) -> Result<R, StateError> + Send + 'static,
    ) -> Result<(Derived, R), EngineError> {
        let Deriving {
            unit,
            action,
            drv,
            rests,
            build_slot,
            mut place,
            tokens,
            listed,
            again,
        } = deriving;
        let name = Some(unit);
        // held before they exist. the `.drv` between its add and its build, and the output between
        // its build and the read below, may each be on a connection or in a process that has
        // ended by the time the next step runs. only this hold keeps them from a collection.
        let produced = [
            drv.path().clone(),
            drv.output(OUTPUT)
                .expect("an action's derivation has its one output")
                .clone(),
        ];
        // the derivation is added while the options it's built with are read, since neither
        // needs the other. a daemon on another machine builds on that machine's cores, which
        // these aren't, so it's told nothing and its own settings decide.
        let mut written = chain.clone();
        let adding = async {
            let held = trace
                .time_step(
                    &mut written,
                    Step::Hold,
                    name,
                    self.store.hold(hold, &produced),
                )
                .await?;
            trace
                .time_step(
                    &mut written,
                    Step::DrvWrite,
                    name,
                    self.store.add_derivations(&[drv]),
                )
                .await?;
            Ok::<_, EngineError>(held)
        };
        let reading = async {
            match self.store.local() {
                true => self.options(trace, chain).await.map(Some),
                false => Ok(None),
            }
        };
        let (held, read) = tokio::try_join!(adding, reading)?;
        *chain = written;
        let told = read.map(|(options, span)| {
            if let Some(span) = span {
                chain.wait_for(span);
            }
            Told {
                cores: self.cores,
                options,
            }
        });
        let target = BuildTarget {
            derivation: drv.path().clone(),
            outputs: BTreeSet::from([output().clone()]),
        };
        let holder = Holder { trace, unit };
        if let Some(place) = place.as_deref_mut() {
            place.give_back();
        }
        let build_slot = build_slot.take(Resource::BuildSlot, chain, holder).await;
        let asked = trace.now();
        let _tokens = match tokens {
            Some((pool, count)) => {
                let taken = pool
                    .take_many(count)
                    .await
                    .map_err(|source| EngineError::Io {
                        path: pool.path().to_owned(),
                        source,
                    })?;
                let granted = trace.now();
                chain.queued(Resource::Core, asked, granted);
                Some(holder.held(taken, Resource::Core, granted.ns()))
            }
            None => None,
        };
        let mut reported = trace
            .time_step(
                chain,
                Step::Build,
                name,
                self.store.build(std::slice::from_ref(&target), told),
            )
            .await?;
        let had = |answers: &[Answer]| answers.iter().any(|answer| answer.did != Did::Built);
        let checked = match again && had(&reported) {
            // in the slot, since the daemon runs the builder again.
            true => trace
                .time_step(
                    chain,
                    Step::Build,
                    name,
                    self.store.check(std::slice::from_ref(&target)),
                )
                .await?
                .pop(),
            false => None,
        };
        drop((build_slot, _tokens));
        if let Some(place) = place {
            place
                .take_again(crate::queue::Stage::Finishing, chain)
                .await;
        }
        let unreported = || EngineError::Unit {
            unit: unit.to_string(),
            detail: format!("the daemon reported no output for {}", drv.path()),
        };
        let Answer {
            mut outputs,
            did,
            log,
        } = reported.pop().ok_or_else(unreported)?;
        let output = outputs.remove(OUTPUT).ok_or_else(unreported)?;
        let (did, log, same) = match checked {
            Some(checked) => (Did::Built, checked.log, checked.same),
            None => (did, log, true),
        };
        let word = Word::read(log.first());
        let printed = match &word {
            Some(_) => log.text().split_once('\n').map_or("", |(_, rest)| rest),
            None => log.text(),
        };
        let printed = (printed.to_owned(), log.dropped());
        let unvouched = match same {
            true => vouched(did, word).err(),
            false => Some(Unvouched::Differs),
        };
        // only what the store lacked before this build is its own to name.
        crate::added(
            trace,
            &self.dir,
            [drv.path(), &output]
                .into_iter()
                .filter(|path| !held.contains(*path)),
        );
        let inputs: Vec<StorePath> = action.inputs().iter().cloned().chain(listed).collect();
        let whole = unvouched.is_none();
        let family = action.family().clone();
        let derivation = drv.path().clone();
        let (mut readdressed, (built, within)) = trace
            .time_step(chain, Step::Readdress, name, async {
                let infos = self
                    .store
                    .query_path_info(std::slice::from_ref(&output))
                    .await?;
                let nar_hash = infos[0].nar_hash;
                let store = self.store.clone();
                let recorded = readdress_with(
                    self.store.as_ref(),
                    &self.dir,
                    &self.cache.database,
                    infos,
                    hold,
                    move |write, addresses, valid| {
                        let adding: Vec<StorePath> = addresses
                            .iter()
                            .map(|address| address.path().clone())
                            .filter(|path| !valid.contains(path))
                            .collect();
                        store.record_in(write, &adding)?;
                        let (built, origin) = record_built(
                            write,
                            &derivation,
                            output,
                            nar_hash,
                            family,
                            &inputs,
                            whole && !rests,
                        )?;
                        if !same {
                            write.mark_irreproducible(
                                &derivation,
                                shikumi_state::Evidence::Checked,
                            )?;
                        }
                        let within = within(write, &built)?;
                        write.record_actions(&[Binding {
                            derivation,
                            output: addresses[0].path().clone(),
                            origin,
                        }])?;
                        Ok((built, within))
                    },
                )
                .await?;
                Ok::<_, EngineError>(recorded)
            })
            .await?;
        let readdressed = readdressed.pop().expect("one output in, one out");
        if readdressed.sent > 0 {
            crate::added(trace, &self.dir, [readdressed.address.path()]);
        }
        self.closures.insert(
            readdressed.address.path().clone(),
            readdressed.address.references(),
        );
        Ok((
            Derived {
                built,
                readdressed,
                printed,
                unvouched,
            },
            within,
        ))
    }
}

/// records a derivation's output as its producer does, and gives what vouches for its binding. it's
/// built here in the action's family where `vouched` says its own build shows it was sandboxed and
/// rests on no source-reads hit, and is worth no more than what it was built from. an input with no
/// record, such as a toolchain, was never Shikumi's to vouch for and takes nothing away.
fn record_built(
    write: &Write<'_>,
    derivation: &StorePath,
    output: StorePath,
    nar_hash: shikumi_derivation::Sha256,
    family: shikumi_state::Family,
    inputs: &[StorePath],
    vouched: bool,
) -> Result<(OutputRecord, Origin), StateError> {
    let recorded = write.outputs(inputs)?;
    let origins = write.origins_of(recorded.keys())?;
    let own = match vouched {
        true => Origin::Here,
        false => Origin::Asserted,
    };
    let rested = own.resting_on(recorded.iter().map(|(path, input)| {
        match input.facts.provenance {
            Provenance::Asserted => Origin::Asserted,
            // a record says built with no more than that. only the binding that gave the output
            // says whether its build was sandboxed.
            Provenance::Built => origins.get(path).copied().unwrap_or(Origin::Unshown),
        }
    }));
    // built here rests on nothing less than that. an input whose own build never said it was
    // sandboxed, as one an older Shikumi recorded, leaves this output asserted.
    let origin = if rested < Origin::Here {
        Origin::Asserted
    } else {
        rested
    };
    let record = OutputRecord {
        path: output,
        facts: Facts {
            provenance: match origin {
                Origin::Asserted => Provenance::Asserted,
                Origin::Unshown | Origin::Here | Origin::Signed => Provenance::Built,
            },
            nar_hash,
            redistribution: Redistribution::Allowed,
            family: Some(family),
            home: shikumi_state::Home::Store,
        },
    };
    // the daemon built this derivation's output again, its earlier bytes collected, and got other
    // bytes. so the derivation gives different bytes from one build to the next, and the record of
    // the collected bytes names nothing any more.
    let earlier = write.outputs(std::slice::from_ref(&record.path))?;
    match earlier.get(&record.path) {
        Some(earlier) if earlier.facts.nar_hash != nar_hash => {
            write.mark_irreproducible(derivation, shikumi_state::Evidence::Rebuilt)?;
            write.record_rebuilt(&record)?;
        }
        Some(_) | None => write.record_outputs(std::slice::from_ref(&record))?,
    }
    Ok((record, origin))
}

#[cfg(test)]
mod tests {
    use shikumi_derivation::Sha256;
    use shikumi_state::Database;

    use super::*;

    fn path(name: &str) -> StorePath {
        StorePath::from_base_name(&format!("{}-{name}", "a".repeat(32))).unwrap()
    }

    // a sandboxed build is built here only over inputs that are. one recorded as built by a daemon
    // that was never asked, as an older Shikumi's are, or with no binding left to say, takes it all
    // the way down to asserted, since a push takes whatever is recorded as built.
    #[test]
    fn a_build_over_an_input_nothing_shows_was_sandboxed_is_asserted() {
        for (beneath, expected) in [
            (Some(Origin::Here), (Provenance::Built, Origin::Here)),
            (Some(Origin::Signed), (Provenance::Built, Origin::Here)),
            (
                Some(Origin::Unshown),
                (Provenance::Asserted, Origin::Asserted),
            ),
            (None, (Provenance::Asserted, Origin::Asserted)),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
            let family = shikumi_state::Family::new("test").unwrap();
            let gave = database
                .write(move |write| {
                    let input = OutputRecord {
                        path: path("input"),
                        facts: Facts {
                            provenance: Provenance::Built,
                            nar_hash: Sha256::from_bytes([1; 32]),
                            redistribution: Redistribution::Allowed,
                            family: Some(family.clone()),
                            home: shikumi_state::Home::Store,
                        },
                    };
                    write.record_outputs(std::slice::from_ref(&input))?;
                    if let Some(origin) = beneath {
                        write.record_actions(&[Binding {
                            derivation: path("input.drv"),
                            output: path("input"),
                            origin,
                        }])?;
                    }
                    let (record, origin) = record_built(
                        write,
                        &path("unit.drv"),
                        path("unit"),
                        Sha256::from_bytes([2; 32]),
                        family,
                        &[path("input")],
                        true,
                    )?;
                    Ok((record.facts.provenance, origin))
                })
                .unwrap();
            assert_eq!(gave, expected, "over an input vouched for by {beneath:?}");
        }
    }
}
