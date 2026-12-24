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

/// a source a unit was shown as the store has it, not as a sorted copy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Found {
    /// the source's store path.
    pub at: Text,
    pub why: Why,
}

/// why, by the name [`shikumi_witness::AsFound`] gives it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Why {
    Order,
    Space,
    Refused,
}

impl From<Why> for shikumi_witness::AsFound {
    fn from(why: Why) -> Self {
        match why {
            Why::Order => Self::Order,
            Why::Space => Self::Space,
            Why::Refused => Self::Refused,
        }
    }
}

/// what a build said it could see.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawWord", into = "RawWord")]
pub struct Word {
    unlike: Vec<Difference>,
    more: u32,
    as_found: Vec<Found>,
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
    /// each source the unit lists that it was shown as the store has it, where a sorted copy
    /// couldn't be shown.
    as_found: Vec<Found>,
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
            as_found: raw.as_found,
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
            as_found: word.as_found,
        }
    }
}

/// what a builder's first line is. nothing a unit's own program prints later is ever read as one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Said {
    Word(Word),
    /// a word in a version this reader doesn't take. the repository's toolchain pins the program
    /// that writes it, and whichever Shikumi is installed reads it, so the two can differ.
    Version {
        major: u32,
        minor: u32,
    },
    /// no word, or none at all.
    Nothing,
}

/// as much of a line as says it's a word and in which version.
#[derive(Deserialize)]
struct Heading {
    #[serde(rename = "schema")]
    _schema: Schema,
    version: Numbers,
}

#[derive(Deserialize)]
struct Numbers {
    major: u32,
    minor: u32,
}

impl Said {
    pub fn read(first: Option<&str>) -> Self {
        let Some(line) = first else {
            return Self::Nothing;
        };
        if let Ok(word) = serde_json::from_str(line) {
            return Self::Word(word);
        }
        match serde_json::from_str(line) {
            Ok(Heading {
                version: Numbers { major, minor },
                ..
            }) if (major, minor) != (MAJOR, MINOR) => Self::Version { major, minor },
            Ok(_) | Err(_) => Self::Nothing,
        }
    }
}

impl Word {
    pub fn sandboxed(&self) -> bool {
        self.unlike.is_empty()
    }

    /// each source the unit was shown as the store has it.
    pub fn as_found(&self) -> &[Found] {
        &self.as_found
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
    use shikumi_witness::{AsFound, Unlike};

    use super::*;

    fn word(line: &str) -> Word {
        match Said::read(Some(line)) {
            Said::Word(word) => word,
            other => panic!("{other:?}: {line}"),
        }
    }

    // the program writes the line by hand, since it takes no crate that could. so every kind of
    // difference it can write reads back here, whole, and every field the contract has is written.
    #[test]
    fn every_line_the_witness_writes_reads_back() {
        for unlike in Unlike::ALL {
            let line = shikumi_witness::line(&[(*unlike, "/etc/a \"b\"".to_owned())], &[]);
            let word = self::word(line.trim_end());
            assert!(!word.sandboxed());
            assert_eq!(word.unlike().len(), 1);
            assert_eq!(
                serde_json::to_value(&word).unwrap(),
                serde_json::from_str::<serde_json::Value>(&line).unwrap()
            );
        }
        for why in AsFound::ALL {
            let line = shikumi_witness::line(&[], &[("/nix/store/a".to_owned(), *why)]);
            let word = self::word(line.trim_end());
            assert!(word.sandboxed());
            assert_eq!(word.as_found().len(), 1);
            assert_eq!(
                serde_json::to_value(&word).unwrap(),
                serde_json::from_str::<serde_json::Value>(&line).unwrap()
            );
        }
        let many = vec![(Unlike::Mount, "/etc/a".to_owned()); NAMED + 2];
        let word = self::word(&shikumi_witness::line(&many, &[]));
        assert_eq!(word.unlike().len(), NAMED);
        assert_eq!(
            word.to_string(),
            "/etc/a was mounted in it, and 17 more differences from a sandbox"
        );
        assert!(self::word(&shikumi_witness::line(&[], &[])).sandboxed());
        let written: serde_json::Value =
            serde_json::from_str(&shikumi_witness::line(&[], &[])).unwrap();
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
        let whole = shikumi_witness::line(&[], &[]);
        let cases = [
            whole.replace("true", "false"),
            whole.replace("\"more\":0", "\"more\":1"),
            whole.replace("\"more\":0", "\"more\":0,\"also\":1"),
            whole.replace("shikumi.witness", "another"),
            "warning: unused variable".to_owned(),
            String::new(),
        ];
        for line in cases {
            assert_eq!(Said::read(Some(&line)), Said::Nothing, "{line}");
        }
        assert_eq!(Said::read(None), Said::Nothing);
    }

    // a word of another version vouches for nothing either, and is told from silence, whatever else
    // that version has.
    #[test]
    fn a_word_of_another_version_says_which() {
        let whole = shikumi_witness::line(&[], &[]);
        let later = whole.replace("\"minor\":0", "\"minor\":7");
        for line in [later.replace("\"more\":0", "\"also\":{}"), later] {
            assert_eq!(
                Said::read(Some(&line)),
                Said::Version { major: 1, minor: 7 },
                "{line}"
            );
        }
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
