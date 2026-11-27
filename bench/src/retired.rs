//! what a record from before 17.0 names that the build trace no longer has: the build's room for
//! the outputs it held, a unit's wait for it, and the build's removal of outputs to make it. the
//! bench reads such a record with these names as it was written, and refuses them in a record of
//! the current version, which no build of this trace can give.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use shikumi_trace::{Activity, Critical, Step};

shikumi_contract::closed_set! {
    /// a step an older trace had.
    RetiredStep {
        OutputWait = "output-wait": "a unit's output waiting for its build's room for the outputs it held",
        Eviction = "eviction": "a build removing the run directories of outputs it had added, to make room",
    }
}

shikumi_contract::closed_set! {
    /// a resource an older trace had.
    RetiredResource {
        OutputRoom = "output-room": "a build's room for the outputs it held",
    }
}

/// a step a record names: one the trace has, or, in a record before 17.0, one it had.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum RecordedStep {
    Current(Step),
    Retired(RetiredStep),
}

impl RecordedStep {
    pub fn current(self) -> Option<Step> {
        match self {
            Self::Current(step) => Some(step),
            Self::Retired(_) => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Current(step) => step.as_str(),
            Self::Retired(step) => step.as_str(),
        }
    }

    /// the step's place among every step a record can name, the trace's first.
    pub fn index(self) -> usize {
        match self {
            Self::Current(step) => step.index(),
            Self::Retired(step) => Step::ALL.len() + step.index(),
        }
    }

    /// how many steps a record can name.
    pub const COUNT: usize = Step::ALL.len() + RetiredStep::ALL.len();
}

// read by name rather than as an untagged enum, so a step neither set has is refused naming it.
impl<'de> Deserialize<'de> for RecordedStep {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = String::deserialize(deserializer)?;
        Step::ALL
            .iter()
            .find(|step| step.as_str() == name)
            .map(|&step| Self::Current(step))
            .or_else(|| {
                RetiredStep::ALL
                    .iter()
                    .find(|step| step.as_str() == name)
                    .map(|&step| Self::Retired(step))
            })
            .ok_or_else(|| {
                serde::de::Error::custom(format!(
                    "unknown variant `{name}`, expected a step the trace has, or one a record \
                     before 17.0 names"
                ))
            })
    }
}

impl From<Step> for RecordedStep {
    fn from(step: Step) -> Self {
        Self::Current(step)
    }
}

/// a kind of time on a critical path an older trace had, in [`Critical`]'s shape.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum RetiredCritical {
    Step {
        step: RetiredStep,
    },
    Held {
        resource: RetiredResource,
        activity: Activity,
    },
    Queued {
        resource: RetiredResource,
    },
}

/// a kind of time on a critical path a record names: one the trace has, or, in a record before
/// 17.0, one it had.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(untagged)]
pub enum OnPath {
    Current(Critical),
    Retired(RetiredCritical),
}

impl OnPath {
    pub fn current(self) -> Option<Critical> {
        match self {
            Self::Current(on) => Some(on),
            Self::Retired(_) => None,
        }
    }

    /// whether it's the compiler's or the linker's own time, as [`Critical::floor`] says; a
    /// retired kind never is.
    pub fn floor(self) -> bool {
        self.current().is_some_and(Critical::floor)
    }

    /// whether it's a finding, as [`Critical::finding`] says: a retired step's own run is one, as
    /// any step's is, and a wait for a retired resource isn't, as no full resource's is.
    pub fn finding(self) -> bool {
        match self {
            Self::Current(on) => on.finding(),
            Self::Retired(RetiredCritical::Step { .. }) => true,
            Self::Retired(RetiredCritical::Held { .. } | RetiredCritical::Queued { .. }) => false,
        }
    }
}

impl From<Critical> for OnPath {
    fn from(on: Critical) -> Self {
        Self::Current(on)
    }
}
