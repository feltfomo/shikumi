//! a unit built as a derivation while something collects garbage between its steps. the engine adds
//! the unit's `.drv`, builds it and reads its output back to re-address it, and each step can run
//! on a different daemon connection or, on the CLI, in a different process. a path is safe between
//! two steps only if something the build keeps alive roots it there, so this probe retires every
//! idle pooled connection and deletes the `.drv` right after it's added, and does the same to the
//! output right after it's built. a build that only had the adding or building connection's
//! temporary root on either path loses it, and fails.
//!
//! a failed path-info query is what retires a pooled connection: the worker transport closes a
//! connection after any failed operation, as it would after a real one.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use shikumi_action::{Action, Program, Template, Work, Writes};
use shikumi_derivation::{OutputName, StoreDerivation, StoreDir, StoreName, StorePath};
use shikumi_engine::{Choice, Plan, Unit};
use shikumi_trace::Trace;
use shikumi_transport::{
    BuildTarget, GcRoot, NarReader, PathInfo, SourceNar, StoreTransport, TransportError, Trust,
};

use crate::HarnessError;
use crate::engine::{Context, engine, opt0};
use crate::report::Report;

/// failed queries sent at once to retire idle connections: more than any pool here keeps.
const RETIRING: usize = 16;

/// a step's gap a path has to survive a collection in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Window {
    /// the `.drv` between its add and its build.
    Derivation,
    /// the output between its build and the read that re-addresses it.
    Output,
}

impl Window {
    const ALL: [Self; 2] = [Self::Derivation, Self::Output];

    fn label(self) -> &'static str {
        match self {
            Self::Derivation => "the .drv between its add and its build",
            Self::Output => "the output between its build and its read",
        }
    }
}

/// a store that, after each add of `.drv` files and each build, retires its idle connections and
/// deletes what the call produced, recording what the deletes left.
struct Collecting<T> {
    inner: Arc<T>,
    dir: StoreDir,
    /// a path that isn't valid, so every query for it fails.
    missing: StorePath,
    /// each window and whether its path was still valid after the delete.
    survived: Mutex<Vec<(Window, bool)>>,
}

impl<T: StoreTransport + Send + Sync + 'static> Collecting<T> {
    async fn collect(&self, window: Window, paths: &[StorePath]) {
        let mut retiring = tokio::task::JoinSet::new();
        for _ in 0..RETIRING {
            let (inner, missing) = (self.inner.clone(), self.missing.clone());
            retiring.spawn(async move {
                // it fails, which is what retires its connection.
                let _ = inner.query_path_info(std::slice::from_ref(&missing)).await;
            });
        }
        while retiring.join_next().await.is_some() {}
        for path in paths {
            // a live path's delete is refused, in each implementation's own words; what counts is
            // what it left.
            let _ = tokio::process::Command::new("nix-store")
                .arg("--delete")
                .arg(self.dir.display(path))
                .output()
                .await;
        }
        let valid = self.inner.query_valid(paths).await.unwrap_or_default();
        let survived = paths.iter().all(|path| valid.contains(path));
        self.survived
            .lock()
            .expect("no panic holds the record")
            .push((window, survived));
    }
}

