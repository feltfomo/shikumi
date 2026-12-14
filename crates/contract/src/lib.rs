//! what every JSON contract Shikumi reads or writes is built from: validated strings, closed sets
//! of names, the contract's name and version as types that refuse any other, the one written form
//! of a schema or document, and the values more than one contract carries. the registry, the lock,
//! the build trace and the benchmark records all build their contracts from these.

use std::borrow::Cow;
use std::fmt;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

/// a validated string: the predicate decides what it accepts, the message says why it refused,
/// and the schema states the same rule for other readers.
#[macro_export]
macro_rules! checked_string {
    ($(#[$doc:meta])* $name:ident, $valid:expr, $refusal:expr, $schema:tt) => {
        $(#[$doc])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);

        impl $name {
            pub fn new(value: impl Into<String>) -> Result<Self, $crate::ContractError> {
                let value = value.into();
                if $valid(value.as_str()) {
                    Ok(Self(value))
                } else {
                    Err($crate::ContractError::new(format!("{value:?} {}", $refusal)))
                }
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = $crate::ContractError;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                Self::new(value)
            }
        }

        impl From<$name> for String {
            fn from(value: $name) -> Self {
                value.0
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl schemars::JsonSchema for $name {
            fn schema_name() -> std::borrow::Cow<'static, str> {
                stringify!($name).into()
            }

            fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
                schemars::json_schema!($schema)
            }
        }
    };
}

/// a contract's name, such as `shikumi.registry`, as a unit type that writes exactly that string
/// and refuses any other: a document under another name is another contract.
#[macro_export]
macro_rules! contract_name {
    ($name:ident, $value:expr) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub(crate) struct $name;

        impl $name {
            pub(crate) const NAME: &'static str = $value;
        }

        impl serde::Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(Self::NAME)
            }
        }

        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let name = String::deserialize(deserializer)?;
                if name == Self::NAME {
                    Ok(Self)
                } else {
                    Err(serde::de::Error::custom(format!(
                        "schema {name:?} is not {:?}",
                        Self::NAME
                    )))
                }
            }
        }

        impl schemars::JsonSchema for $name {
            fn schema_name() -> std::borrow::Cow<'static, str> {
                stringify!($name).into()
            }

            fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
                schemars::json_schema!({ "const": Self::NAME })
            }
        }
    };
}

/// a contract's version, written `{"major": M, "minor": m}`, and the one way any contract writes
/// one. a change that makes a validator refuse a document it accepted before is a major step; a
/// field earlier documents may omit, and every reader treats as optional, is a minor step. a reader
/// takes exactly the version it was built for, refusing a newer minor rather than skip fields it
/// can't name. `reads_minors_from = o` widens that to every minor of its major from `o` up to its
/// own, for a reader that still takes what each of those minors wrote; it writes its own minor
/// all the same.
#[macro_export]
macro_rules! contract_version {
    ($(#[$doc:meta])* $name:ident, $major:expr, $minor:expr, reads_minors_from = $oldest:expr) => {
        $crate::contract_version!(@type $(#[$doc])* $name, $major, $minor, $oldest);

        const _: () = assert!(
            $name::OLDEST_MINOR <= $name::MINOR,
            "a contract reads no minor newer than the one it writes"
        );

        impl schemars::JsonSchema for $name {
            fn schema_name() -> std::borrow::Cow<'static, str> {
                stringify!($name).into()
            }

            fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
                schemars::json_schema!({
                    "type": "object",
                    "properties": {
                        "major": { "const": Self::MAJOR },
                        "minor": {
                            "type": "integer",
                            "minimum": Self::OLDEST_MINOR,
                            "maximum": Self::MINOR
                        }
                    },
                    "required": ["major", "minor"],
                    "additionalProperties": false
                })
            }
        }
    };
    ($(#[$doc:meta])* $name:ident, $major:expr, $minor:expr) => {
        $crate::contract_version!(@type $(#[$doc])* $name, $major, $minor, $minor);

        impl schemars::JsonSchema for $name {
            fn schema_name() -> std::borrow::Cow<'static, str> {
                stringify!($name).into()
            }

            fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
                schemars::json_schema!({
                    "type": "object",
                    "properties": {
                        "major": { "const": Self::MAJOR },
                        "minor": { "const": Self::MINOR }
                    },
                    "required": ["major", "minor"],
                    "additionalProperties": false
                })
            }
        }
    };
    (@type $(#[$doc:meta])* $name:ident, $major:expr, $minor:expr, $oldest:expr) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub struct $name;

        impl $name {
            pub const MAJOR: u32 = $major;
            pub const MINOR: u32 = $minor;
            pub const OLDEST_MINOR: u32 = $oldest;
        }

        impl serde::Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                $crate::VersionNumbers {
                    major: Self::MAJOR,
                    minor: Self::MINOR,
                }
                .serialize(serializer)
            }
        }

        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                $crate::read_version(deserializer, Self::MAJOR, Self::OLDEST_MINOR, Self::MINOR)
                    .map(|()| Self)
            }
        }
    };
}

