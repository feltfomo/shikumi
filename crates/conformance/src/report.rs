//! the conformance report, a machine contract: every check a run made, with the value Shikumi
//! computed beside the value the daemon reported. the harness writes it on stdout as JSON, and the
//! gate's VMs and the platform matrix read it through [`Document`]. its schema is tracked at
//! [`SCHEMA_PATH`].

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use shikumi_derivation::StoreDir;

/// where the report's schema is tracked, from the repository's root.
pub const SCHEMA_PATH: &str = "crates/conformance/schema/report.schema.json";

shikumi_contract::contract_name!(ReportName, "shikumi.conformance.report");
shikumi_contract::contract_version!(
    /// the conformance report's version.
    ReportVersion,
    1,
    0
);

/// one run's report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub struct Document {
    schema: ReportName,
    version: ReportVersion,
    /// `nix --version`'s banner for the Nix the run found on the PATH. null where the run stopped
    /// before it asked.
    #[serde(deserialize_with = "Option::deserialize")]
    pub implementation: Option<String>,
    /// the daemon the run talked to, on the socket and `ssh-ng` transports. null on the CLI's.
    #[serde(deserialize_with = "Option::deserialize")]
    pub endpoint: Option<Endpoint>,
    /// every check, in the order the run made them.
    pub checks: Vec<Row>,
    pub counts: Counts,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub struct Endpoint {
    pub address: String,
    /// the version the daemon gave in its handshake.
    pub daemon: String,
    /// the worker protocol's version the two agreed on.
    pub protocol: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub struct Row {
    /// the case the check belongs to, which a planted fault names.
    pub case: String,
    pub check: String,
    pub verdict: Verdict,
    /// Shikumi's value. null for a note, which has nothing to compare.
    #[serde(deserialize_with = "Option::deserialize")]
    pub computed: Option<String>,
    /// what the daemon reported or did.
    pub daemon: String,
}

shikumi_contract::closed_set! {
    /// how a check went.
    Verdict {
        Pass = "pass": "Shikumi's value and the daemon's agreed",
        Fail = "fail": "Shikumi's value and the daemon's differed",
        /// it records an answer Shikumi depends on no particular value of, such as whether the
        /// daemon refuses an operation Shikumi never sends.
        Note = "note": "what the daemon did, with nothing to compare it to, which can't fail",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub struct Counts {
    pub compared: u64,
    pub failed: u64,
    pub notes: u64,
}

impl Document {
    /// how `case` went: failed if any of its rows did, passed if every compared one agreed. none
    /// when no row names it.
    pub fn case(&self, case: &str) -> Option<Verdict> {
        let mut rows = self.checks.iter().filter(|row| row.case == case).peekable();
        rows.peek()?;
        Some(if rows.any(|row| row.verdict == Verdict::Fail) {
            Verdict::Fail
        } else {
            Verdict::Pass
        })
    }
}

/// the report's schema.
pub fn schema() -> schemars::Schema {
    schemars::schema_for!(Document)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Check {
    pub(crate) case: String,
    pub(crate) check: String,
    pub(crate) outcome: Outcome,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Shikumi's value beside the daemon's, which have to agree.
    Compared { computed: String, daemon: String },
    /// what the daemon did, with nothing to compare it to.
    Note(String),
}

impl Check {
    pub(crate) fn passed(&self) -> bool {
        match &self.outcome {
            Outcome::Compared { computed, daemon } => computed == daemon,
            Outcome::Note(_) => true,
        }
    }
}

/// the checks a run makes, as it makes them, and what it found about the Nix it ran against.
#[derive(Debug, Default)]
pub struct Report {
    implementation: Option<String>,
    endpoint: Option<Endpoint>,
    checks: Vec<Check>,
}

impl Report {
    pub fn found(&mut self, banner: impl Into<String>) {
        self.implementation = Some(banner.into());
    }

    pub fn connected(&mut self, endpoint: Endpoint) {
        self.endpoint = Some(endpoint);
    }

    pub fn push(
        &mut self,
        case: impl Into<String>,
        check: impl Into<String>,
        computed: impl Into<String>,
        daemon: impl Into<String>,
    ) {
        self.checks.push(Check {
            case: case.into(),
            check: check.into(),
            outcome: Outcome::Compared {
                computed: computed.into(),
                daemon: daemon.into(),
            },
        });
    }

    pub fn note(
        &mut self,
        case: impl Into<String>,
        check: impl Into<String>,
        daemon: impl Into<String>,
    ) {
        self.checks.push(Check {
            case: case.into(),
            check: check.into(),
            outcome: Outcome::Note(daemon.into()),
        });
    }

    /// a check that a build warned nothing beyond what its case plants. each of `warnings` that
    /// `planted` doesn't claim fails it, word for word. a build's warnings are where a failure it
    /// doesn't fail on lands, such as a session it couldn't keep for want of room, so a case that
    /// reads none of them passes whatever went wrong there.
    pub fn warned(
        &mut self,
        case: impl Into<String>,
        check: impl Into<String>,
        warnings: &[String],
        planted: impl Fn(&str) -> bool,
    ) {
        let unplanted: Vec<&str> = warnings
            .iter()
            .map(String::as_str)
            .filter(|warning| !planted(warning))
            .collect();
        let warned = if unplanted.is_empty() {
            "none".to_owned()
        } else {
            unplanted.join("; ")
        };
        self.push(case, check, "none", warned);
    }

    #[cfg(test)]
    pub(crate) fn checks(&self) -> &[Check] {
        &self.checks
    }

    /// alters every computed value of one case, the way a drifted computation would differ, so a
    /// run can show the harness catches it. returns how many checks it altered, which is zero for a
    /// case the run doesn't have. a note has no computed value to alter.
    pub fn perturb(&mut self, case: &str, dir: &StoreDir) -> usize {
        let mut altered = 0;
        for check in self.checks.iter_mut().filter(|check| check.case == case) {
            if let Outcome::Compared { computed, .. } = &mut check.outcome {
                *computed = perturbed(computed, dir);
                altered += 1;
            }
        }
        altered
    }

    pub fn passed(&self) -> bool {
        self.checks.iter().all(Check::passed)
    }

    pub fn document(&self) -> Document {
        let mut counts = Counts {
            compared: 0,
            failed: 0,
            notes: 0,
        };
        let checks = self
            .checks
            .iter()
            .map(|check| {
                let (verdict, computed, daemon) = match &check.outcome {
                    Outcome::Compared { computed, daemon } => {
                        counts.compared += 1;
                        let verdict = if check.passed() {
                            Verdict::Pass
                        } else {
                            counts.failed += 1;
                            Verdict::Fail
                        };
                        (verdict, Some(computed.clone()), daemon.clone())
                    }
                    Outcome::Note(daemon) => {
                        counts.notes += 1;
                        (Verdict::Note, None, daemon.clone())
                    }
                };
                Row {
                    case: check.case.clone(),
                    check: check.check.clone(),
                    verdict,
                    computed,
                    daemon,
                }
            })
            .collect();
        Document {
            schema: ReportName,
            version: ReportVersion,
            implementation: self.implementation.clone(),
            endpoint: self.endpoint.clone(),
            checks,
            counts,
        }
    }

    /// the report as its contract writes it.
    pub fn render(&self) -> String {
        shikumi_contract::render_json(&self.document())
    }
}

/// a store path gets one digit of its hash part changed, and anything else gets a suffix.
fn perturbed(value: &str, dir: &StoreDir) -> String {
    match dir.parse(value) {
        Ok(path) => {
            let first = if path.hash_part().starts_with('0') {
                '1'
            } else {
                '0'
            };
            format!(
                "{}/{first}{}",
                dir.as_str(),
                &path.base_name()[first.len_utf8()..]
            )
        }
        Err(_) => format!("{value} (perturbed)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_perturbed_case_fails_and_the_others_still_pass() {
        let dir = StoreDir::default();
        let path = "/nix/store/0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-a";
        let mut report = Report::default();
        report.push("one", "path", path, path);
        report.push("two", "hash", "abc", "abc");
        assert!(report.passed());
        assert_eq!(report.perturb("one", &dir), 1);
        assert_eq!(report.perturb("missing", &dir), 0);
        assert!(!report.checks()[0].passed());
        let Outcome::Compared { computed, .. } = &report.checks()[0].outcome else {
            panic!("a pushed check is compared");
        };
        assert!(dir.parse(computed).is_ok());
        assert!(report.checks()[1].passed());
        assert!(!report.passed());
        let document = report.document();
        assert_eq!(document.checks[0].verdict, Verdict::Fail);
        assert_eq!(document.case("one"), Some(Verdict::Fail));
        assert_eq!(document.case("two"), Some(Verdict::Pass));
        assert_eq!(document.case("missing"), None);
    }

    #[test]
    fn a_note_never_fails_and_isnt_perturbed() {
        let mut report = Report::default();
        report.note("probe", "answer", "refused: not privileged");
        assert_eq!(report.perturb("probe", &StoreDir::default()), 0);
        assert!(report.passed());
        let document = report.document();
        assert_eq!(document.checks[0].verdict, Verdict::Note);
        assert_eq!(document.checks[0].computed, None);
        assert_eq!(
            document.counts,
            Counts {
                compared: 0,
                failed: 0,
                notes: 1
            }
        );
    }

    // a case's build that couldn't keep a session for want of room warns and still succeeds,
    // so only its warnings show it. one planted beside the case's own fails the check, naming it,
    // and the case's own pass.
    #[test]
    fn a_build_warning_the_case_didnt_plant_fails_it() {
        let planted = |warning: &str| warning.contains("isn't at");
        let theirs = "unit-a: an executable isn't at its place: Permission denied".to_owned();
        let refused =
            "unit-b: keeping its session: No space left on device (os error 28)".to_owned();
        let mut report = Report::default();
        report.warned(
            "late",
            "warnings from build 0",
            std::slice::from_ref(&theirs),
            planted,
        );
        report.warned(
            "late",
            "warnings from build 1",
            &[theirs, refused.clone()],
            planted,
        );
        report.warned("late", "warnings from the next build", &[], planted);
        let rows = report.document().checks;
        let row = |check: &str| {
            rows.iter()
                .find(|row| row.check == check)
                .unwrap_or_else(|| panic!("no row {check}: {rows:?}"))
        };
        assert_eq!(
            row("warnings from build 0").verdict,
            Verdict::Pass,
            "a case's own warning failed it"
        );
        let refused_row = row("warnings from build 1");
        assert_eq!(
            (refused_row.verdict, refused_row.daemon.as_str()),
            (Verdict::Fail, refused.as_str()),
            "a warning the case didn't plant passed"
        );
        assert_eq!(
            row("warnings from the next build").verdict,
            Verdict::Pass,
            "a build that warned nothing failed"
        );
    }

    #[test]
    fn the_tracked_schema_is_the_report_s() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(SCHEMA_PATH);
        let tracked = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));
        assert!(
            tracked == shikumi_contract::render_json(&schema()),
            "{SCHEMA_PATH} is stale; run `shikumi-conformance schema --write .` from the repository's root"
        );
    }

    // every verdict a report can carry reads back as the same document, so a verdict added
    // without its place in the contract fails here.
    #[test]
    fn every_verdict_reads_back_as_written() {
        let dir = StoreDir::default();
        let mut report = Report::default();
        report.found("nix (Nix) 2.36.1");
        report.connected(Endpoint {
            address: "unix:///nix/var/nix/daemon-socket/socket".into(),
            daemon: "2.36.1".into(),
            protocol: "1.38".into(),
        });
        report.push("agrees", "value", "a", "a");
        report.push("differs", "value", "a", "a");
        report.perturb("differs", &dir);
        report.note("probe", "answer", "refused");
        let document = report.document();
        for verdict in Verdict::ALL {
            assert!(
                document.checks.iter().any(|row| row.verdict == *verdict),
                "no row is {verdict}"
            );
        }
        let read: Document = serde_json::from_str(&report.render()).expect("a report reads back");
        assert_eq!(read, document);
        let renamed = report
            .render()
            .replace("shikumi.conformance.report", "shikumi.other");
        assert!(serde_json::from_str::<Document>(&renamed).is_err());
    }

    #[test]
    fn a_perturbed_value_that_isnt_a_path_still_differs() {
        assert_ne!(perturbed("refused", &StoreDir::default()), "refused");
    }
}