impl<T: StoreTransport + Send + Sync + 'static> StoreTransport for Collecting<T> {
    type Hold = T::Hold;

    fn trust(&self) -> impl Future<Output = Result<Trust, TransportError>> + Send {
        self.inner.trust()
    }

    fn open(&self) -> impl Future<Output = Result<(), TransportError>> + Send {
        self.inner.open()
    }

    fn options(
        &self,
    ) -> impl Future<Output = Result<shikumi_transport::ClientOptions, TransportError>> + Send {
        self.inner.options()
    }

    fn local(&self) -> bool {
        self.inner.local()
    }

    fn operations(&self) -> Option<std::num::NonZeroUsize> {
        self.inner.operations()
    }

    fn local_roots(&self) -> Option<shikumi_transport::LocalRoots> {
        self.inner.local_roots()
    }

    async fn add_derivations(
        &self,
        derivations: &[&StoreDerivation],
    ) -> Result<Vec<StorePath>, TransportError> {
        let added = self.inner.add_derivations(derivations).await?;
        self.collect(Window::Derivation, &added).await;
        Ok(added)
    }

    fn add_sources(
        &self,
        sources: Vec<SourceNar>,
    ) -> impl Future<Output = Result<(), TransportError>> + Send {
        self.inner.add_sources(sources)
    }

    async fn build(
        &self,
        targets: &[BuildTarget],
        told: Option<shikumi_transport::Told>,
    ) -> Result<Vec<BTreeMap<OutputName, StorePath>>, TransportError> {
        let built = self.inner.build(targets, told).await?;
        let outputs: Vec<StorePath> = built
            .iter()
            .flat_map(|outputs| outputs.values().cloned())
            .collect();
        self.collect(Window::Output, &outputs).await;
        Ok(built)
    }

    fn check(
        &self,
        targets: &[BuildTarget],
    ) -> impl Future<Output = Result<Vec<bool>, TransportError>> + Send {
        self.inner.check(targets)
    }

    fn hold(
        &self,
        hold: &Self::Hold,
        paths: &[StorePath],
    ) -> impl Future<Output = Result<BTreeSet<StorePath>, TransportError>> + Send {
        self.inner.hold(hold, paths)
    }

    fn query_valid(
        &self,
        paths: &[StorePath],
    ) -> impl Future<Output = Result<BTreeSet<StorePath>, TransportError>> + Send {
        self.inner.query_valid(paths)
    }

    fn query_path_info(
        &self,
        paths: &[StorePath],
    ) -> impl Future<Output = Result<Vec<PathInfo>, TransportError>> + Send {
        self.inner.query_path_info(paths)
    }

    fn read_nar(&self, info: &PathInfo) -> NarReader {
        self.inner.read_nar(info)
    }

    fn add_roots(
        &self,
        roots: &[GcRoot],
    ) -> impl Future<Output = Result<(), TransportError>> + Send {
        self.inner.add_roots(roots)
    }
}

/// one unit writing a file named by the run, so every run builds a `.drv` of its own.
#[derive(Debug)]
struct Written {
    units: Vec<Unit>,
    name: StoreName,
    system: String,
    busybox: StorePath,
}

impl Plan for Written {
    fn units(&self) -> &[Unit] {
        &self.units
    }

    fn action(&self, _: usize, _: &[StorePath]) -> Result<Action, String> {
        let program = Program {
            package: self.busybox.clone(),
            path: "bin/busybox".to_owned(),
        };
        let script = format!(
            "{}/bin/busybox echo {} > $out",
            StoreDir::default().display(&self.busybox),
            self.name
        );
        Ok(Action::new(
            self.name.clone(),
            opt0(),
            Work::Compile,
            Writes::File,
            &self.system,
            program,
        )
        .arg("sh")
        .arg("-c")
        .arg(Template::text(script)))
    }
}

/// builds one unit through the derivation executor while collecting in both windows, through
/// `store`, and checks the build finished and each window's path survived.
pub(crate) async fn run<T: StoreTransport + Send + Sync + 'static>(
    store: Arc<T>,
    context: &Context<'_>,
    report: &mut Report,
) -> Result<(), HarnessError> {
    const CASE: &str = "windows";
    let Context {
        dir,
        system,
        salt,
        tools,
        work_dir,
        ..
    } = *context;
    let missing = dir.parse(&format!(
        "{}/0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-missing-{}",
        dir.as_str(),
        salt.as_str()
    ))?;
    let collecting = Arc::new(Collecting {
        inner: store,
        dir: dir.clone(),
        missing,
        survived: Mutex::new(Vec::new()),
    });
    let work: &Path = &work_dir.join(format!("windows-{}", salt.as_str()));
    let (engine, _) = engine(&collecting, work, Choice::Derivations).await?;
    let name = salt.name("windows")?;
    let plan = Arc::new(Written {
        units: vec![Unit {
            name: name.to_string(),
            inputs: vec![],
        }],
        name,
        system: system.to_owned(),
        busybox: tools.busybox.clone(),
    });
    let built = engine
        .build(
            plan,
            &Arc::new(Trace::start()),
            shikumi_trace::Chain::start(),
        )
        .await;
    report.push(
        CASE,
        "a unit built while each window's path is collected",
        "built",
        match &built {
            Ok(_) => "built".to_owned(),
            Err(error) => error
                .to_string()
                .lines()
                .next()
                .unwrap_or_default()
                .to_owned(),
        },
    );
    drop(built);
    drop(engine);
    let survived = collecting
        .survived
        .lock()
        .expect("no panic holds the record")
        .clone();
    for window in Window::ALL {
        let seen = survived.iter().find(|(seen, _)| *seen == window);
        report.push(
            CASE,
            window.label(),
            "kept",
            match seen {
                Some((_, true)) => "kept",
                Some((_, false)) => "collected",
                None => "not reached",
            },
        );
    }
    Ok(())
}