/// a closed set of names, such as the finding codes: each variant's written name, and what it
/// means where the set has a reference page, are given once, beside the variant, and the enum, its
/// serde names, `ALL`, `index`, `as_str` and `meaning` all come from that one list, so a variant
/// can't be left out of any of them. a set without meanings documents each variant on it instead.
#[macro_export]
macro_rules! closed_set {
    (
        $(#[$doc:meta])*
        $name:ident {
            $($(#[$variant_doc:meta])* $variant:ident = $text:literal: $meaning:expr,)*
        }
    ) => {
        $crate::closed_set! {
            $(#[$doc])*
            $name {
                $($(#[$variant_doc])* $variant = $text,)*
            }
        }

        impl $name {
            /// what the name stands for, for the reference page.
            pub fn meaning(self) -> &'static str {
                match self {
                    $(Self::$variant => $meaning,)*
                }
            }
        }
    };
    (
        $(#[$doc:meta])*
        $name:ident {
            $($(#[$variant_doc:meta])* $variant:ident = $text:literal,)*
        }
    ) => {
        $(#[$doc])*
        #[derive(
            Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash,
            serde::Serialize, serde::Deserialize, schemars::JsonSchema,
        )]
        pub enum $name {
            $($(#[$variant_doc])* #[serde(rename = $text)] $variant,)*
        }

        impl $name {
            /// every name, in the list's order.
            pub const ALL: &'static [Self] = &[$(Self::$variant),*];

            /// the name's place in the list, which is also its place in `ALL`.
            pub const fn index(self) -> usize {
                self as usize
            }

            /// the name as documents write it.
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $text,)*
                }
            }

            /// the name `text` is as documents write it, if it's one of the list's.
            pub fn named(text: &str) -> Option<Self> {
                match text {
                    $($text => Some(Self::$variant),)*
                    _ => None,
                }
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }
    };
}

/// a contract's version as JSON writes it, for `contract_version!`.
#[doc(hidden)]
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VersionNumbers {
    pub major: u32,
    pub minor: u32,
}

/// reads a version for `contract_version!`, taking `major` with a minor from `oldest_minor` to
/// `minor`. a bare number is a version written before every contract took the object form, so it's
/// refused with that form named rather than as a type mismatch.
#[doc(hidden)]
pub fn read_version<'de, D: Deserializer<'de>>(
    deserializer: D,
    major: u32,
    oldest_minor: u32,
    minor: u32,
) -> Result<(), D::Error> {
    struct Expected {
        major: u32,
        oldest_minor: u32,
        minor: u32,
    }

    impl Expected {
        fn bare<E: de::Error>(&self, number: impl fmt::Display) -> E {
            E::custom(format!(
                "version {number} is a bare number; this contract's version is written \
                 {{\"major\": {}, \"minor\": {}}}",
                self.major, self.minor
            ))
        }

        fn refuse<E: de::Error>(&self, major: u32, minor: u32) -> E {
            if self.oldest_minor == self.minor {
                E::custom(format!(
                    "version {major}.{minor} is not the supported version {}.{}",
                    self.major, self.minor
                ))
            } else {
                E::custom(format!(
                    "version {major}.{minor} is not one this contract reads: {0}.{1} to {0}.{2}",
                    self.major, self.oldest_minor, self.minor
                ))
            }
        }
    }

    impl<'de> Visitor<'de> for Expected {
        type Value = ();

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                f,
                "a version written {{\"major\": {}, \"minor\": {}}}",
                self.major, self.minor
            )
        }

        fn visit_u64<E: de::Error>(self, number: u64) -> Result<(), E> {
            Err(self.bare(number))
        }

        fn visit_i64<E: de::Error>(self, number: i64) -> Result<(), E> {
            Err(self.bare(number))
        }

        fn visit_f64<E: de::Error>(self, number: f64) -> Result<(), E> {
            Err(self.bare(number))
        }

        fn visit_map<A: de::MapAccess<'de>>(self, map: A) -> Result<(), A::Error> {
            let VersionNumbers { major, minor } =
                VersionNumbers::deserialize(de::value::MapAccessDeserializer::new(map))?;
            if major == self.major && (self.oldest_minor..=self.minor).contains(&minor) {
                Ok(())
            } else {
                Err(self.refuse(major, minor))
            }
        }
    }

    deserializer.deserialize_any(Expected {
        major,
        oldest_minor,
        minor,
    })
}

/// a schema or document in its one written form: pretty JSON with keys in the types' order, then a
/// newline, so tracked files and what a command prints agree byte for byte.
pub fn render_json(value: &impl Serialize) -> String {
    let mut json = serde_json::to_string_pretty(value).expect("a contract value always serializes");
    json.push('\n');
    json
}

/// why a value isn't one a contract accepts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContractError(String);

impl ContractError {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for ContractError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ContractError {}

/// whether a sandboxed derivation produced an output from its declared inputs. the state database
/// records it per output and the build trace reports it per unit, both from this one definition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Provenance {
    /// a sandboxed derivation produced it from its declared inputs.
    Built,
    /// Shikumi produced or reused it some other way, such as in its own sandbox, or a derivation
    /// built it from an asserted input. it stays local until a sandboxed build confirms it.
    Asserted,
}

closed_set! {
    /// which of a process's procfs reads failed, for the transport that reads a daemon process
    /// serving a connection and the build trace that reports it, both from this one definition.
    ProcRead {
        Stat = "stat": "its stat, for its start and its scheduling class",
        Task = "task": "its task directory, listing its threads",
        Schedstat = "schedstat": "a thread's schedstat, its time on a CPU and waiting for one",
        Clock = "clock": "its start's clock tick, put on the monotonic clock",
    }
}

/// whether the daemon treats a client as trusted. Shikumi is built to work untrusted; a trusted
/// client may override settings per connection, so a record says which kind it was.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Trust {
    Trusted,
    Untrusted,
    /// the daemon didn't say, which older protocol versions and the CLI don't.
    Unknown,
}

/// one reading of a thread's scheduler counters, as the kernel's schedstat for it gives them, with
/// the thread it was read on: what shikumi-parallel reads and the build trace writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = require_all_properties)]
pub struct Schedstat {
    /// the thread's time on a CPU so far, in nanoseconds.
    pub on_cpu_ns: u64,
    /// the thread's time runnable and waiting on a run queue for a CPU so far, in nanoseconds.
    pub run_delay_ns: u64,
    /// the thread's id, so readings from two threads never subtract. a trace written before a
    /// build had more than one worker leaves it out, and its readings are all the one runtime
    /// thread's.
    #[serde(default)]
    pub thread: Option<u32>,
}

/// a process's scheduling policy, numbered as `sched_setscheduler` numbers it, and its nice value:
/// what the store transport reads of a daemon process and the build trace writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = require_all_properties)]
pub struct SchedClass {
    pub policy: u32,
    pub nice: i32,
}

/// a step's work spread over a pool's threads, each part summed over the items it was done for:
/// reading them, computing over what was read, and the threads' time on a CPU and waiting on a run
/// queue for one over each item, null where they weren't read for every item. the stat cache
/// counts its hashing in it and the build trace writes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = require_all_properties)]
pub struct Spread {
    pub items: u64,
    pub bytes: u64,
    pub reading_ns: u64,
    pub computing_ns: u64,
    #[serde(deserialize_with = "Option::deserialize")]
    pub on_cpu_ns: Option<u64>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub run_delay_ns: Option<u64>,
}

impl Spread {
    /// nothing spread yet, its counters read: what a sum over items starts from, which an item
    /// whose counters weren't read leaves without them.
    pub const ZERO: Self = Self {
        items: 0,
        bytes: 0,
        reading_ns: 0,
        computing_ns: 0,
        on_cpu_ns: Some(0),
        run_delay_ns: Some(0),
    };
}

impl std::ops::AddAssign for Spread {
    fn add_assign(&mut self, other: Self) {
        self.items += other.items;
        self.bytes += other.bytes;
        self.reading_ns += other.reading_ns;
        self.computing_ns += other.computing_ns;
        // a sum is read only where every part of it was.
        let sum = |a: Option<u64>, b: Option<u64>| a.zip(b).map(|(a, b)| a + b);
        self.on_cpu_ns = sum(self.on_cpu_ns, other.on_cpu_ns);
        self.run_delay_ns = sum(self.run_delay_ns, other.run_delay_ns);
    }
}

/// the output family an output belongs to: the flags, incremental mode among them, that decide
/// which bytes a unit's program writes. a build in one family never confirms an output asserted
/// in another. a backend names it; it's a lowercase name of letters, digits, `.` and `-`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Family(String);

const FAMILY_PATTERN: &str = "^[a-z0-9][a-z0-9.-]*$";

impl Family {
    pub fn new(name: impl Into<String>) -> Result<Self, ContractError> {
        let name = name.into();
        let mut bytes = name.bytes();
        let valid = bytes
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            && bytes
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.');
        if valid {
            Ok(Self(name))
        } else {
            Err(ContractError::new(format!(
                "{name:?} isn't an output family's name matching {FAMILY_PATTERN}"
            )))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Family {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

const IDENTIFIER_PATTERN: &str = "^[a-z][a-z0-9-]*$";

/// what an identifier may be, as its refusal, its schema and the registry's reference page say it.
pub const IDENTIFIER_ACCEPTS: &str =
    "an identifier: a lowercase letter, then lowercase letters, digits and hyphens";

/// what text must be, as its refusal, its schema and the registry's reference page say it.
pub const TEXT_ACCEPTS: &str = "non-blank text";

pub fn is_identifier(value: &str) -> bool {
    let mut bytes = value.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_lowercase())
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

pub fn is_text(value: &str) -> bool {
    !value.trim().is_empty()
}

checked_string!(
    /// a lowercase name that is safe as a path component, a Nix attribute and a derivation name.
    Identifier,
    is_identifier,
    format!("is not {IDENTIFIER_ACCEPTS}"),
    {
        "type": "string",
        "pattern": IDENTIFIER_PATTERN,
        "description": IDENTIFIER_ACCEPTS
    }
);

checked_string!(
    /// text that says something; an empty or blank string is a sentinel, not a value.
    Text,
    is_text,
    format!("is not {TEXT_ACCEPTS}"),
    {
        "type": "string",
        "pattern": "\\S",
        "description": TEXT_ACCEPTS
    }
);

/// a SHA-256 digest as 64 lowercase hex digits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Sha256([u8; 32]);

impl Sha256 {
    pub fn of(bytes: &[u8]) -> Self {
        use sha2::Digest;
        Self(sha2::Sha256::digest(bytes).into())
    }

    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }
}

impl TryFrom<String> for Sha256 {
    type Error = ContractError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        let invalid = || ContractError::new(format!("{value:?} is not 64 lowercase hex digits"));
        let hex = value.as_bytes();
        if hex.len() != 64 {
            return Err(invalid());
        }
        let digit = |b: u8| match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            _ => None,
        };
        let mut out = [0u8; 32];
        for (byte, &[high, low]) in out.iter_mut().zip(hex.as_chunks::<2>().0) {
            *byte = (digit(high).ok_or_else(invalid)? << 4) | digit(low).ok_or_else(invalid)?;
        }
        Ok(Self(out))
    }
}

impl From<Sha256> for String {
    fn from(value: Sha256) -> Self {
        value.to_string()
    }
}

impl fmt::Display for Sha256 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
}

impl JsonSchema for Sha256 {
    fn schema_name() -> Cow<'static, str> {
        "Sha256".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "pattern": "^[0-9a-f]{64}$",
            "description": "a SHA-256 digest in lowercase hex."
        })
    }
}

