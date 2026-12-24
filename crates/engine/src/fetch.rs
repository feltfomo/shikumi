//! a fixed-output fetch run in the owned sandbox, in the caller's network, and held to the hash its
//! derivation declares. it gives the bytes a daemon's build of the same derivation would, and asks
//! no daemon.

use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use shikumi_action::builder;
use shikumi_derivation::{FixedHash, Ingestion, Sha256, StoreDerivation, StoreDir, StorePath};
use shikumi_parallel::blocking;
use shikumi_sandbox::{Bind, Entries, Entry, Exit, Sandbox, SandboxError, Slot, Spec};

/// where a fetch's program writes, in the sandbox. its output can't be at its store path, since the
/// slot binds only directories there and a download is a file. no fetch's bytes can depend on the
/// difference, because the declared hash holds them.
const FETCHED: &str = "/fetched";

/// how names resolve in a fetch: its hosts file, then DNS. a name service the machine adds, such as
/// systemd's, answers over a socket the sandbox doesn't show.
const NAME_SERVICES: &str = "hosts: files dns\nservices: files\n";

/// where the machine's name resolution is configured, the one input it reaches a fetch through, so
/// a test can name files of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolver {
    resolv_conf: PathBuf,
    hosts: PathBuf,
}

impl Resolver {
    /// the machine this process runs on.
    pub fn host() -> Self {
        Self::at("/etc/resolv.conf", "/etc/hosts")
    }

    pub fn at(resolv_conf: impl Into<PathBuf>, hosts: impl Into<PathBuf>) -> Self {
        Self {
            resolv_conf: resolv_conf.into(),
            hosts: hosts.into(),
        }
    }

    /// a fetch's files under `/etc`, the builder's own with the machine's resolver in place of the
    /// builder's hosts. a file the machine doesn't have is left out.
    fn files(&self) -> Result<Vec<(PathBuf, Vec<u8>)>, FetchError> {
        let mut files: Vec<(PathBuf, Vec<u8>)> = builder::files()
            .into_iter()
            .map(|(target, contents)| (PathBuf::from(target), contents.into_bytes()))
            .collect();
        files.push((
            PathBuf::from("/etc/nsswitch.conf"),
            NAME_SERVICES.as_bytes().to_vec(),
        ));
        for (target, source) in [
            ("/etc/resolv.conf", &self.resolv_conf),
            ("/etc/hosts", &self.hosts),
        ] {
            let contents = match std::fs::read(source) {
                Ok(contents) => contents,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(FetchError::io(source)(error)),
            };
            files.retain(|(at, _)| at != Path::new(target));
            files.push((PathBuf::from(target), contents));
        }
        Ok(files)
    }
}

#[derive(Debug)]
pub enum FetchError {
    /// the derivation declares no hash, so nothing could vouch for what it fetched.
    Undeclared(StorePath),
    Sandbox(SandboxError),
    Io {
        path: PathBuf,
        source: io::Error,
    },
    /// what it fetches is larger than the bytes it was given to hold it.
    TooLarge {
        name: String,
        bytes: u64,
    },
    /// the program failed, with the end of what it printed.
    Failed {
        /// where it fetches from, or its name where its arguments name no URL.
        from: String,
        exit: Exit,
        log: String,
    },
    /// what came isn't what the derivation declares.
    Mismatch {
        from: String,
        declared: Sha256,
        got: Sha256,
    },
}

impl FetchError {
    fn io(path: &Path) -> impl FnOnce(io::Error) -> Self + '_ {
        move |source| Self::Io {
            path: path.to_owned(),
            source,
        }
    }
}

impl fmt::Display for FetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Undeclared(drv) => write!(f, "{drv} declares no hash for what it fetches"),
            Self::Sandbox(error) => error.fmt(f),
            Self::Io { path, source } => write!(f, "{}: {source}", path.display()),
            Self::TooLarge { name, bytes } => {
                write!(f, "{name} is larger than the {bytes} bytes kept for it")
            }
            Self::Failed { from, exit, log } => {
                write!(f, "fetching {from} failed with {exit}: {}", log.trim_end())
            }
            Self::Mismatch {
                from,
                declared,
                got,
            } => write!(
                f,
                "fetching {from} gave {}, and {} is declared",
                got.to_sri(),
                declared.to_sri()
            ),
        }
    }
}

impl std::error::Error for FetchError {}

