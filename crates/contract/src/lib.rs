//! value types shared by Shikumi's JSON contracts: the benchmark records and fixtures, and the
//! build trace. each one rejects the sentinels a loose `String` would let through, so a field that
//! doesn't apply has to be `null` instead of `""`, and a document records its version as a type
//! that refuses any other.

use std::borrow::Cow;
use std::fmt;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Serialize};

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
            Err(ContractError(format!(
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

/// a lowercase name that is safe as a path component, a Nix attribute and a derivation name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Identifier(String);

const IDENTIFIER_PATTERN: &str = "^[a-z][a-z0-9-]*$";

impl Identifier {
    pub fn new(value: impl Into<String>) -> Result<Self, ContractError> {
        let value = value.into();
        let mut bytes = value.bytes();
        let valid = bytes.next().is_some_and(|b| b.is_ascii_lowercase())
            && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if valid {
            Ok(Self(value))
        } else {
            Err(ContractError(format!(
                "{value:?} is not an identifier matching {IDENTIFIER_PATTERN}"
            )))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for Identifier {
    type Error = ContractError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<Identifier> for String {
    fn from(value: Identifier) -> Self {
        value.0
    }
}

impl fmt::Display for Identifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl JsonSchema for Identifier {
    fn schema_name() -> Cow<'static, str> {
        "Identifier".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "pattern": IDENTIFIER_PATTERN,
            "description": "a lowercase name: a letter, then letters, digits and hyphens."
        })
    }
}

/// free text that must say something; an empty string is a sentinel, not a value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Text(String);

impl Text {
    pub fn new(value: impl Into<String>) -> Result<Self, ContractError> {
        let value = value.into();
        if value.trim().is_empty() {
            Err(ContractError("text must not be empty or blank".to_owned()))
        } else {
            Ok(Self(value))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for Text {
    type Error = ContractError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<Text> for String {
    fn from(value: Text) -> Self {
        value.0
    }
}

impl JsonSchema for Text {
    fn schema_name() -> Cow<'static, str> {
        "Text".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "pattern": "\\S",
            "description": "non-blank text."
        })
    }
}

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
        let invalid = || ContractError(format!("{value:?} is not 64 lowercase hex digits"));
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContractError(pub String);

impl fmt::Display for ContractError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ContractError {}

/// a contract's format version, written as the number `N`. only `N` deserializes, so a reader that
/// meets a newer document fails instead of misreading it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Version<const N: u32>;

impl<const N: u32> Serialize for Version<N> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u32(N)
    }
}

impl<'de, const N: u32> Deserialize<'de> for Version<N> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let version = u32::deserialize(deserializer)?;
        if version == N {
            Ok(Self)
        } else {
            Err(serde::de::Error::custom(format!(
                "schema_version {version} is not the supported version {N}"
            )))
        }
    }
}

impl<const N: u32> JsonSchema for Version<N> {
    fn schema_name() -> Cow<'static, str> {
        format!("Version{N}").into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({ "const": N })
    }
}

/// how a published schema is written to disk, so a tracked file and its drift test agree byte for
/// byte.
pub fn render_schema(schema: &Schema) -> String {
    let mut json = serde_json::to_string_pretty(schema).expect("a schema always serializes");
    json.push('\n');
    json
}

/// marks every property of an object schema required. schemars leaves `Option` fields out of
/// `required`, but the contracts write a field that doesn't apply as an explicit `null`, and serde
/// rejects its absence through `deserialize_with = "Option::deserialize"`; the schema has to agree.
/// the exception is a property with a `default`: one added to a contract without a version bump,
/// which records written before it don't carry.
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
mod tests {
    use super::*;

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