/// marks every property of an object schema required. schemars leaves `Option` fields out of
/// `required`, but the contracts write a field that doesn't apply as an explicit `null`, and serde
/// rejects its absence through `deserialize_with = "Option::deserialize"`; the schema has to agree.
/// the exception is a property with a `default`: one added to a contract at a minor step, which
/// documents written before it don't carry. so a contract's writer never leaves a field out:
/// schemars drops the `default` of a field whose `skip_serializing_if` skips that default
/// (schemars_derive 1.2.3 src/schema_exprs.rs:788-799), which this would then require of
/// documents that omit it.
pub fn require_all_properties(schema: &mut Schema) {
    let Some(object) = schema.as_object_mut() else {
        return;
    };
    let Some(properties) = object.get("properties").and_then(|p| p.as_object()) else {
        return;
    };
    let required = properties
        .iter()
        .filter(|(_, property)| property.get("default").is_none())
        .map(|(name, _)| serde_json::Value::String(name.clone()))
        .collect();
    object.insert("required".to_owned(), serde_json::Value::Array(required));
}

/// [`require_all_properties`] for each variant of an internally tagged enum, whose schema is a
/// `oneOf` of object schemas.
pub fn require_all_variant_properties(schema: &mut Schema) {
    let Some(variants) = schema
        .as_object_mut()
        .and_then(|object| object.get_mut("oneOf"))
        .and_then(|variants| variants.as_array_mut())
    else {
        return;
    };
    for variant in variants {
        if let Ok(variant) = <&mut Schema>::try_from(variant) {
            require_all_properties(variant);
        }
    }
}

