//! the toolchain directory's [`CLOSURE`] file: every store path the toolchain's tools reach, with
//! what each refers to. it's written where the toolchain is built, so a build asks no store for
//! them.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use shikumi_derivation::{StoreDir, StorePath};

use crate::RustError;

/// the file's name in the toolchain directory. it's what a derivation's `exportReferencesGraph`
/// writes: for each path a line with it, one with its deriver, which may be empty, one with how
/// many paths it refers to, and a line for each of those.
pub const CLOSURE: &str = "closure";

/// what each path of the toolchain at `root` refers to. a toolchain without the file is refused,
/// since nothing else tells a build what its tools need in the sandbox.
pub(crate) fn read(
    root: &Path,
    dir: &StoreDir,
) -> Result<BTreeMap<StorePath, BTreeSet<StorePath>>, RustError> {
    let path = root.join(CLOSURE);
    let text = std::fs::read_to_string(&path).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => RustError::Toolchain(format!(
            "{} is missing, and it's what says which store paths the tools need; a toolchain built \
             by this Shikumi's `rust-toolchain` has it",
            path.display()
        )),
        _ => RustError::io(&path)(error),
    })?;
    parse(&text, dir).map_err(|line| {
        RustError::Toolchain(format!(
            "{} isn't the references of store paths at line {line}",
            path.display()
        ))
    })
}

/// the registrations `text` holds, or the first line that isn't part of one.
fn parse(text: &str, dir: &StoreDir) -> Result<BTreeMap<StorePath, BTreeSet<StorePath>>, usize> {
    let mut lines = text.lines().zip(1..);
    let mut next = |after: usize| lines.next().ok_or(after);
    let mut closure = BTreeMap::new();
    let mut at = 0;
    while let Ok((path, line)) = next(at) {
        let path = dir.parse(path).map_err(|_| line)?;
        let (_deriver, line) = next(line + 1)?;
        let (count, line) = next(line + 1)?;
        let count: usize = count.parse().map_err(|_| line)?;
        at = line;
        let mut references = BTreeSet::new();
        for _ in 0..count {
            let (reference, line) = next(at + 1)?;
            references.insert(dir.parse(reference).map_err(|_| line)?);
            at = line;
        }
        closure.insert(path, references);
    }
    Ok(closure)
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "/nix/store/00000000000000000000000000000000-a";
    const B: &str = "/nix/store/11111111111111111111111111111111-b";

    #[test]
    fn each_path_reads_with_what_it_refers_to() {
        let dir = StoreDir::default();
        let text = format!("{A}\n\n2\n{A}\n{B}\n{B}\n{B}.drv\n0\n");
        let path = |text: &str| dir.parse(text).unwrap();
        assert_eq!(
            parse(&text, &dir).unwrap(),
            BTreeMap::from([
                (path(A), BTreeSet::from([path(A), path(B)])),
                (path(B), BTreeSet::new()),
            ])
        );
    }

    // a file cut short would leave a tool without a path it needs, which fails a compile far from
    // here, so it's refused at the line it ends on.
    #[test]
    fn a_file_cut_short_is_refused_where_it_ends() {
        let dir = StoreDir::default();
        assert_eq!(parse(&format!("{A}\n\n2\n{B}\n"), &dir), Err(5));
        assert_eq!(parse(&format!("{A}\n\nmany\n"), &dir), Err(3));
        assert_eq!(parse("not a path\n\n0\n", &dir), Err(1));
    }

    #[test]
    fn a_toolchain_with_no_closure_file_is_refused_naming_it() {
        let root = tempfile::tempdir().unwrap();
        let error = read(root.path(), &StoreDir::default()).unwrap_err();
        let missing = root.path().join(CLOSURE).display().to_string();
        assert!(error.to_string().contains(&missing), "{error}");
    }
}
