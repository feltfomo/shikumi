//! the machine result, the matrix's one contract: what a machine's run showed, written inside the
//! Nix build that ran it and read by `shikumi-platform run`. its schema is tracked at
//! [`SCHEMA_PATH`].

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// where the result's schema is tracked, from the repository's root.
pub(crate) const SCHEMA_PATH: &str = "crates/platforms/schema/result.schema.json";

shikumi_contract::contract_name!(ResultName, "shikumi.platforms.result");
shikumi_contract::contract_version!(
    /// the machine result's version.
    ResultVersion,
    1,
    0
);

/// one machine's run: its install, its run of every check and its runs with a fault planted.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub(crate) struct MachineResult {
    pub(crate) schema: ResultName,
    pub(crate) version: ResultVersion,
    pub(crate) machine: String,
    /// the distribution as the machine's definition names it.
    pub(crate) distribution: String,
    /// the install route, as the machine's definition names it.
    pub(crate) route: String,
    pub(crate) install: Boot,
    pub(crate) run: Boot,
    /// null where the install failed, so nothing ran.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) report: Option<GuestReport>,
    pub(crate) faults: Vec<FaultRun>,
    /// the VM's whole cost on the host, every boot's QEMU summed.
    pub(crate) cost: Cost,
}

/// one boot of the machine, as the host saw it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub(crate) struct Boot {
    /// the guest job's exit, which the guest writes before it powers off. null where the boot
    /// ended without one, as when it timed out.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) job_exit: Option<i32>,
    pub(crate) cost: Cost,
}

/// wall time, and CPU time summed over every core, both in milliseconds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub(crate) struct Cost {
    pub(crate) wall_ms: u64,
    pub(crate) cpu_ms: u64,
}

impl Cost {
    pub(crate) fn add(self, other: Self) -> Self {
        Self {
            wall_ms: self.wall_ms + other.wall_ms,
            cpu_ms: self.cpu_ms + other.cpu_ms,
        }
    }
}

/// what the guest found and ran, written by `shikumi-platform guest`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub(crate) struct GuestReport {
    pub(crate) facts: Facts,
    pub(crate) steps: Vec<Step>,
}

/// what the machine is, read inside it as the user who runs the checks: the distribution, the
/// kernel, the Nix it has, how its daemon serves a connection, whether unprivileged user namespaces
/// and the owned sandbox work, and the security modules the kernel runs. the daemon's mode and the
/// security modes are read again as root, since a user can't see what they rest on.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub(crate) struct Facts {
    /// `PRETTY_NAME` from os-release.
    pub(crate) distribution: String,
    /// `VERSION_ID` from os-release, null where it has none, as Arch has.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) version: Option<String>,
    pub(crate) kernel: String,
    pub(crate) nix: Answer,
    pub(crate) daemon: Daemon,
    pub(crate) user_namespaces: Observed,
    /// each security module the kernel runs, in its order, with its mode where it has one.
    pub(crate) security: Vec<SecurityModule>,
    pub(crate) sandbox: Observed,
    /// `systemctl --version`'s first line.
    pub(crate) systemd: String,
    /// the file systemd loaded the daemon's service from, null where there's no daemon unit.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) daemon_unit: Option<String>,
    /// the filesystems the root, the store and the user's home are on, in that order.
    pub(crate) filesystems: Vec<Filesystem>,
    /// the cores the guest's checks may use.
    pub(crate) cores: u32,
}

/// what a program said its version is, or why it couldn't be asked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub(crate) enum Answer {
    /// its version's line, such as `nix --version`'s first.
    Version(String),
    Error(String),
}

/// a yes or no the machine gave, and what it said.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub(crate) struct Observed {
    pub(crate) works: bool,
    pub(crate) detail: String,
}

/// how the daemon serves a connection, and the processes that showed it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub(crate) struct Daemon {
    pub(crate) mode: DaemonMode,
    /// the socket's listener and the process that served the probe's connection, as
    /// `<pid> <ppid> <cmdline>`, the listener first.
    pub(crate) evidence: Vec<String>,
}

