//! what the Rust builder program and the backend that writes its command lines share.
//!
//! the builder is an input of every Rust unit's action, so its bytes are part of every unit's
//! identity: it depends on nothing of Shikumi's but this file, and changes only when what it does
//! changes.

mod command;
mod directive;
mod node;
mod reads;
mod rlib;
mod session;

pub use command::{Command, Compile, Kind, Rpath, RunBuildScript, SEPARATOR, SOURCE, Stage};
pub use directive::{Directive, DirectiveError, LinkTarget, Parsed, parse, read, render};
pub use node::Node;
pub use reads::{
    SOURCE_READS, normalize, read_source_reads, relative, relative_within, source_reads,
};
pub use rlib::{RlibError, canonicalize, canonicalize_file};
pub use session::{
    READS, SessionName, env_reads, newest_finished, place_output, record_env_reads, unsuited,
};

/// when set, the builder stands in for the rustc it names: it runs that rustc with the same
/// arguments and without RUSTC_BOOTSTRAP. a planning cargo that needs RUSTC_BOOTSTRAP for its own
/// unstable flags runs its rustc probes through it, so they report the cfg a stable build sees
/// rather than the unstable names a bootstrapped rustc adds.
pub const AS_RUSTC: &str = "SHIKUMI_RUST_BUILDER_RUSTC";

/// where rustc works: inside the session for a full compile with one, and in the run's working
/// directory for a compile that stops at its metadata, which goes with the run under either
/// executor. rustc stopped part way leaves whatever temporaries it had open, its metadata's and its
/// link's among them (`encode_and_write_metadata` in compiler/rustc_metadata/src/fs.rs and
/// `link_binary` in compiler/rustc_codegen_ssa/src/back/link.rs, at 1.99.0 and 1.100.0), so nothing
/// of it may reach an output; docs/architecture/rust-incremental.md, "A stopped compile", says
/// who removes it.
pub const RUSTC_WORK: &str = ".rustc-work";

/// the variable whose presence starts a full compile with a session as a run that places what an
/// earlier run's rustc finished in the session's work, and starts no rustc; when it's set is
/// docs/architecture/memory-root.md, "A filesystem that fills".
pub const PLACE: &str = "SHIKUMI_RUST_BUILDER_PLACE";

/// the whole line the builder writes, on its own, once a full compile's `.rmeta` is in its output.
pub const RELEASED: &str = "shikumi-rust-builder: metadata released";

/// what starts the line the builder writes as a run of its tool ends, rustc for a compile and the
/// script for a build script's run, followed by the tool's start and exit as two decimal readings
/// of the monotonic clock in nanoseconds, separated by spaces: the clock every process on the
/// machine shares, which the engine's trace reads too. after them come the builder's own steps
/// around the tool, each `name=<end>` on the same clock, which a measurement reads and the trace
/// doesn't, for a run that released a fused pair's metadata, `[`RELEASE`]=<read>:<released>`, and
/// for a tool that exited with success, [`FINISHED`] alone.
pub const TOOL_RAN: &str = "shikumi-rust-builder: tool ran";

/// the word a [`TOOL_RAN`] line ends with when its tool exited with success.
pub const FINISHED: &str = "finished";

/// the name a [`TOOL_RAN`] line gives the stretch from the builder's read of rustc's notice that
/// a fused pair's metadata is written to its [`RELEASED`] line.
pub const RELEASE: &str = "release";

/// the monotonic clock's reading in nanoseconds, as [`TOOL_RAN`] carries it.
pub fn monotonic_ns() -> u64 {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime writes one timespec into the pointer, which points at a live local,
    // and CLOCK_MONOTONIC exists on every platform the builder runs on.
    let status = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    debug_assert_eq!(status, 0, "CLOCK_MONOTONIC is always readable");
    u64::try_from(now.tv_sec).unwrap_or(0) * 1_000_000_000 + u64::try_from(now.tv_nsec).unwrap_or(0)
}

