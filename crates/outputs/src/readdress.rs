//! re-addressing: a built output's bytes added again at the content-addressed path those bytes
//! give, so a dependent that names that path is unchanged whenever the bytes are, whatever built
//! them. that's early cutoff without content-addressed derivations, which Lix doesn't have.
//!
//! the address is computed here, from the NAR hash and references the daemon records for the
//! output, with the same code that computes every other path. bytes move only for an address
//! that isn't valid yet, which is exactly when the output changed and its dependents rebuild
//! anyway.
//!
//! re-addressing owns its addresses' provenance: each is recorded with its output's record before
//! the daemon holds it, so an asserted output's bytes stay asserted under their new path.

use std::collections::HashSet;
use std::fmt;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll, ready};

use shikumi_derivation::{References, SelfReference, SourceAddress, StoreDir, StorePath};
use shikumi_state::{Database, StateError, Write};
use shikumi_transport::{NarReader, PathInfo, SourceNar, StoreTransport, TransportError};
use tokio::io::{AsyncRead, ReadBuf};

/// one output, re-addressed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Readdressed {
    pub output: StorePath,
    pub address: SourceAddress,
    /// the NAR bytes read from the output and sent to the daemon: zero when the address was
    /// already valid, which is the cutoff the caller is after.
    pub sent: u64,
}

#[derive(Debug)]
pub enum ReaddressError {
    Transport(TransportError),
    State(StateError),
    /// outputs that refer to their own store path, as absolute paths. none of the batch is added.
    SelfReference(Vec<String>),
}

impl fmt::Display for ReaddressError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(error) => error.fmt(f),
            Self::State(error) => error.fmt(f),
            Self::SelfReference(outputs) => write!(
                f,
                "can't re-address {}: a content-addressed path can't refer to itself, so a unit whose output does has to be a leaf that isn't re-addressed",
                outputs
                    .iter()
                    .map(|output| format!("'{output}', which refers to its own store path"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }
}

impl std::error::Error for ReaddressError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Transport(error) => Some(error),
            Self::State(error) => Some(error),
            Self::SelfReference(_) => None,
        }
    }
}

impl From<TransportError> for ReaddressError {
    fn from(error: TransportError) -> Self {
        Self::Transport(error)
    }
}

impl From<StateError> for ReaddressError {
    fn from(error: StateError) -> Self {
        Self::State(error)
    }
}

/// the content-addressed path a built output's bytes give: its own name, the NAR hash the daemon
/// records, and its references other than itself. an output that refers to itself has none.
pub fn output_address(dir: &StoreDir, info: &PathInfo) -> Result<SourceAddress, SelfReference> {
    dir.source_address(
        &info.path.store_name(),
        info.nar_hash,
        References::of(&info.path, info.references.iter().cloned()),
    )
}

/// re-addresses each output, in input order, putting every address into `hold`, which the caller
/// keeps while it builds on them: an address found valid isn't sent again, and without the hold an
/// unrooted one could be collected between that check and the build that names it. the outputs
/// must be valid, held by the caller, and have a provenance record in `database`. an output whose
/// references include itself, or that has no record, fails the whole batch before anything is
/// added, naming every such output.
///
/// cost is linear in the batch: one path-info query, one write transaction carrying the records
/// and one validity query over all of it, then one add carrying only the NARs of addresses that
/// weren't valid, each streamed from the daemon back to it as it's read.
pub async fn readdress<T: StoreTransport>(
    store: &T,
    dir: &StoreDir,
    database: &Database,
    outputs: &[StorePath],
    hold: &T::Hold,
) -> Result<Vec<Readdressed>, ReaddressError> {
    let infos = store.query_path_info(outputs).await?;
    let (readdressed, ()) =
        readdress_with(store, dir, database, infos, hold, |_, _| Ok(())).await?;
    Ok(readdressed)
}