shikumi_contract::closed_set! {
    /// how a daemon serves each connection.
    DaemonMode {
        /// a process that's started for the connection, by systemd or by an exec.
        Process = "process-per-connection": "a process is started for each connection",
        Fork = "fork-per-connection": "the listening daemon forks itself for each connection",
        /// no process here served it, or none in a form this reading knows.
        Other = "other": "the connection was served in a form the probe doesn't know",
        None = "none": "there's no daemon socket",
    }
}

/// a path and the mount it's on, null where no mount holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub(crate) struct Filesystem {
    pub(crate) path: String,
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) mount: Option<Mount>,
}

/// a mount: its mount point, its device and type, and whether it's read-only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub(crate) struct Mount {
    pub(crate) point: String,
    pub(crate) device: String,
    pub(crate) kind: String,
    pub(crate) read_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub(crate) struct SecurityModule {
    pub(crate) name: String,
    /// `enforcing` or `permissive` for SELinux, AppArmor's restriction on unprivileged user
    /// namespaces, and null for a module with no mode to read.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) mode: Option<String>,
}

shikumi_contract::closed_set! {
    /// what a machine checks, one step each.
    Check {
        ConformanceCli = "conformance-cli": "the conformance harness through the Nix CLI",
        ConformanceSocket = "conformance-socket": "the conformance harness on the daemon's socket",
        ConformanceSsh = "conformance-ssh": "the conformance harness over ssh-ng",
        SandboxEscape = "sandbox-escape": "the owned sandbox's escape tests, their leaky controls among them",
        SandboxFallback = "sandbox-fallback": "a build where the owned sandbox can't start falls back to derivations, saying so once",
        Registry = "registry": "the registry checks that run without builds",
        NoOp = "no-op": "a no-op build takes its guards, and a moved worktree or a deleted output takes the full path",
    }
}

/// what runs a check in the guest, which [`Check::kind`] gives each check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// the conformance harness on the transport it names, as its `--transport` takes it.
    Conformance(&'static str),
    Escape,
    Fallback,
    Registry,
    NoOp,
}

impl Check {
    pub(crate) const fn kind(self) -> Kind {
        match self {
            Self::ConformanceCli => Kind::Conformance("cli"),
            Self::ConformanceSocket => Kind::Conformance("socket"),
            Self::ConformanceSsh => Kind::Conformance("ssh"),
            Self::SandboxEscape => Kind::Escape,
            Self::SandboxFallback => Kind::Fallback,
            Self::Registry => Kind::Registry,
            Self::NoOp => Kind::NoOp,
        }
    }

    /// the fault a fault boot plants in the check.
    pub(crate) const fn fault(self) -> &'static str {
        match self.kind() {
            Kind::Conformance(_) => {
                "`--perturb no-inputs --cases-only`: one derivation case's computed values drift, and the run stops after the derivation cases"
            }
            Kind::Escape => "the attacks lose the busybox each one runs",
            Kind::Fallback => {
                "user namespaces are turned off, and the build's line saying it fell back is taken out"
            }
            Kind::Registry => "one tracked reference gains a line",
            Kind::NoOp => "the deleted output is left in place",
        }
    }
}

shikumi_contract::closed_set! {
    /// how a step ended.
    Outcome {
        Pass = "pass": "the check held",
        Fail = "fail": "the check didn't hold",
        /// the machine lacks what the check needs, such as a daemon's socket.
        Skipped = "skipped": "the check doesn't apply to this machine",
    }
}

/// one check's run in the guest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub(crate) struct Step {
    pub(crate) check: Check,
    pub(crate) outcome: Outcome,
    /// what held, or what didn't and why, in a line.
    pub(crate) message: String,
    /// the guest's cost while the step ran. its CPU is every core's busy time, the daemon's
    /// builds included.
    pub(crate) cost: Cost,
    /// the files the step's output and stderr went to, in the result's `run` directory.
    pub(crate) output: Vec<String>,
    /// how the case a fault is planted in went, for a check that reports case by case, as the
    /// conformance harness does. null for a check with one outcome.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) planted: Option<Planted>,
}

