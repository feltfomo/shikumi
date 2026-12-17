//! the sha256 digest and the forms Nix prints it in: lowercase hex, nix base-32 and SRI.

use std::fmt;

use sha2::Digest;

use crate::base32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Sha256([u8; 32]);

/// a digest in a file Shikumi keeps is its SRI form, the one Nix's own JSON uses, so one that
/// doesn't parse is refused when the file is read rather than when the digest is used.
impl serde::Serialize for Sha256 {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_sri())
    }
}

impl<'de> serde::Deserialize<'de> for Sha256 {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = <std::borrow::Cow<'de, str>>::deserialize(deserializer)?;
        Self::parse_sri(&text).map_err(serde::de::Error::custom)
    }
}

/// a digest of labelled fields, each written as its label, its value's length and the value, so
/// no two lists of fields write the same bytes, however a value is shaped.
#[derive(Debug, Clone)]
pub struct Labelled(sha2::Sha256);

impl Default for Labelled {
    fn default() -> Self {
        Self(sha2::Sha256::new())
    }
}

impl Labelled {
    /// writes `label`, a space, `value`'s length in decimal, a space, `value` and a newline,
    /// piece by piece, since a key hashes a field for every argument and input of an action and
    /// an allocation each would take the allocator's lock as often.
    pub fn field(&mut self, label: &str, value: &str) {
        let mut digits = [0u8; 20];
        let mut at = digits.len();
        let mut length = value.len();
        loop {
            at -= 1;
            digits[at] = b'0' + (length % 10) as u8;
            length /= 10;
            if length == 0 {
                break;
            }
        }
        self.0.update(label.as_bytes());
        self.0.update(b" ");
        self.0.update(&digits[at..]);
        self.0.update(b" ");
        self.0.update(value.as_bytes());
        self.0.update(b"\n");
    }

    pub fn finish(self) -> Sha256 {
        Sha256(self.0.finalize().into())
    }
}

impl Sha256 {
    pub fn digest(bytes: &[u8]) -> Self {
        Self(sha2::Sha256::digest(bytes).into())
    }

    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    pub fn to_hex(&self) -> String {
        let mut out = [0u8; 64];
        self.write_hex(&mut out).to_owned()
    }

    /// lowercase hex into a caller's buffer, for fingerprints hashed without building a string.
    pub(crate) fn write_hex<'a>(&self, out: &'a mut [u8; 64]) -> &'a str {
        const DIGITS: &[u8; 16] = b"0123456789abcdef";
        for (pair, &b) in out.as_chunks_mut::<2>().0.iter_mut().zip(&self.0) {
            *pair = [DIGITS[usize::from(b >> 4)], DIGITS[usize::from(b & 0xf)]];
        }
        std::str::from_utf8(out).expect("hex digits are ASCII")
    }

    pub fn to_base32(&self) -> String {
        base32::encode(&self.0)
    }

    /// the `sha256-<base64>` form CppNix's derivation JSON uses for a fixed output's hash.
    pub fn to_sri(&self) -> String {
        format!("sha256-{}", base64(&self.0))
    }

    /// reads the `sha256-<base64>` form `to_sri` writes, and only that form. it's 43 digits whose
    /// last carries no bits past the hash, then one `=`.
    pub fn parse_sri(text: &str) -> Result<Self, HashParseError> {
        let refuse = || HashParseError(text.to_owned());
        let digits = text
            .strip_prefix("sha256-")
            .and_then(|rest| rest.strip_suffix('='))
            .filter(|digits| digits.len() == 43)
            .ok_or_else(refuse)?;
        let mut out = [0u8; 32];
        let (mut held, mut bits, mut at) = (0u32, 0u32, 0usize);
        for digit in digits.bytes() {
            let value = BASE64.iter().position(|&d| d == digit).ok_or_else(refuse)?;
            held = held << 6 | value as u32;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                if at == 32 {
                    return Err(refuse());
                }
                out[at] = (held >> bits) as u8;
                at += 1;
            }
            held &= (1 << bits) - 1;
        }
        // 43 digits are 258 bits. the two past the hash have to be zero, or the text isn't the
        // one form this hash writes.
        if held != 0 {
            return Err(refuse());
        }
        Ok(Self(out))
    }

    /// reads the bare lowercase hex Nix prints for a NAR hash in `nix-store --dump-db`.
    pub fn parse_hex(text: &str) -> Result<Self, HashParseError> {
        let bytes = text.as_bytes();
        if bytes.len() != 64 {
            return Err(HashParseError(text.to_owned()));
        }
        let mut out = [0u8; 32];
        for (byte, pair) in out.iter_mut().zip(bytes.as_chunks::<2>().0) {
            let high = hex_value(pair[0]).ok_or_else(|| HashParseError(text.to_owned()))?;
            let low = hex_value(pair[1]).ok_or_else(|| HashParseError(text.to_owned()))?;
            *byte = high << 4 | low;
        }
        Ok(Self(out))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HashParseError(String);

impl fmt::Display for HashParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "'{}' isn't a sha256 in the form it's read in", self.0)
    }
}

