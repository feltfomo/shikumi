//! what a daemon's Linux sandbox gives a derivation's builder, so the owned sandbox can give a
//! program exactly the same: its environment, working directory, user, group, host name and the
//! files under `/etc`. the values are read from CppNix 2.35.3 (`DerivationBuilderImpl::initEnv`
//! and the chroot setup in `src/libstore/unix/build/derivation-builder.cc` and
//! `linux/build/linux-derivation-builder.cc`), which Determinate Nix 3.24.2 shares, and from Lix
//! 2.95.4 and 2.96.0 (`initEnv` and `initTmpDir` in `lix/libstore/build/local-derivation-goal.cc`),
//! for a build user with one uid, with the default `sandbox-build-dir`. the conformance checks
//! compare what a program sees under both executors on every implementation.
//!
//! two things differ. a daemon's builder has no supplementary groups, while a program in the owned
//! sandbox keeps its caller's, seen mapped or as `nogroup`: writing a group map unprivileged needs
//! `setgroups` denied first (user_namespaces(7)), so nothing in the sandbox can drop them. and a
//! program in the owned sandbox is told the engine's jobserver in `CARGO_MAKEFLAGS`, which a
//! daemon's builder isn't; it decides how many threads a program runs, never what it writes.

use std::collections::BTreeMap;

use shikumi_derivation::StoreDir;

/// the builder's working directory and temporary directory.
pub const BUILD_DIR: &str = "/build";
/// the user and group a builder runs as inside its user namespace.
pub const UID: u32 = 1000;
pub const GID: u32 = 100;
pub const HOSTNAME: &str = "localhost";

/// the one build time every program a unit runs is told, in seconds since the Unix epoch:
/// 1980-01-01 00:00:00 UTC, the earliest a ZIP archive can hold. it's the same for every build
/// and every commit, so a program that stamps the date gives the same bytes each time and a unit's
/// environment never moves with the calendar. a daemon gives a builder no such time; Shikumi
/// gives it.
pub const BUILD_TIME: u64 = 315_532_800;

/// the variable that tells a program [`BUILD_TIME`], which C compilers read for `__DATE__` and
/// `__TIME__` (reproducible-builds.org's `SOURCE_DATE_EPOCH` specification).
pub const BUILD_TIME_VARIABLE: &str = "SOURCE_DATE_EPOCH";

/// the variable an action's derivation names its output family in.
pub(crate) const FAMILY: &str = "shikumiFamily";
/// the derivation attribute that keeps the daemon from asking a binary cache for the output.
pub(crate) const ALLOW_SUBSTITUTES: &str = "allowSubstitutes";

/// variables set after the derivation's own, so a derivation can't choose them, with their values.
const FORCED: [(&str, &str); 8] = [
    ("NIX_BUILD_TOP", BUILD_DIR),
    ("TMPDIR", BUILD_DIR),
    ("TEMPDIR", BUILD_DIR),
    ("TMP", BUILD_DIR),
    ("TEMP", BUILD_DIR),
    ("PWD", BUILD_DIR),
    ("NIX_LOG_FD", "2"),
    ("TERM", "xterm-256color"),
];

/// what an action can't set: what every builder gets regardless, and what Shikumi sets in every
/// action's derivation.
pub(crate) fn reserved(name: &str) -> bool {
    [crate::OUTPUT, FAMILY, ALLOW_SUBSTITUTES].contains(&name)
        || FORCED.iter().any(|(forced, _)| *forced == name)
}

/// the builder's environment around the derivation's own variables `derivation`: defaults the
/// derivation may override, then the variables it can't. `NIX_BUILD_CORES` is the daemon's
/// `cores` setting there, which an executor of its own fills with what it lets a unit use; a
/// program whose bytes depend on it isn't reproducible under either.
pub fn environment(
    dir: &StoreDir,
    derivation: BTreeMap<String, String>,
    cores: u32,
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::from([
        ("PATH".to_owned(), "/path-not-set".to_owned()),
        ("HOME".to_owned(), "/homeless-shelter".to_owned()),
        ("NIX_STORE".to_owned(), dir.as_str().to_owned()),
        ("NIX_BUILD_CORES".to_owned(), cores.to_string()),
    ]);
    env.extend(derivation);
    for (name, value) in FORCED {
        env.insert(name.to_owned(), value.to_owned());
    }
    env
}

/// the files a daemon writes into a builder's `/etc`, with their contents.
pub fn files() -> [(&'static str, String); 3] {
    [
        (
            "/etc/passwd",
            format!(
                "root:x:0:0:Nix build user:{BUILD_DIR}:/noshell\nnixbld:x:{UID}:{GID}:Nix build user:{BUILD_DIR}:/noshell\nnobody:x:65534:65534:Nobody:/:/noshell\n"
            ),
        ),
        (
            "/etc/group",
            format!("root:x:0:\nnixbld:!:{GID}:\nnogroup:x:65534:\n"),
        ),
        (
            "/etc/hosts",
            "127.0.0.1 localhost\n::1 localhost\n".to_owned(),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    // every variable a builder can't choose is reserved, so no action can ask the owned sandbox
    // for a value the daemon would overwrite.
    #[test]
    fn every_forced_variable_is_reserved_and_wins_over_the_derivation() {
        let derivation: BTreeMap<String, String> = FORCED
            .iter()
            .map(|(name, _)| ((*name).to_owned(), "chosen".to_owned()))
            .chain([("PATH".to_owned(), "/chosen".to_owned())])
            .collect();
        let env = environment(&StoreDir::default(), derivation, 4);
        for (name, value) in FORCED {
            assert!(reserved(name), "{name} isn't reserved");
            assert_eq!(env[name], value, "{name} took the derivation's value");
        }
        for name in [crate::OUTPUT, FAMILY, ALLOW_SUBSTITUTES] {
            assert!(reserved(name), "{name} isn't reserved");
        }
        assert_eq!(env["PATH"], "/chosen", "a derivation may set its own PATH");
        assert_eq!(env["NIX_BUILD_CORES"], "4");
    }
}
