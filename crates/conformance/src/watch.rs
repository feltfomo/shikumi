//! what a run says on stderr as it goes, so a run that stops says where it stopped: a line as each
//! step starts, and a line as each store operation starts and as it ends or is dropped, numbered so
//! operations running side by side pair up. a store operation still unanswered past [`DEADLINE`]
//! fails the run, naming its step and operation. the deadline only makes a hang visible: it sits
//! far above any operation's time, and a run that reaches it still fails its check.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use shikumi_derivation::{OutputName, StoreDerivation, StorePath};
use shikumi_transport::{
    BuildTarget, ClientOptions, GcRoot, LocalRoots, NarReader, PathInfo, SourceNar, StoreTransport,
    Told, TransportError, Trust,
};

/// how long one store operation may go unanswered. a whole run of every transport takes a small
/// part of it, so only an operation that will never answer reaches it.
const DEADLINE: Duration = Duration::from_secs(600);

/// the step the run is in, which every operation names.
static STEP: Mutex<&'static str> = Mutex::new("start");

/// the next operation's number.
static NEXT: AtomicU64 = AtomicU64::new(0);

/// when the run's first line was written, which every line counts from.
static STARTED: OnceLock<Instant> = OnceLock::new();

fn seconds() -> f64 {
    STARTED.get_or_init(Instant::now).elapsed().as_secs_f64()
}

/// says the run has started the step `name`, which the operations after it name.
pub(crate) fn step(name: &'static str) {
    *STEP.lock().expect("no panic holds the step's name") = name;
    eprintln!("conformance: {:.3}s step {name}", seconds());
}

fn current() -> &'static str {
    *STEP.lock().expect("no panic holds the step's name")
}

/// an operation under way, which says how it ended: answered, or dropped by its caller first.
struct Running {
    number: u64,
    started: Instant,
    answered: bool,
}

impl Drop for Running {
    fn drop(&mut self) {
        let how = if self.answered { "end" } else { "dropped" };
        eprintln!(
            "conformance: {:.3}s op {} {how} after {} ms",
            seconds(),
            self.number,
            self.started.elapsed().as_millis()
        );
    }
}

/// runs `operation`'s future `run`, saying when it starts and ends, and fails it past
/// [`DEADLINE`].
async fn watched<R>(
    operation: &'static str,
    run: impl Future<Output = Result<R, TransportError>>,
) -> Result<R, TransportError> {
    within(DEADLINE, operation, run).await
}

/// [`watched`] with the deadline `deadline`.
async fn within<R>(
    deadline: Duration,
    operation: &'static str,
    run: impl Future<Output = Result<R, TransportError>>,
) -> Result<R, TransportError> {
    let step = current();
    let mut running = Running {
        number: NEXT.fetch_add(1, Ordering::Relaxed),
        started: Instant::now(),
        answered: false,
    };
    eprintln!(
        "conformance: {:.3}s op {} {step} {operation} start",
        seconds(),
        running.number
    );
    let answer = tokio::time::timeout(deadline, run).await;
    running.answered = true;
    answer.unwrap_or_else(|_| {
        Err(TransportError::Daemon {
            endpoint: format!("this run's store, in the step {step}"),
            operation,
            message: format!("no answer in {} ms", deadline.as_millis()),
            log: Vec::new(),
        })
    })
}

/// a store whose every operation is watched as [`watched`] says.
#[derive(Debug)]
pub(crate) struct Watched<T>(T);

impl<T> Watched<T> {
    pub(crate) fn new(store: T) -> Self {
        Self(store)
    }

    pub(crate) fn inner(&self) -> &T {
        &self.0
    }

    pub(crate) fn into_inner(self) -> T {
        self.0
    }
}

impl<T: StoreTransport + Sync> StoreTransport for Watched<T> {
    type Hold = T::Hold;

    async fn trust(&self) -> Result<Trust, TransportError> {
        watched("trust", self.0.trust()).await
    }

    async fn open(&self) -> Result<(), TransportError> {
        watched("open", self.0.open()).await
    }

    async fn options(&self) -> Result<ClientOptions, TransportError> {
        watched("options", self.0.options()).await
    }

    fn local(&self) -> bool {
        self.0.local()
    }

    fn local_roots(&self) -> Option<LocalRoots> {
        self.0.local_roots()
    }

    async fn add_derivations(
        &self,
        derivations: &[&StoreDerivation],
    ) -> Result<Vec<StorePath>, TransportError> {
        watched("add-derivations", self.0.add_derivations(derivations)).await
    }

    async fn add_sources(&self, sources: Vec<SourceNar>) -> Result<(), TransportError> {
        watched("add-sources", self.0.add_sources(sources)).await
    }

    async fn build(
        &self,
        targets: &[BuildTarget],
        told: Option<Told>,
    ) -> Result<Vec<BTreeMap<OutputName, StorePath>>, TransportError> {
        watched("build", self.0.build(targets, told)).await
    }

    async fn hold(
        &self,
        hold: &Self::Hold,
        paths: &[StorePath],
    ) -> Result<BTreeSet<StorePath>, TransportError> {
        watched("hold", self.0.hold(hold, paths)).await
    }

    async fn query_valid(
        &self,
        paths: &[StorePath],
    ) -> Result<BTreeSet<StorePath>, TransportError> {
        watched("query-valid", self.0.query_valid(paths)).await
    }

    async fn query_path_info(&self, paths: &[StorePath]) -> Result<Vec<PathInfo>, TransportError> {
        watched("query-path-info", self.0.query_path_info(paths)).await
    }

    // a reader opens nothing until it's read, and what it reads is the add's that takes it, so
    // the add is the operation that's watched.
    fn read_nar(&self, info: &PathInfo) -> NarReader {
        self.0.read_nar(info)
    }

    async fn add_roots(&self, roots: &[GcRoot]) -> Result<(), TransportError> {
        watched("add-roots", self.0.add_roots(roots)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // an operation that answers gives its answer back untouched; one that never answers fails
    // once its deadline passes, and the failure names the step it was in and the operation, so a
    // run that hangs says where.
    #[test]
    fn an_unanswered_operation_fails_naming_its_step_and_operation() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            step("a-step");
            let deadline = Duration::from_millis(50);
            let answered = within(deadline, "build", async { Ok(7) }).await;
            assert_eq!(answered.unwrap(), 7);
            let unanswered: Result<(), _> =
                within(deadline, "add-sources", std::future::pending()).await;
            let said = unanswered
                .expect_err("an operation that never answered passed")
                .to_string();
            assert!(
                said.contains("a-step") && said.contains("add-sources"),
                "the failure doesn't name its step and operation: {said}"
            );
        });
    }
}