/// [`readdress`] for outputs whose path info the caller already has, with `within` run in the
/// same write transaction as the records the addresses carry, before them. it sees the addresses
/// in input order. a caller that records its outputs makes one transaction and one path-info
/// query per batch this way, where recording them first would make two of each.
pub async fn readdress_with<T, R>(
    store: &T,
    dir: &StoreDir,
    database: &Database,
    infos: Vec<PathInfo>,
    hold: &T::Hold,
    within: impl FnOnce(&Write<'_>, &[SourceAddress]) -> Result<R, StateError> + Send + 'static,
) -> Result<(Vec<Readdressed>, R), ReaddressError>
where
    T: StoreTransport,
    R: Send + 'static,
{
    let outputs: Vec<StorePath> = infos.iter().map(|info| info.path.clone()).collect();
    let mut addresses = Vec::with_capacity(infos.len());
    let mut refusing = Vec::new();
    for info in &infos {
        match output_address(dir, info) {
            Ok(address) => addresses.push(address),
            Err(_) => refusing.push(dir.display(&info.path)),
        }
    }
    if !refusing.is_empty() {
        return Err(ReaddressError::SelfReference(refusing));
    }
    // each address is recorded before the daemon holds it, as the output it was made from is:
    // a valid content-addressed path without a record is one the push path lets through.
    let carried: Vec<(StorePath, StorePath)> = outputs
        .iter()
        .zip(&addresses)
        .map(|(output, address)| (output.clone(), address.path().clone()))
        .collect();
    let seen = addresses.clone();
    let within = database
        .write_blocking(move |write| {
            let within = within(write, &seen)?;
            write.carry(&carried)?;
            Ok(within)
        })
        .await?;
    let paths: Vec<StorePath> = addresses
        .iter()
        .map(|address| address.path().clone())
        .collect();
    let valid = store.hold(hold, &paths).await?;
    let counters: Vec<Arc<AtomicU64>> = infos.iter().map(|_| Arc::default()).collect();
    // two outputs with the same bytes and name share an address; its bytes go once.
    let mut sending = HashSet::new();
    let sources: Vec<SourceNar> = infos
        .iter()
        .zip(&addresses)
        .zip(&counters)
        .filter(|((_, address), _)| {
            !valid.contains(address.path()) && sending.insert(address.path().clone())
        })
        .map(|((info, address), counter)| SourceNar {
            address: address.clone(),
            nar_size: info.nar_size,
            nar: Box::new(Counted {
                inner: store.read_nar(info),
                count: counter.clone(),
            }),
        })
        .collect();
    store.add_sources(sources).await?;
    let readdressed = outputs
        .iter()
        .zip(addresses)
        .zip(counters)
        .map(|((output, address), counter)| Readdressed {
            output: output.clone(),
            address,
            sent: counter.load(Ordering::Relaxed),
        })
        .collect();
    Ok((readdressed, within))
}

/// counts what a reader yields, so what a re-add sent is measured where it's read rather than
/// inferred from what the caller expected to happen.
struct Counted {
    inner: NarReader,
    count: Arc<AtomicU64>,
}

impl AsyncRead for Counted {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        ready!(Pin::new(&mut this.inner).poll_read(cx, buf))?;
        this.count
            .fetch_add((buf.filled().len() - before) as u64, Ordering::Relaxed);
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shikumi_derivation::{NarNode, Sha256, StoreName};
    use shikumi_state::{Facts, OutputRecord, Provenance, Redistribution};
    use shikumi_transport::{MemoryHold, MemoryStore};
    use std::collections::BTreeSet;

    fn block_on<T>(future: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(future)
    }

    fn output(name: &str) -> StorePath {
        let digest = Sha256::digest(name.as_bytes()).to_base32();
        StorePath::from_base_name(&format!("{}-{name}", &digest[..32])).unwrap()
    }

    fn nar(contents: &[u8]) -> Vec<u8> {
        NarNode::regular(false, contents.to_vec())
            .to_nar()
            .unwrap()
            .bytes
    }

    struct World {
        _directory: tempfile::TempDir,
        dir: StoreDir,
        store: MemoryStore,
        database: Database,
    }

    impl World {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            Self {
                database: Database::open(&directory.path().join("state.sqlite")).unwrap(),
                _directory: directory,
                dir: StoreDir::default(),
                store: MemoryStore::default(),
            }
        }

        /// a valid output, recorded first as whoever produced it records it.
        fn produce(
            &self,
            path: &StorePath,
            references: BTreeSet<StorePath>,
            nar: Vec<u8>,
            provenance: Provenance,
            redistribution: Redistribution,
        ) {
            let record = OutputRecord {
                path: path.clone(),
                facts: Facts {
                    provenance,
                    nar_hash: Sha256::digest(&nar),
                    redistribution,
                    family: None,
                    home: shikumi_state::Home::Store,
                },
            };
            self.database
                .write(move |write| write.record_outputs(&[record]))
                .unwrap();
            self.store.insert(path.clone(), references, nar);
        }

        fn built(&self, path: &StorePath, references: BTreeSet<StorePath>, nar: Vec<u8>) {
            self.produce(
                path,
                references,
                nar,
                Provenance::Built,
                Redistribution::Allowed,
            );
        }

        fn readdress(&self, outputs: &[StorePath]) -> Result<Vec<Readdressed>, ReaddressError> {
            self.readdress_held(outputs, &MemoryHold::default())
        }

        fn readdress_held(
            &self,
            outputs: &[StorePath],
            hold: &MemoryHold,
        ) -> Result<Vec<Readdressed>, ReaddressError> {
            block_on(readdress(
                &self.store,
                &self.dir,
                &self.database,
                outputs,
                hold,
            ))
        }

        fn record(&self, path: &StorePath) -> Option<OutputRecord> {
            self.database
                .read(|read| read.outputs(std::slice::from_ref(path)))
                .unwrap()
                .remove(path)
        }
    }

    #[test]
    fn a_new_output_is_added_at_the_address_its_bytes_give() {
        let world = World::new();
        let built = output("a");
        let bytes = nar(b"a");
        world.built(&built, BTreeSet::new(), bytes.clone());
        let readdressed = world.readdress(std::slice::from_ref(&built)).unwrap();
        let expected = world
            .dir
            .source_address(
                &StoreName::new("a").unwrap(),
                Sha256::digest(&bytes),
                References::default(),
            )
            .unwrap();
        assert_eq!(readdressed[0].address, expected);
        assert_eq!(readdressed[0].sent, bytes.len() as u64);
        assert!(world.store.holds(expected.path()));
    }

    // the cutoff itself: a rebuilt output with the same bytes under another input-addressed path
    // lands on the address already there, and nothing is sent for it.
    #[test]
    fn an_output_whose_bytes_are_already_addressed_sends_nothing() {
        let world = World::new();
        let (first, second) = (output("a"), output("a-rebuilt"));
        world.built(&first, BTreeSet::new(), nar(b"same"));
        let earlier = world.readdress(&[first]).unwrap();
        // a rebuild's path differs, but its name is the unit's, so give it the same name.
        let rebuilt =
            StorePath::from_base_name(&format!("{}-a", &second.base_name()[..32])).unwrap();
        world.built(&rebuilt, BTreeSet::new(), nar(b"same"));
        let received = world.store.received();
        let later = world.readdress(&[rebuilt]).unwrap();
        assert_eq!(later[0].address, earlier[0].address);
        assert_eq!(later[0].sent, 0);
        assert_eq!(world.store.received(), received);
    }

    #[test]
    fn references_to_other_paths_carry_over_into_the_address() {
        let world = World::new();
        let dependency = output("dep");
        world.built(&dependency, BTreeSet::new(), nar(b"dep"));
        let built = output("user");
        world.built(&built, BTreeSet::from([dependency.clone()]), nar(b"user"));
        let readdressed = world.readdress(&[built]).unwrap();
        assert_eq!(
            readdressed[0].address.references(),
            &BTreeSet::from([dependency])
        );
    }

    #[test]
    fn an_output_that_refers_to_itself_fails_the_batch_naming_it_and_adds_nothing() {
        let world = World::new();
        let (plain, selfish) = (output("plain"), output("selfish"));
        world.built(&plain, BTreeSet::new(), nar(b"plain"));
        world.built(&selfish, BTreeSet::from([selfish.clone()]), nar(b"selfish"));
        let held = world.store.len();
        match world.readdress(&[plain, selfish.clone()]) {
            Err(ReaddressError::SelfReference(outputs)) => {
                assert_eq!(outputs, vec![world.dir.display(&selfish)]);
                let message = ReaddressError::SelfReference(outputs).to_string();
                assert!(message.contains(&world.dir.display(&selfish)), "{message}");
            }
            other => panic!("expected the self-reference to be refused, got {other:?}"),
        }
        assert_eq!(world.store.len(), held);
    }

    #[test]
    fn two_outputs_with_one_address_send_their_bytes_once() {
        let world = World::new();
        let first = output("twin");
        let second =
            StorePath::from_base_name(&format!("{}-twin", &output("other").base_name()[..32]))
                .unwrap();
        world.built(&first, BTreeSet::new(), nar(b"twin"));
        world.built(&second, BTreeSet::new(), nar(b"twin"));
        let readdressed = world.readdress(&[first, second]).unwrap();
        assert_eq!(readdressed[0].address, readdressed[1].address);
        assert_eq!(world.store.received(), nar(b"twin").len() as u64);
    }

    // the content-addressed path is as asserted as the bytes it was made from, and is recorded so
    // before the daemon holds it: the push path reads that record, and a valid path without one
    // passes it as something Shikumi didn't produce.
    #[test]
    fn an_asserted_output_s_address_is_recorded_asserted_before_it_s_registered() {
        let world = World::new();
        let asserted = output("unit-out");
        world.produce(
            &asserted,
            BTreeSet::new(),
            nar(b"unit"),
            Provenance::Asserted,
            Redistribution::Forbidden,
        );
        let readdressed = world.readdress(std::slice::from_ref(&asserted)).unwrap();
        let address = readdressed[0].address.path();
        assert!(world.store.holds(address));
        assert_eq!(
            world.record(address),
            Some(OutputRecord {
                path: address.clone(),
                facts: world.record(&asserted).unwrap().facts,
            }),
            "the re-addressed path has no record of its own"
        );
    }

    // an output nobody recorded has nothing to carry, so its address would be valid and
    // unrecorded. the batch is refused before anything is added.
    #[test]
    fn an_unrecorded_output_is_refused_and_nothing_is_added() {
        let world = World::new();
        let recorded = output("recorded");
        world.built(&recorded, BTreeSet::new(), nar(b"recorded"));
        let unrecorded = output("unrecorded");
        world
            .store
            .insert(unrecorded.clone(), BTreeSet::new(), nar(b"unrecorded"));
        let held = world.store.len();
        match world.readdress(&[recorded, unrecorded]) {
            Err(ReaddressError::State(StateError::Conflict { detail, .. })) => {
                assert!(detail.contains("unrecorded"), "{detail}");
            }
            other => panic!("expected the unrecorded output to be refused, got {other:?}"),
        }
        assert_eq!(world.store.len(), held);
    }

    // early cutoff's reuse: an address found valid isn't sent again, and the caller builds on it.
    // an unrooted one, from an older generation, collected by another user's collection right
    // after the check, would leave the caller naming a path the daemon no longer holds.
    #[test]
    fn a_reused_address_survives_a_collection_right_after_its_check() {
        let world = World::new();
        let (first, second) = (output("a"), output("a-rebuilt"));
        world.built(&first, BTreeSet::new(), nar(b"same"));
        let earlier = world.readdress(&[first]).unwrap();
        let rebuilt =
            StorePath::from_base_name(&format!("{}-a", &second.base_name()[..32])).unwrap();
        world.built(&rebuilt, BTreeSet::new(), nar(b"same"));
        // the rebuilt output is the caller's, rooted by it; the earlier address isn't rooted.
        let links = tempfile::tempdir().unwrap();
        block_on(world.store.add_roots(&[shikumi_transport::GcRoot {
            link: links.path().join("rebuilt"),
            path: rebuilt.clone(),
        }]))
        .unwrap();
        world.store.collect_after_next_query();
        let hold = MemoryHold::default();
        let later = world.readdress_held(&[rebuilt], &hold).unwrap();
        assert_eq!(later[0].address, earlier[0].address);
        assert!(
            world.store.holds(later[0].address.path()),
            "re-addressing returned an address the collection took"
        );
    }
}