/// declares [`BuilderStep`] once: the enum, [`BuilderStep::ALL`] and [`BuilderStep::name`].
macro_rules! builder_steps {
    ($($(#[doc = $doc:literal])* $step:ident = $name:literal,)*) => {
        /// a step of the builder's own work around rustc, by the name its [`TOOL_RAN`] line gives
        /// it, in the order a compile takes them.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum BuilderStep {
            $($(#[doc = $doc])* $step,)*
        }

        impl BuilderStep {
            pub const ALL: &'static [BuilderStep] = &[$(BuilderStep::$step,)*];

            pub const fn name(self) -> &'static str {
                match self {
                    $(Self::$step => $name,)*
                }
            }
        }
    };
}

builder_steps! {
    /// from the builder's exec to its compile.
    Start = "start",
    WorkDirs = "work-dirs",
    SourceLink = "source-link",
    Reach = "reach",
    LibraryLinks = "library-links",
    Command = "command",
    Token = "token",
    MoveOutputs = "move-outputs",
    Reads = "reads",
    WorkRemoval = "work-removal",
    EnvReads = "env-reads",
    NamedLink = "named-link",
}

/// a [`TOOL_RAN`] line read back: the tool's start and exit, and when each of the builder's steps
/// ended, in the order it took them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolLine {
    pub start_ns: u64,
    pub end_ns: u64,
    pub steps: Vec<(BuilderStep, u64)>,
    /// from the read of rustc's metadata notice to the [`RELEASED`] line, for a run that released.
    pub release: Option<(u64, u64)>,
    /// whether the tool exited with success.
    pub finished: bool,
}

/// the line `line` says, if it's a [`TOOL_RAN`] line as the builder writes it as its tool's run
/// ends.
pub fn tool_ran(line: &str) -> Option<ToolLine> {
    let mut readings = line.strip_prefix(TOOL_RAN)?.split_ascii_whitespace();
    let (start_ns, end_ns) = (
        readings.next()?.parse().ok()?,
        readings.next()?.parse().ok()?,
    );
    let (mut steps, mut release, mut finished) = (Vec::new(), None, false);
    for reading in readings {
        if reading == FINISHED {
            finished = true;
            continue;
        }
        let (name, at) = reading.split_once('=')?;
        if name == RELEASE {
            let (read, released) = at.split_once(':')?;
            release = Some((read.parse().ok()?, released.parse().ok()?));
            continue;
        }
        let step = BuilderStep::ALL.iter().find(|step| step.name() == name)?;
        steps.push((*step, at.parse().ok()?));
    }
    Some(ToolLine {
        start_ns,
        end_ns,
        steps,
        release,
        finished,
    })
}

/// stands for a build script run's own output path in what it records. the path is the
/// derivation's output path, which re-addressing replaces with the content-addressed one, and an
/// output can't name its own path anyway; a reader puts back the path it found the output at.
pub const OUT_TOKEN: &str = "@shikumi-build-script-out@";

/// the file a build script run's output records its directives in, one per line.
pub const DIRECTIVES: &str = "directives";

/// the directory under a build script run's output that the script sees as `OUT_DIR`.
pub const OUT_DIR: &str = "out";

/// the directives a build script run at `run` recorded, with its path put back.
pub fn recorded(run: &std::path::Path) -> Result<Vec<Directive>, String> {
    recorded_from(run, run)
}

/// [`recorded`] for a run whose output is at `on_disk` for now, such as one an engine has yet to
/// add to the store, with `run`, its path in the store, put back.
pub fn recorded_from(
    on_disk: &std::path::Path,
    run: &std::path::Path,
) -> Result<Vec<Directive>, String> {
    let file = on_disk.join(DIRECTIVES);
    let text = std::fs::read_to_string(&file).map_err(|e| format!("{}: {e}", file.display()))?;
    let path = run.to_str().ok_or("a store path that isn't UTF-8")?;
    read(&text, path).map_err(|e| e.to_string())
}

/// what a compile's environment gains from its package's build script run at `run`: `OUT_DIR`, and
/// each variable the script set for rustc. the builder gives a compile these, and the backend
/// checks a session's recorded reads against them, so the two can't differ.
pub fn compile_env(run: &std::path::Path, directives: &[Directive]) -> Vec<(String, String)> {
    let mut env = vec![(
        "OUT_DIR".to_owned(),
        run.join(OUT_DIR).to_string_lossy().into_owned(),
    )];
    for directive in directives {
        if let Directive::Env(name, value) = directive {
            env.push((name.clone(), value.clone()));
        }
    }
    env
}

/// a name as Cargo puts it in an environment variable's: upper case, `-` as `_`.
pub fn envify(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c == '-' {
                '_'
            } else {
                c.to_ascii_uppercase()
            }
        })
        .collect()
}