/// runs `drv`'s program with the network, and returns where what it fetched is: in `into`, an empty
/// directory of the caller's, under the output's base name. a fetch whose bytes don't give the
/// declared hash leaves nothing there. `closure` is every path the program may read, each with
/// where it is on this machine. one that writes past `bytes`, where there's a limit, is stopped.
pub async fn fetch(
    sandbox: &Sandbox,
    dir: &StoreDir,
    drv: &StoreDerivation,
    closure: Vec<(StorePath, PathBuf)>,
    resolver: &Resolver,
    into: &Path,
    bytes: Option<u64>,
) -> Result<PathBuf, FetchError> {
    let declared = *drv
        .fixed()
        .ok_or_else(|| FetchError::Undeclared(drv.path().clone()))?;
    let output = drv
        .output(shikumi_action::OUTPUT)
        .expect("a fixed-output derivation has its one output");
    let shown = format!("{FETCHED}/{}", output.base_name());
    let files = blocking({
        let resolver = resolver.clone();
        move || resolver.files()
    })
    .await?;
    let mut slot = sandbox.fetching_slot(crate::owned::view(dir.as_str()));
    let ran = slot
        .run(
            Spec {
                file_bytes: bytes,
                ..spec(dir, drv, closure, files, &shown, into)
            },
            None,
        )
        .await;
    // the slot's processes are gone before anything reads what they wrote.
    blocking(move || Slot::end_all([slot])).await;
    let ran = ran.map_err(FetchError::Sandbox)?;
    let (at, from) = (into.join(output.base_name()), fetched_from(drv));
    if !ran.exit.success() {
        let written = std::fs::symlink_metadata(&at).map_or(0, |metadata| metadata.len());
        if let Some(bytes) = bytes.filter(|&bytes| written >= bytes) {
            return Err(FetchError::TooLarge { name: from, bytes });
        }
        return Err(FetchError::Failed {
            from,
            exit: ran.exit,
            log: String::from_utf8_lossy(&ran.log).into_owned(),
        });
    }
    blocking(move || {
        let got = hash(&at, declared.ingestion).map_err(FetchError::io(&at))?;
        if got == declared.sha256 {
            return Ok(at);
        }
        shikumi_tree::remove_tree(&at).map_err(FetchError::io(&at))?;
        Err(FetchError::Mismatch {
            from,
            declared: declared.sha256,
            got,
        })
    })
    .await
}

/// the URL among `drv`'s arguments, which says more than its name does of what failed.
fn fetched_from(drv: &StoreDerivation) -> String {
    drv.args()
        .iter()
        .find(|arg| arg.contains("://"))
        .cloned()
        .unwrap_or_else(|| drv.name().to_string())
}

/// the run of `drv`'s program, which reads `closure` in its store and writes at `shown`, in `into`.
fn spec(
    dir: &StoreDir,
    drv: &StoreDerivation,
    closure: Vec<(StorePath, PathBuf)>,
    files: Vec<(PathBuf, Vec<u8>)>,
    shown: &str,
    into: &Path,
) -> Spec {
    let placeholder = shikumi_action::output().placeholder();
    let placed = |text: &str| OsString::from(text.replace(&placeholder, shown));
    let mut env = drv.env().clone();
    env.insert(shikumi_action::OUTPUT.to_owned(), shown.to_owned());
    // the owned sandbox is Shikumi's own, so nothing has to say what the program could see of it.
    let (program, args) = shikumi_action::unit_program(drv);
    let program = PathBuf::from(program);
    let mut binds = crate::owned::devices();
    binds.push(Bind {
        source: into.to_owned(),
        target: PathBuf::from(FETCHED),
        writable: true,
    });
    Spec {
        arg0: program
            .file_name()
            .map_or_else(|| program.clone().into_os_string(), OsString::from),
        program,
        args: args.iter().map(|arg| placed(arg)).collect(),
        // a download uses no cores to speak of.
        env: builder::environment(dir, env, 1)
            .into_iter()
            .map(|(name, value)| (OsString::from(name), placed(&value)))
            .collect(),
        binds,
        entries: Some(Entries {
            after: 0,
            removed: Vec::new(),
            added: closure
                .into_iter()
                .map(|(path, source)| Entry {
                    name: OsString::from(path.base_name()),
                    source,
                })
                .collect(),
        }),
        output: None,
        sorted: Vec::new(),
        files,
        dirs: vec![PathBuf::from(builder::BUILD_DIR)],
        cwd: PathBuf::from(builder::BUILD_DIR),
        hostname: builder::HOSTNAME.to_owned(),
        uid: builder::UID,
        gid: builder::GID,
        file_bytes: None,
    }
}

/// whether what's at `at` is what `declared` says a fetch gives.
pub(crate) fn gives(at: &Path, declared: &FixedHash) -> io::Result<bool> {
    match hash(at, declared.ingestion) {
        Ok(got) => Ok(got == declared.sha256),
        Err(error) if error.kind() == io::ErrorKind::InvalidData => Ok(false),
        Err(error) => Err(error),
    }
}

/// the hash of what's at `at`, as a derivation declares it.
fn hash(at: &Path, ingestion: Ingestion) -> io::Result<Sha256> {
    ingestion.hash(at)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "a flat fetch has to be a file that isn't executable",
        )
    })
}
