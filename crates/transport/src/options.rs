//! what a build tells the daemon beside its cores. the worker protocol's `SetOptions` carries twelve
//! fixed fields that every implementation applies on every call, trusted or not (CppNix 2.35.3
//! `ClientSettings::apply` in `src/libstore/daemon.cc`, Lix 2.95.4 and 2.96.0
//! `lix/libstore/daemon.cc`), and nothing reads the daemon's own values back. so a client that
//! tells a build its cores sets every field, and Shikumi sets each one to what the client's Nix
//! configuration says, read through the host's `nix`, as Nix's own client does (CppNix
//! `RemoteStore::setOptions`, `src/libstore/remote-store.cc`). [`SetOptions`] is the one definition
//! of the fields, which the wire encoding and the tests read.

use std::num::NonZeroU32;

use serde_json::Value;

use crate::TransportError;

/// the settings the client's Nix configuration gives the fields that are configuration, by the
/// names `nix config show` reports them under.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ClientOptions {
    pub keep_failed: bool,
    pub keep_going: bool,
    pub fallback: bool,
    pub max_silent_time: u64,
    pub substitute: bool,
}

/// the command that reads them, the user's configuration and `NIX_CONFIG` included, as any Nix
/// command run by this user sees them.
const SHOW: [&str; 5] = [
    "--extra-experimental-features",
    "nix-command",
    "config",
    "show",
    "--json",
];

impl ClientOptions {
    /// reads the client's configuration through the host's `nix`. a configuration that can't be
    /// read is an error naming the command and what it said, never a default in its place.
    pub async fn read() -> Result<Self, TransportError> {
        let args: Vec<String> = SHOW.iter().map(|arg| (*arg).to_owned()).collect();
        let stdout = crate::cli::process::run("nix", &args, None).await?;
        Self::parse(&String::from_utf8_lossy(&stdout))
    }

    /// the options from `nix config show --json`'s output, where each setting is an object with
    /// its `value`.
    pub fn parse(json: &str) -> Result<Self, TransportError> {
        let command = format!("nix {}", SHOW.join(" "));
        let fail = |detail: String| TransportError::Output {
            command: command.clone(),
            detail,
        };
        let settings: Value =
            serde_json::from_str(json).map_err(|e| fail(format!("not JSON: {e}")))?;
        let value = |name: &str| {
            settings
                .get(name)
                .and_then(|setting| setting.get("value"))
                .ok_or_else(|| fail(format!("no value for `{name}`")))
        };
        let flag = |name: &str| {
            value(name)?
                .as_bool()
                .ok_or_else(|| fail(format!("`{name}` isn't true or false")))
        };
        Ok(Self {
            keep_failed: flag("keep-failed")?,
            keep_going: flag("keep-going")?,
            fallback: flag("fallback")?,
            max_silent_time: value("max-silent-time")?
                .as_u64()
                .ok_or_else(|| fail("`max-silent-time` isn't a count of seconds".to_owned()))?,
            substitute: flag("substitute")?,
        })
    }
}

/// what a build is told: its cores, beside the client's options.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Told {
    pub cores: NonZeroU32,
    pub options: ClientOptions,
}

/// `lvlError`: plain log lines stay off the wire. a build's own output comes as activity results,
/// which no verbosity filters, and as `verboseBuild` it says a build's output is wanted. neither
/// is configuration: Nix's client sends its invocation's log level.
const ERROR: u64 = 0;

/// the `SetOptions` request, field by field in the order every implementation reads them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SetOptions {
    pub(crate) keep_failed: bool,
    pub(crate) keep_going: bool,
    pub(crate) try_fallback: bool,
    pub(crate) verbosity: u64,
    pub(crate) max_build_jobs: u64,
    pub(crate) max_silent_time: u64,
    /// obsolete; every implementation reads and ignores it, and Nix's client sends true.
    pub(crate) use_build_hook: bool,
    pub(crate) verbose_build: u64,
    /// obsolete, sent as 0.
    pub(crate) log_type: u64,
    /// obsolete, sent as 0.
    pub(crate) print_build_trace: u64,
    pub(crate) build_cores: u32,
    pub(crate) use_substitutes: bool,
}

impl SetOptions {
    /// what a request building `jobs` targets at once with `told` sends.
    pub(crate) fn of(told: Told, jobs: u64) -> Self {
        let Told { cores, options } = told;
        let ClientOptions {
            keep_failed,
            keep_going,
            fallback,
            max_silent_time,
            substitute,
        } = options;
        Self {
            keep_failed,
            keep_going,
            try_fallback: fallback,
            verbosity: ERROR,
            max_build_jobs: jobs,
            max_silent_time,
            use_build_hook: true,
            verbose_build: ERROR,
            log_type: 0,
            print_build_trace: 0,
            build_cores: cores.get(),
            use_substitutes: substitute,
        }
    }

    /// the fields as the wire carries them, in order, followed by an empty overrides map: every
    /// setting the map could carry stays the daemon's.
    pub(crate) fn words(&self) -> [u64; 13] {
        let Self {
            keep_failed,
            keep_going,
            try_fallback,
            verbosity,
            max_build_jobs,
            max_silent_time,
            use_build_hook,
            verbose_build,
            log_type,
            print_build_trace,
            build_cores,
            use_substitutes,
        } = *self;
        [
            u64::from(keep_failed),
            u64::from(keep_going),
            u64::from(try_fallback),
            verbosity,
            max_build_jobs,
            max_silent_time,
            u64::from(use_build_hook),
            verbose_build,
            log_type,
            print_build_trace,
            u64::from(build_cores),
            u64::from(use_substitutes),
            0,
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // each implementation prints every setting as an object with its value; one that's missing
    // or of another type is the reader's error, never a default.
    #[test]
    fn options_come_from_the_configuration_or_not_at_all() {
        let json = r#"{"keep-failed":{"value":true},"keep-going":{"value":false},
            "fallback":{"value":true},"max-silent-time":{"value":4321},
            "substitute":{"value":false},"cores":{"value":0}}"#;
        assert_eq!(
            ClientOptions::parse(json).unwrap(),
            ClientOptions {
                keep_failed: true,
                keep_going: false,
                fallback: true,
                max_silent_time: 4321,
                substitute: false,
            }
        );
        for broken in [
            "",
            r#"{"keep-failed":{"value":true}}"#,
            &json.replace("4321", "\"forever\""),
        ] {
            let error = ClientOptions::parse(broken).unwrap_err().to_string();
            assert!(
                error.contains("nix --extra-experimental-features nix-command config show --json"),
                "{error}"
            );
        }
    }
}