impl Step {
    pub(crate) fn pass(check: Check, message: String, cost: Cost, output: Vec<String>) -> Self {
        Self {
            check,
            outcome: Outcome::Pass,
            message,
            cost,
            output,
            planted: None,
        }
    }

    /// a failed step, its message the check's meaning and then `detail`.
    pub(crate) fn fail(check: Check, detail: &str, cost: Cost, output: Vec<String>) -> Self {
        Self {
            check,
            outcome: Outcome::Fail,
            message: format!("{}: {detail}", check.meaning()),
            cost,
            output,
            planted: None,
        }
    }

    pub(crate) fn skipped(check: Check, why: String) -> Self {
        Self {
            check,
            outcome: Outcome::Skipped,
            message: why,
            cost: Cost::default(),
            output: Vec::new(),
            planted: None,
        }
    }
}

/// one case of a check that reports case by case: its name, and whether every row of it passed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub(crate) struct Planted {
    pub(crate) case: String,
    pub(crate) outcome: Outcome,
}

/// a run from the installed disk with one fault planted in one check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub(crate) struct FaultRun {
    pub(crate) check: Check,
    /// null where the check doesn't apply here, so no boot planted its fault.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) boot: Option<Boot>,
    /// the faulted check's step. null where the boot wrote no report.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) step: Option<Step>,
}

impl FaultRun {
    /// whether the planted fault failed its check, as it has to.
    pub(crate) fn caught(&self) -> bool {
        self.step
            .as_ref()
            .is_some_and(|step| step.outcome == Outcome::Fail)
    }
}

/// the result's schema.
pub(crate) fn schema() -> schemars::Schema {
    schemars::schema_for!(MachineResult)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tracked_schema_is_the_result_s() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(SCHEMA_PATH);
        let tracked = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));
        assert!(
            tracked == shikumi_contract::render_json(&schema()),
            "{SCHEMA_PATH} is stale; run `shikumi-platform schema --write .` from the repository's root"
        );
    }

    // a result names its contract, and one under another name or version is refused.
    #[test]
    fn a_result_under_another_name_or_version_is_refused() {
        let cost = Cost {
            wall_ms: 1,
            cpu_ms: 2,
        };
        let boot = Boot {
            job_exit: Some(0),
            cost,
        };
        let result = MachineResult {
            schema: ResultName,
            version: ResultVersion,
            machine: "m".into(),
            distribution: "d".into(),
            route: "r".into(),
            install: boot,
            run: boot,
            report: None,
            faults: Vec::new(),
            cost,
        };
        let text = serde_json::to_string(&result).unwrap();
        assert!(serde_json::from_str::<MachineResult>(&text).is_ok());
        let renamed = text.replace("shikumi.platforms.result", "shikumi.other");
        assert!(serde_json::from_str::<MachineResult>(&renamed).is_err());
        let bumped = text.replace("\"major\":1", "\"major\":2");
        assert!(serde_json::from_str::<MachineResult>(&bumped).is_err());
    }

    #[test]
    fn a_fault_counts_as_caught_only_when_its_check_failed() {
        let boot = Boot {
            job_exit: Some(1),
            cost: Cost::default(),
        };
        let step = |outcome| Step {
            check: Check::Registry,
            outcome,
            message: String::new(),
            cost: Cost::default(),
            output: Vec::new(),
            planted: None,
        };
        let run = |step| FaultRun {
            check: Check::Registry,
            boot: Some(boot),
            step,
        };
        assert!(run(Some(step(Outcome::Fail))).caught());
        assert!(!run(Some(step(Outcome::Pass))).caught());
        assert!(!run(Some(step(Outcome::Skipped))).caught());
        assert!(!run(None).caught());
    }
}
