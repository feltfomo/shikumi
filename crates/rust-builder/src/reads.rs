//! what a unit read of its package's source, as the builder records it in the unit's output and
//! the backend reads it back. a compile's come from rustc's dep-info, and a build script's are its
//! declared paths kept relative to its package.

use std::path::{Component, Path, PathBuf};

/// the file in a compile's output that names, one a line and sorted, what rustc read of the
/// package's source, relative to the source's root. a line that's an absolute path is something
/// the compile read that can't be named inside the source, a file outside it and outside the
/// store, or the source's own path, through a variable whose value names it. such a compile's
/// output depends on more than the files it read, so it stands for no other action.
pub const SOURCE_READS: &str = "source-reads";

/// what a compile read of its source, as [`SOURCE_READS`] holds it, from the `dep_info` rustc
/// wrote. the source is the store path `source`, read through the link at `link`, and `store` is
/// the store's directory. rustc names each file by the path it opened, so a file is read through
/// the link, through the store path, as `CARGO_MANIFEST_DIR` names it, or through either with
/// `..` in it. a file in another store path is one of the unit's other inputs, which its key
/// names. rustc writes each file as a rule of its own, `path:`, with a space escaped as `\ ` and
/// nothing else escaped, and doesn't take out `..`, and each variable it read as
/// `# env-dep:NAME=VALUE` (`write_out_deps`, `rustc_interface/src/passes.rs`, at 1.99.0 and
/// 1.100.0).
pub fn source_reads(dep_info: &str, link: &Path, source: &Path, store: &Path) -> String {
    let mut reads = Vec::new();
    let named = source.to_string_lossy();
    for line in dep_info.lines() {
        if let Some(variable) = line.strip_prefix("# env-dep:") {
            if variable.contains(named.as_ref()) {
                reads.push(named.clone().into_owned());
            }
            continue;
        }
        let Some(path) = line.strip_suffix(':') else {
            continue;
        };
        if path.is_empty() || path.starts_with('#') || path.contains(": ") {
            continue;
        }
        let raw = PathBuf::from(path.replace("\\ ", " "));
        let path = normalize(&raw);
        let within = path
            .strip_prefix(link)
            .or_else(|_| path.strip_prefix(source))
            .ok()
            .map(Path::to_owned);
        match within {
            Some(rel) if placed(&raw, &source.join(&rel)) => {
                if let Some(rel) = rel.to_str().filter(|rel| !rel.is_empty()) {
                    reads.push(rel.to_owned());
                }
            }
            None if path.starts_with(store) && !path.starts_with(source) => {}
            _ => reads.push(path.to_string_lossy().into_owned()),
        }
    }
    reads.sort_unstable();
    reads.dedup();
    let mut out = String::new();
    for read in reads {
        out.push_str(&read);
        out.push('\n');
    }
    out
}

/// whether the file rustc opened at `raw` is the one at `inside`, where taking `raw`'s `..` out
/// lexically put it. they differ only when a `..` follows a symlink to a directory, which then
/// leads somewhere else, so a path without one is taken as it is.
fn placed(raw: &Path, inside: &Path) -> bool {
    if !raw.components().any(|part| part == Component::ParentDir) {
        return true;
    }
    match (std::fs::canonicalize(raw), std::fs::canonicalize(inside)) {
        (Ok(opened), Ok(named)) => opened == named,
        _ => false,
    }
}

/// what [`SOURCE_READS`] holds, path by path. each is a path relative to the source's root, or an
/// absolute one the compile read that the source can't name.
pub fn read_source_reads(text: &str) -> impl Iterator<Item = &str> {
    text.lines().filter(|line| !line.is_empty())
}

/// `path` with `.` and `..` taken out, without touching the disk.
pub fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// `path` relative to `base`, both absolute, with `..` where it's outside it, taken out lexically.
pub fn relative(base: &Path, path: &Path) -> PathBuf {
    let (base, path) = (normalize(base), normalize(path));
    let shared = base
        .components()
        .zip(path.components())
        .take_while(|(a, b)| a == b)
        .count();
    let mut relative = PathBuf::new();
    for _ in base.components().skip(shared) {
        relative.push("..");
    }
    relative.extend(path.components().skip(shared));
    relative
}

