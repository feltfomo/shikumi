//! a build's own word on what it could see: the contract's reader of the line `shikumi-witness`
//! writes. docs/architecture/provenance.md, "What a build says of itself", says what it's for.

use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use shikumi_contract::{ContractError, Text, contract_version};
use shikumi_witness::{MAJOR, MINOR, NAMED};

contract_version!(
    /// the word's version.
    WordVersion,
    MAJOR,
    MINOR
);

/// where the word's schema is tracked, from the repository's root.
pub const SCHEMA_PATH: &str = "crates/action/schema/witness.schema.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
enum Schema {
    #[serde(rename = "shikumi.witness")]
    Witness,
}

/// one way a build's view differed from a daemon's sandbox.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Difference {
    pub what: What,
    /// where it is: a directory, a mount point, a path, an interface's name or a file it couldn't
    /// read.
    pub at: Text,
}

/// which way, by the name [`shikumi_witness::Unlike`] gives it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum What {
    WorkingDirectory,
    Processes,
    Users,
    Interface,
    Mount,
    Added,
    Unread,
}

impl fmt::Display for Difference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let at = self.at.as_str();
        match self.what {
            What::WorkingDirectory => write!(f, "it worked in {at}"),
            What::Processes => write!(f, "it could see other processes, running as {at}"),
            What::Users => write!(f, "it could name users besides its own"),
            What::Interface => write!(f, "it could see the network interface {at}"),
            What::Mount => write!(f, "{at} was mounted in it"),
            What::Added => write!(f, "{at} was added to it"),
            What::Unread => write!(f, "it couldn't read {at}"),
        }
    }
}

/// what a build said it could see.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawWord", into = "RawWord")]
pub struct Word {
    unlike: Vec<Difference>,
    more: u32,
}

/// the word as written, before its rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "Word")]
struct RawWord {
    schema: Schema,
    version: WordVersion,
    /// whether the build saw what a daemon's sandbox shows and nothing else, which it did exactly
    /// when `unlike` is empty.
    sandboxed: bool,
    /// each way its view differed, the first few of them.
    unlike: Vec<Difference>,
    /// how many more there were.
    more: u32,
}

impl TryFrom<RawWord> for Word {
    type Error = ContractError;

    fn try_from(raw: RawWord) -> Result<Self, Self::Error> {
        if raw.sandboxed != raw.unlike.is_empty() {
            return Err(ContractError::new(format!(
                "a build says sandboxed is {} and names {} differences",
                raw.sandboxed,
                raw.unlike.len()
            )));
        }
        if raw.more > 0 && raw.unlike.len() != NAMED {
            return Err(ContractError::new(format!(
                "a build names {} differences and leaves {} out, which it does only past {NAMED}",
                raw.unlike.len(),
                raw.more
            )));
        }
        Ok(Self {
            unlike: raw.unlike,
            more: raw.more,
        })
    }
}

impl From<Word> for RawWord {
    fn from(word: Word) -> Self {
        Self {
            schema: Schema::Witness,
            version: WordVersion,
            sandboxed: word.sandboxed(),
            unlike: word.unlike,
            more: word.more,
        }
    }
}

impl Word {
    /// the word in a builder's first line. none where that line isn't one, so nothing a unit's own
    /// program prints later is ever read as one.
    pub fn read(first: Option<&str>) -> Option<Self> {
        serde_json::from_str(first?).ok()
    }

    pub fn sandboxed(&self) -> bool {
        self.unlike.is_empty()
    }

    /// each way the build's view differed from a daemon's sandbox, the first few of them.
    pub fn unlike(&self) -> &[Difference] {
        &self.unlike
    }
}

/// what a build that wasn't sandboxed could see, as a sentence's end: the first difference, and how
/// many more there were.
impl fmt::Display for Word {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some((first, rest)) = self.unlike.split_first() else {
            return f.write_str("it saw only its sandbox");
        };
        write!(f, "{first}")?;
        match rest.len() + self.more as usize {
            0 => Ok(()),
            1 => f.write_str(", and 1 more difference from a sandbox"),
            more => write!(f, ", and {more} more differences from a sandbox"),
        }
    }
}

pub fn word_schema() -> schemars::Schema {
    schemars::schema_for!(Word)
}

#[cfg(test)]
mod tests {
    use shikumi_witness::Unlike;

    use super::*;

    // the program writes the line by hand, since it takes no crate that could. so every kind of
    // difference it can write reads back here, whole, and every field the contract has is written.
    #[test]
    fn every_line_the_witness_writes_reads_back() {
        for unlike in Unlike::ALL {
            let line = shikumi_witness::line(&[(*unlike, "/etc/a \"b\"".to_owned())]);
            let word = Word::read(Some(line.trim_end())).unwrap_or_else(|| panic!("{line}"));
            assert!(!word.sandboxed());
            assert_eq!(word.unlike().len(), 1);
            assert_eq!(
                serde_json::to_value(&word).unwrap(),
                serde_json::from_str::<serde_json::Value>(&line).unwrap()
            );
        }
        let many = vec![(Unlike::Mount, "/etc/a".to_owned()); NAMED + 2];
        let word = Word::read(Some(&shikumi_witness::line(&many))).unwrap();
        assert_eq!(word.unlike().len(), NAMED);
        assert_eq!(
            word.to_string(),
            "/etc/a was mounted in it, and 17 more differences from a sandbox"
        );
        assert!(
            Word::read(Some(&shikumi_witness::line(&[])))
                .unwrap()
                .sandboxed()
        );
        let written: serde_json::Value = serde_json::from_str(&shikumi_witness::line(&[])).unwrap();
        let schema = serde_json::to_value(word_schema()).unwrap();
        let fields = |value: &serde_json::Value| -> Vec<String> {
            value.as_object().unwrap().keys().cloned().collect()
        };
        assert_eq!(fields(&written), fields(&schema["properties"]));
    }

    // a line that contradicts itself, says more than the contract, or isn't one at all vouches for
    // nothing.
    #[test]
    fn a_line_that_is_not_a_whole_word_is_none() {
        let whole = shikumi_witness::line(&[]);
        let cases = [
            whole.replace("true", "false"),
            whole.replace("\"more\":0", "\"more\":1"),
            whole.replace("\"minor\":0", "\"minor\":7"),
            whole.replace("\"more\":0", "\"more\":0,\"also\":1"),
            whole.replace("shikumi.witness", "another"),
            "warning: unused variable".to_owned(),
            String::new(),
        ];
        for line in cases {
            assert_eq!(Word::read(Some(&line)), None, "{line}");
        }
        assert_eq!(Word::read(None), None);
    }

    // the tracked schema is generated from [`Word`], and `shikumi-bench schema --write .` from the
    // repository's root regenerates it.
    #[test]
    fn the_tracked_schema_matches_the_type() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(SCHEMA_PATH);
        let tracked = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));
        assert!(
            tracked == shikumi_contract::render_json(&word_schema()),
            "{SCHEMA_PATH} is stale; run `shikumi-bench schema --write .` from the repository's root"
        );
    }
}
