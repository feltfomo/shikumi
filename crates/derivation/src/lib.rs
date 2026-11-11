//! store paths, NAR serialization and derivation synthesis, computed bit for bit as CppNix,
//! Determinate Nix and Lix compute them. this crate is the one place Shikumi computes a store
//! path; the store transport and the conformance harness take paths from it and never re-derive
//! one.

mod address;
mod base32;
mod derivation;
mod hash;
mod nar;
mod path;
mod references;

pub use address::{ContentAddress, FixedHash, Ingestion, References, SelfReference, SourceAddress};
pub use derivation::{Derivation, DerivationError, OutputName, Outputs, StoreDerivation};
pub use hash::{HashParseError, Labelled, Sha256};
pub use nar::{Hashing, Leaf, Nar, NarError, NarNode, dump, dump_into, dump_tree, restore};
pub use path::{
    HASH_PART_LEN, HASH_PART_PATTERN, PathError, StoreDir, StoreName, StorePath, is_hash_part,
};
pub use references::{ReferenceScanner, scan_references};

/// Nix's name for the platform this was built for, such as `x86_64-linux`, which a derivation
/// built here names as its `system`.
pub fn system() -> String {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        os => os,
    };
    format!("{}-{os}", std::env::consts::ARCH)
}