/// the value of the last `"field":"..."` string in one line of JSON, unescaped. rustc writes each
/// diagnostic as one line whose children carry `"rendered":null` before the message's own, which
/// comes last; the builder reads only that and the artifact notices, so a JSON parser would be a
/// dependency every unit's identity carries for two fields.
pub fn last_string(line: &str, field: &str) -> Option<String> {
    let key = format!("\"{field}\":\"");
    let start = line.rfind(&key)? + key.len();
    let mut out = String::new();
    let mut chars = line[start..].chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                'b' => out.push('\u{8}'),
                'f' => out.push('\u{c}'),
                'u' => {
                    let code: String = chars.by_ref().take(4).collect();
                    let unit = u32::from_str_radix(&code, 16).ok()?;
                    // a surrogate pair is two escapes; rustc's output is UTF-8 and escapes only
                    // control characters, so one that isn't a whole character is replaced.
                    out.push(char::from_u32(unit).unwrap_or('\u{fffd}'));
                }
                other => out.push(other),
            },
            c => out.push(c),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_message_s_own_rendering_is_read_not_a_child_s() {
        let line = r#"{"$message_type":"diagnostic","children":[{"rendered":null}],"rendered":"error: a \"b\"\n  --> x\u001b"}"#;
        assert_eq!(
            last_string(line, "rendered").as_deref(),
            Some("error: a \"b\"\n  --> x\u{1b}")
        );
        assert_eq!(
            last_string(r#"{"emit":"metadata"}"#, "emit").as_deref(),
            Some("metadata")
        );
    }

    // the line the builder writes once rustc exits reads back as its two readings, and nothing
    // else reads as one: another line, a line cut short, or one with more after it.
    #[test]
    fn rustc_s_run_reads_back_from_its_line_and_from_nothing_else() {
        let (start, end) = (monotonic_ns(), monotonic_ns());
        assert_eq!(
            tool_ran(&format!("{TOOL_RAN} {start} {end}")),
            Some(ToolLine {
                start_ns: start,
                end_ns: end,
                steps: Vec::new(),
                release: None,
                finished: false,
            })
        );
        // a tool that exited with success says so after its readings.
        assert_eq!(
            tool_ran(&format!(
                "{TOOL_RAN} {start} {end} {RELEASE}=5:9 {FINISHED}"
            ))
            .map(|read| read.finished),
            Some(true)
        );
        // a fused pair's release reads back as its two readings.
        assert_eq!(
            tool_ran(&format!("{TOOL_RAN} {start} {end} {RELEASE}=5:9")).map(|read| read.release),
            Some(Some((5, 9)))
        );
        // every step reads back by its name, whatever the builder took.
        let every: String = BuilderStep::ALL
            .iter()
            .enumerate()
            .map(|(at, step)| format!(" {}={at}", step.name()))
            .collect();
        let read = tool_ran(&format!("{TOOL_RAN} {start} {end}{every}")).unwrap();
        assert_eq!(
            read.steps,
            BuilderStep::ALL
                .iter()
                .enumerate()
                .map(|(at, step)| (*step, at as u64))
                .collect::<Vec<_>>()
        );
        for line in [
            RELEASED.to_owned(),
            format!("{TOOL_RAN} {start}"),
            format!("{TOOL_RAN} {start} {end} 7"),
            format!("{TOOL_RAN} {start} {end} reach="),
            format!("{TOOL_RAN} {start} {end} unknown=7"),
            format!("{TOOL_RAN} start end"),
            "warning: unused".to_owned(),
        ] {
            assert_eq!(tool_ran(&line), None, "{line:?} read as rustc's run");
        }
    }
}
