//! the generation of Shikumi's cache this binary belongs to: the name every directory of it is
//! under, so no binary of another generation reads or sweeps anything of it.
//! docs/architecture/roots-and-state.md#generations-of-shikumi says what a generation holds and
//! what every generation shares.

use std::path::{Path, PathBuf};

/// the generation's name, as a literal, so the names of the files that are its own are built from
/// it as they compile.
macro_rules! name {
    () => {
        "g2"
    };
}
pub(crate) use name;

/// the generation's directory in each place Shikumi keeps something of it. the binaries from before
/// there were generations kept theirs straight in those places, and visit no name like this one.
const NAME: &str = name!();

/// the number a database of this generation holds, which only a binary with the same one opens. it
/// changes when an older binary could misread the database or write it wrong, which starts another
/// generation. a change every older binary can work beside moves the schema's version alone.
pub(crate) const COMPATIBILITY: i32 = 2;

/// this generation's own directory in `place`, which every generation shares.
pub fn within(place: &Path) -> PathBuf {
    place.join(NAME)
}