#[cfg(test)]
contract_version!(
    /// a version only the tests read, at the crate's root, where the macro's `pub` reaches.
    Sample,
    2,
    1
);

#[cfg(test)]
contract_version!(
    /// a version only the tests read that also reads two older minors.
    Widened,
    3,
    4,
    reads_minors_from = 2
);

#[cfg(test)]
closed_set! {
    /// a closed set only the tests read.
    Shade {
        Light = "light": "a light shade",
        DarkGrey = "dark-grey": "a dark shade",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // a closed set's names read back as what they name, by the name a document writes, and
    // nothing else does, its variants' own spellings included.
    #[test]
    fn a_closed_set_finds_each_name_and_nothing_else() {
        for &shade in Shade::ALL {
            assert_eq!(Shade::named(shade.as_str()), Some(shade));
        }
        for text in ["", "DarkGrey", "dark_grey", "Light", "light "] {
            assert_eq!(Shade::named(text), None, "{text:?}");
        }
    }

    // every contract's tracked schema carries this shape, so a change here fails each of their
    // drift tests at once.
    #[test]
    fn a_version_s_schema_states_its_one_major_and_minor() {
        assert_eq!(
            serde_json::to_value(schemars::schema_for!(Sample)).unwrap(),
            serde_json::json!({
                "$schema": "https://json-schema.org/draft/2020-12/schema",
                "title": "Sample",
                "type": "object",
                "properties": {
                    "major": { "const": 2 },
                    "minor": { "const": 1 }
                },
                "required": ["major", "minor"],
                "additionalProperties": false
            })
        );
    }

    fn read_widened(json: &str) -> Result<Widened, String> {
        serde_json::from_str::<Widened>(json).map_err(|e| e.to_string())
    }

    fn assert_refused(json: &str, refused: &str) {
        let error = read_widened(json).expect_err(json);
        let expected = format!("version {refused} is not one this contract reads: 3.2 to 3.4");
        assert!(error.contains(&expected), "{json}: {error}");
    }

    #[test]
    fn a_widened_version_reads_every_minor_it_declares() {
        for minor in 2..=4 {
            let json = format!(r#"{{"major": 3, "minor": {minor}}}"#);
            assert_eq!(read_widened(&json), Ok(Widened), "{json}");
        }
    }

    #[test]
    fn a_widened_version_refuses_a_minor_below_its_oldest() {
        assert_refused(r#"{"major": 3, "minor": 1}"#, "3.1");
        assert_refused(r#"{"major": 3, "minor": 0}"#, "3.0");
    }

    #[test]
    fn a_widened_version_refuses_a_minor_above_its_own() {
        assert_refused(r#"{"major": 3, "minor": 5}"#, "3.5");
    }

    #[test]
    fn a_widened_version_refuses_another_major() {
        assert_refused(r#"{"major": 2, "minor": 4}"#, "2.4");
        assert_refused(r#"{"major": 4, "minor": 2}"#, "4.2");
    }

    #[test]
    fn a_widened_version_writes_its_own_minor() {
        assert_eq!(
            serde_json::to_string(&Widened).unwrap(),
            r#"{"major":3,"minor":4}"#
        );
    }

    // the schema is what other readers check a document against, so its `minor` has to say the
    // same range the reader takes; a change here changes every widened contract's schema.
    #[test]
    fn a_widened_version_s_schema_states_the_minors_it_reads() {
        assert_eq!(
            serde_json::to_value(schemars::schema_for!(Widened)).unwrap(),
            serde_json::json!({
                "$schema": "https://json-schema.org/draft/2020-12/schema",
                "title": "Widened",
                "type": "object",
                "properties": {
                    "major": { "const": 3 },
                    "minor": { "type": "integer", "minimum": 2, "maximum": 4 }
                },
                "required": ["major", "minor"],
                "additionalProperties": false
            })
        );
    }

    // every contract reads its version through this one check, so its boundary is every
    // contract's: the exact version, a newer minor, an older major, and the bare number every
    // contract wrote before the object form, which is refused with the form named.
    #[test]
    fn a_version_is_read_only_as_its_own_major_and_minor() {
        let read = |json: &str| serde_json::from_str::<Sample>(json).map_err(|e| e.to_string());
        assert!(read(r#"{"major": 2, "minor": 1}"#).is_ok());
        for (json, expected) in [
            (
                r#"{"major": 2, "minor": 2}"#,
                "2.2 is not the supported version 2.1",
            ),
            (
                r#"{"major": 1, "minor": 1}"#,
                "1.1 is not the supported version 2.1",
            ),
            (
                "2",
                r#"is a bare number; this contract's version is written {"major": 2, "minor": 1}"#,
            ),
            (r#"{"major": 2, "minor": 1, "patch": 0}"#, "unknown field"),
            (r#""2.1""#, r#"a version written {"major": 2, "minor": 1}"#),
        ] {
            let error = read(json).expect_err(json);
            assert!(error.contains(expected), "{json}: {error}");
        }
        assert_eq!(
            serde_json::to_string(&Sample).unwrap(),
            r#"{"major":2,"minor":1}"#
        );
    }

    // a family names a derivation's environment value and a database row, so what it may hold is
    // the boundary that matters.
    #[test]
    fn a_family_is_a_lowercase_name() {
        for name in ["opt0", "0", "release.lto-thin"] {
            assert!(Family::new(name).is_ok(), "{name:?} was refused");
        }
        for name in ["", "Opt", "-opt", ".opt", "opt 0", "opt/0"] {
            assert!(Family::new(name).is_err(), "{name:?} was accepted");
        }
    }
}