/// an absolute `path` inside the store path that holds `manifest`, a package's directory there,
/// as a path relative to that directory. none for a relative path, or one anywhere else. `store`
/// is the store directory.
pub fn relative_within(path: &Path, manifest: &Path, store: &Path) -> Option<String> {
    if !path.is_absolute() {
        return None;
    }
    let inside = manifest.strip_prefix(store).ok()?;
    let root = store.join(inside.components().next()?);
    if !normalize(path).starts_with(&root) {
        return None;
    }
    let relative = relative(manifest, path);
    let relative = relative.to_str()?;
    Some(if relative.is_empty() {
        ".".to_owned()
    } else {
        relative.to_owned()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// a store directory holding a package's source, and a working directory linking it as the
    /// builder does, with `files` in the source.
    struct Laid {
        _directory: tempfile::TempDir,
        store: PathBuf,
        source: PathBuf,
        link: PathBuf,
    }

    fn laid(files: &[&str]) -> Laid {
        let directory = tempfile::tempdir().unwrap();
        let store = directory.path().join("store");
        let source = store.join("abc-a-source");
        for file in files {
            let path = source.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "x").unwrap();
        }
        let link = directory.path().join("build/source");
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&source, &link).unwrap();
        Laid {
            _directory: directory,
            store,
            source,
            link,
        }
    }

    fn reads_of(laid: &Laid, rules: &[String], env: &[&str]) -> String {
        let mut dep_info = String::from("/build/rustc-out/a.d: x\n\n");
        for rule in rules {
            dep_info.push_str(&format!("{rule}:\n"));
        }
        for variable in env {
            dep_info.push_str(&format!("# env-dep:{variable}\n"));
        }
        source_reads(&dep_info, &laid.link, &laid.source, &laid.store)
    }

    // the shape rustc 1.99.0 and 1.100.0 write is the output's rule, then a rule per file read,
    // then the environment it read. a file is the same read whichever path rustc opened it by,
    // through the link, through the store path `CARGO_MANIFEST_DIR` names, or with `..` in
    // either. a file in another store path, such as one a build script generated, is another
    // input's.
    #[test]
    fn a_compile_s_reads_are_its_source_s_files_by_any_path_rustc_opened() {
        let laid = laid(&[
            "a/src/lib.rs",
            "a/src/my mod.rs",
            "a/data/x.txt",
            "a/data.txt",
        ]);
        let (link, source) = (laid.link.display(), laid.source.display());
        let reads = reads_of(
            &laid,
            &[
                format!("{link}/a/src/lib.rs"),
                format!("{link}/a/src/my\\ mod.rs"),
                format!("{}/x-run/out/gen.rs", laid.store.display()),
                format!("{link}/a/src/../data/x.txt"),
                format!("{source}/a/data.txt"),
                format!("{source}/a/src/../src/lib.rs"),
            ],
            &["CARGO_PKG_NAME=a"],
        );
        assert_eq!(
            reads,
            "a/data.txt\na/data/x.txt\na/src/lib.rs\na/src/my mod.rs\n"
        );
        assert_eq!(
            read_source_reads(&reads).collect::<Vec<_>>(),
            [
                "a/data.txt",
                "a/data/x.txt",
                "a/src/lib.rs",
                "a/src/my mod.rs"
            ]
        );
    }

    // what the source can't name is kept as an absolute path, which no compile's record holds,
    // such as a file outside the store, a `..` that a symlinked directory takes somewhere else
    // than its lexical reading, and the source's own path read through a variable such as
    // `CARGO_MANIFEST_DIR`, whose value moves with every edit while the key stands it in.
    #[test]
    fn a_read_the_source_can_t_name_is_kept_whole() {
        let laid = laid(&["a/src/lib.rs", "b/inner/z.rs", "b/y.rs", "a/y.rs"]);
        std::os::unix::fs::symlink(laid.source.join("b/inner"), laid.source.join("a/linked"))
            .unwrap();
        let (link, source) = (laid.link.display(), laid.source.display());
        let reads = |rule: String, env: &[&str]| {
            reads_of(&laid, &[format!("{link}/a/src/lib.rs"), rule], env)
        };
        let outside = reads("/etc/hostname".to_owned(), &[]);
        assert_eq!(outside, "/etc/hostname\na/src/lib.rs\n");
        // `a/linked/../y.rs` is `a/y.rs` read lexically and `b/y.rs` opened.
        let through = reads(format!("{link}/a/linked/../y.rs"), &[]);
        assert!(
            through.lines().any(|line| line.starts_with('/')),
            "a `..` past a symlinked directory was taken lexically: {through}"
        );
        let manifest = format!("CARGO_MANIFEST_DIR={source}/a");
        let named = reads(format!("{link}/a/src/lib.rs"), &[&manifest]);
        assert_eq!(named, format!("{source}\na/src/lib.rs\n"));
        let other = reads(format!("{link}/a/src/lib.rs"), &["CARGO_PKG_NAME=a"]);
        assert_eq!(other, "a/src/lib.rs\n");
    }

    #[test]
    fn a_declared_path_in_the_source_is_kept_relative_to_the_package() {
        let (manifest, store) = (
            Path::new("/nix/store/abc-a-source/crates/a"),
            Path::new("/nix/store"),
        );
        let relative = |path: &str| relative_within(Path::new(path), manifest, store);
        assert_eq!(
            relative("/nix/store/abc-a-source/crates/a/build.rs").as_deref(),
            Some("build.rs")
        );
        assert_eq!(
            relative("/nix/store/abc-a-source/proto/x.proto").as_deref(),
            Some("../../proto/x.proto")
        );
        assert_eq!(
            relative("/nix/store/abc-a-source").as_deref(),
            Some("../..")
        );
        assert_eq!(relative("/usr/include/z.h"), None);
        assert_eq!(relative("/nix/store/def-other/x"), None);
        assert_eq!(relative("build.rs"), None);
    }
}