impl std::error::Error for HashParseError {}

fn hex_value(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    }
}

/// standard base64's digits, in value order.
const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// standard base64 with padding. a few lines here rather than a crate, since it only ever encodes
/// and decodes 32 bytes.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = BASE64;
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(char::from(ALPHABET[(n >> (18 - 6 * i) & 0x3f) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {

    // a field is hashed as the line it always was, so every key recorded before still matches.
    // the lengths cross each count of decimal digits.
    #[test]
    fn a_field_hashes_as_its_labelled_line() {
        for length in [0, 1, 9, 10, 99, 100, 12345] {
            let value = "v".repeat(length);
            let mut labelled = super::Labelled::default();
            labelled.field("arg", &value);
            let line = format!("arg {} {value}\n", value.len());
            assert_eq!(
                labelled.finish(),
                super::Sha256::digest(line.as_bytes()),
                "a field of {length} bytes hashed other bytes than its line"
            );
        }
    }

    // a digest reads back from the file it was written to, and one that isn't a digest is refused
    // when the file is read.
    #[test]
    fn a_digest_round_trips_through_serde_and_a_bad_one_is_refused() {
        let digest = Sha256::digest(b"x");
        let text = serde_json::to_string(&digest).unwrap();
        assert_eq!(text, format!("\"{}\"", digest.to_sri()));
        assert_eq!(serde_json::from_str::<Sha256>(&text).unwrap(), digest);
        assert!(serde_json::from_str::<Sha256>("\"sha256-short=\"").is_err());
    }

    // fields are written as their lengths say, so values that join the same way don't collide.
    #[test]
    fn labelled_fields_never_collide_by_where_one_value_ends() {
        let digest = |fields: &[(&str, &str)]| {
            let mut labelled = Labelled::default();
            for (label, value) in fields {
                labelled.field(label, value);
            }
            labelled.finish()
        };
        assert_ne!(
            digest(&[("a", "b c"), ("d", "")]),
            digest(&[("a", "b"), ("c", " d")])
        );
        assert_eq!(digest(&[("a", "1")]), digest(&[("a", "1")]));
    }

    use super::*;

    // sha256("") in each form, as `nix hash convert` prints it on Lix 2.95.4. a change here moves
    // every fixed-output hash Shikumi writes into derivation JSON.
    #[test]
    fn the_empty_digest_prints_in_every_form_nix_uses() {
        let digest = Sha256::digest(b"");
        assert_eq!(
            digest.to_hex(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            digest.to_sri(),
            "sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU="
        );
    }

    #[test]
    fn hex_parses_back_to_the_same_digest() {
        let digest = Sha256::digest(b"shikumi");
        assert_eq!(Sha256::parse_hex(&digest.to_hex()), Ok(digest));
    }

    #[test]
    fn uppercase_or_short_hex_is_rejected() {
        let upper = Sha256::digest(b"x").to_hex().to_uppercase();
        assert!(Sha256::parse_hex(&upper).is_err());
        assert!(Sha256::parse_hex("abcd").is_err());
    }

    #[test]
    fn sri_reads_back_as_the_digest_it_spells() {
        for bytes in [b"" as &[u8], b"shikumi", &[0xff; 100]] {
            let digest = Sha256::digest(bytes);
            assert_eq!(Sha256::parse_sri(&digest.to_sri()), Ok(digest));
        }
        let sri = Sha256::digest(b"").to_sri();
        for wrong in [
            sri.replace("FU=", "FV="),
            sri.replace('=', ""),
            sri.replace("sha256-", "sha512-"),
            format!("{sri}="),
            sri.replace('4', "!"),
        ] {
            assert!(Sha256::parse_sri(&wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn base64_pads_partial_groups() {
        assert_eq!(base64(b"a"), "YQ==");
        assert_eq!(base64(b"ab"), "YWI=");
        assert_eq!(base64(b"abc"), "YWJj");
    }
}
