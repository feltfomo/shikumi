//! the flags a workspace's Cargo configs give every unit's rustc, resolved as Cargo 1.99.0 and
//! 1.100.0 resolve them (`src/compiler/build_context/target_info.rs`, `extra_args` and
//! `rustflags_from_target`), from the configs inside the workspace's repository alone. a flag
//! from anywhere else, a variable of the caller's or a config outside the repository, would put
//! the machine into every unit's action, so where Cargo would apply it, it's refused by name
//! rather than applied or dropped.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use shikumi_rust_builder::normalize;
use toml::{Table, Value};

use crate::RustError;

/// a variable of the caller's that sets rustflags, by what it applies to. Cargo's own two take the
/// place of every config's. the others are the config keys' variable forms, since every
/// `CARGO_<KEY>` is the config key `<key>` (`src/context/mod.rs`, `get_env`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Variable {
    Every,
    Build,
    /// `target.<key>.rustflags`, by the key as its variable writes it: upper case, with `-` and
    /// `.` as `_`.
    Target(String),
}

impl Variable {
    fn of(name: &str) -> Option<Self> {
        match name {
            "RUSTFLAGS" | "CARGO_ENCODED_RUSTFLAGS" => Some(Self::Every),
            "CARGO_BUILD_RUSTFLAGS" => Some(Self::Build),
            _ => name
                .strip_prefix("CARGO_TARGET_")
                .and_then(|rest| rest.strip_suffix("_RUSTFLAGS"))
                .map(|key| Self::Target(key.to_owned())),
        }
    }

    /// the refusal of the variable `name`, which this build would take its flags from.
    fn refused(name: &str) -> RustError {
        RustError::Workspace(format!(
            "{name} is set in the environment, which no unit's build sees: move its flags into \
             `build.rustflags` in the repository's .cargo/config.toml"
        ))
    }
}

/// one config file's rustflags: `build.rustflags`, and each `[target.<key>]` table's by its key.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct File {
    build: Option<Flags>,
    targets: BTreeMap<String, Flags>,
}

/// a rustflags value as a file writes it: a list, or a string Cargo splits on whitespace
/// (`src/context/de.rs`, `StringList`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Flags {
    List(Vec<String>),
    Split(Vec<String>),
}

/// the rustflags of every config Cargo reads, in the order Cargo merges their lists, the file it
/// reads last first. `merge_helper` in `src/context/config_value.rs` puts a later file's list
/// before what it merges into. a config outside `repository`, or a variable of the caller's, is
/// kept to be refused once a build would take flags from it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Configs {
    files: Vec<Config>,
    variables: Vec<(String, Variable)>,
    repository: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Config {
    path: PathBuf,
    file: File,
    outside: bool,
}

/// a config of Cargo's in `directory`: `config`, else `config.toml` (`src/context/mod.rs`,
/// `get_file_path`).
fn config_in(directory: &Path) -> Option<PathBuf> {
    ["config", "config.toml"]
        .into_iter()
        .map(|name| directory.join(name))
        .find(|path| path.is_file())
}

/// the directory a repository's configs have to be under. it's the nearest of `root`'s ancestors
/// that holds `.git`, a directory or a worktree's file, else `root`, the workspace's own.
pub(crate) fn repository(root: &Path) -> PathBuf {
    root.ancestors()
        .find(|directory| directory.join(".git").exists())
        .unwrap_or(root)
        .to_owned()
}

impl Configs {
    /// reads the configs Cargo reads from `cwd` up, then in `home`, and the variables in
    /// `environment` that set rustflags, refusing by name a variable that takes the place of every
    /// config's.
    pub(crate) fn read<'a>(
        cwd: &Path,
        home: &Path,
        repository: &Path,
        environment: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Result<Self, RustError> {
        let mut variables = Vec::new();
        for (name, _) in environment {
            match Variable::of(name) {
                Some(Variable::Every) => return Err(Variable::refused(name)),
                Some(variable) => variables.push((name.to_owned(), variable)),
                None => {}
            }
        }
        let mut walked: Vec<PathBuf> = cwd
            .ancestors()
            .filter_map(|directory| config_in(&directory.join(".cargo")))
            .collect();
        let home = normalize(home);
        if !cwd
            .ancestors()
            .any(|directory| normalize(&directory.join(".cargo")) == home)
            && let Some(config) = config_in(&home)
        {
            walked.push(config);
        }
        let mut files = Vec::new();
        for path in walked.into_iter().rev() {
            let file = read_file(&path)?;
            if file == File::default() {
                continue;
            }
            let outside = !normalize(&path).starts_with(normalize(repository));
            files.push(Config {
                path,
                file,
                outside,
            });
        }
        Ok(Self {
            files,
            variables,
            repository: repository.to_owned(),
        })
    }

    /// refuses the first variable `applies` says this build would take flags from.
    fn variable(&self, applies: impl Fn(&Variable) -> bool) -> Result<(), RustError> {
        match self
            .variables
            .iter()
            .find(|(_, variable)| applies(variable))
        {
            Some((name, _)) => Err(Variable::refused(name)),
            None => Ok(()),
        }
    }

    /// the flags every unit takes on `triple` whose `rustc --print cfg` is `cfg`, or none yet.
    /// they're the matching `[target]` tables' joined, the triple's then each `cfg(...)` key's in
    /// key order, else `build.rustflags`. that's Cargo's `extra_args`, with the keys sorted by
    /// `load_target_cfgs` in `src/context/target.rs`. a value from outside the repository is
    /// refused by name where Cargo would apply it, and only there.
    pub(crate) fn flags(
        &self,
        triple: &str,
        cfg: Option<&[(String, Option<String>)]>,
    ) -> Result<Vec<String>, RustError> {
        let mut keys: Vec<&str> = self
            .files
            .iter()
            .flat_map(|config| config.file.targets.keys().map(String::as_str))
            .filter(|key| key.starts_with("cfg("))
            .collect();
        keys.sort_unstable();
        keys.dedup();
        let named = triple.to_uppercase().replace(['-', '.'], "_");
        self.variable(|variable| *variable == Variable::Target(named.clone()))?;
        let mut flags = self.joined(&format!("target.{triple}.rustflags"), |file| {
            file.targets.get(triple)
        })?;
        if let Some(cfg) = cfg {
            for key in keys {
                if Expr::of_key(key).is_some_and(|expr| expr.matches(cfg)) {
                    flags.extend(self.joined(&format!("target.'{key}'.rustflags"), |file| {
                        file.targets.get(key)
                    })?);
                }
            }
        }
        if flags.is_empty() {
            self.variable(|variable| *variable == Variable::Build)?;
            flags = self.joined("build.rustflags", |file| file.build.as_ref())?;
        }
        Ok(flags)
    }

    /// one key's value across the files, as Cargo merges it. lists are joined in merge order. a
    /// string is split, and Cargo merges it with nothing else. a file outside the repository that
    /// sets it is refused, since this build would take its flags.
    fn joined(
        &self,
        key: &str,
        of: impl Fn(&File) -> Option<&Flags>,
    ) -> Result<Vec<String>, RustError> {
        let set: Vec<(&PathBuf, &Flags)> = self
            .files
            .iter()
            .filter_map(|config| of(&config.file).map(|flags| (config, flags)))
            .map(|(config, flags)| {
                if config.outside {
                    return Err(RustError::Workspace(format!(
                        "{} sets {key} outside the repository at {}, which Shikumi doesn't apply: \
                         move it into the repository's .cargo/config.toml",
                        config.path.display(),
                        self.repository.display()
                    )));
                }
                Ok((&config.path, flags))
            })
            .collect::<Result<_, _>>()?;
        match set.as_slice() {
            [(_, Flags::Split(flags))] => Ok(flags.clone()),
            set => set
                .iter()
                .map(|(path, flags)| match flags {
                    Flags::List(flags) => Ok(flags.clone()),
                    Flags::Split(_) => Err(RustError::Workspace(format!(
                        "{} sets {key} as a string, and another config sets it too, which Cargo \
                         merges only as lists: write each as a list",
                        path.display()
                    ))),
                })
                .collect::<Result<Vec<_>, _>>()
                .map(|lists| lists.concat()),
        }
    }
}

/// one config file's rustflags, refusing a file it includes, at any depth, that sets them, whose
/// place in Cargo's merge this doesn't follow.
fn read_file(path: &Path) -> Result<File, RustError> {
    let table = parse(path)?;
    let file = file_of(path, &table)?;
    follow_includes(path, &table, &mut |included| {
        if !included.is_file() {
            return Ok(None);
        }
        let table = parse(included)?;
        if file_of(included, &table)? != File::default() {
            return Err(RustError::Workspace(format!(
                "{} sets rustflags in a config {} includes, which Shikumi doesn't apply: set them \
                 in {} itself",
                included.display(),
                path.display(),
                path.display()
            )));
        }
        Ok(Some(table))
    })?;
    Ok(file)
}

/// walks the configs a Cargo config `table`, read from `path`, includes, and theirs in turn, as
/// Cargo 1.99.0 and 1.100.0 load them (`src/context/mod.rs`, `load_includes`, `include_paths`,
/// `ConfigInclude`). each is a string or a table's `path`, relative to the including config's
/// directory. `each` reads one and gives back its table to walk on, or none to stop there.
pub(crate) fn follow_includes<E>(
    path: &Path,
    table: &Table,
    each: &mut impl FnMut(&Path) -> Result<Option<Table>, E>,
) -> Result<(), E> {
    let Some(Value::Array(includes)) = table.get("include") else {
        return Ok(());
    };
    let directory = path.parent().unwrap_or(Path::new("/"));
    for include in includes {
        let named = match include {
            Value::String(named) => named,
            Value::Table(include) => match include.get("path") {
                Some(Value::String(named)) => named,
                _ => continue,
            },
            _ => continue,
        };
        let included = normalize(&directory.join(named));
        if let Some(table) = each(&included)? {
            follow_includes(&included, &table, each)?;
        }
    }
    Ok(())
}

fn parse(path: &Path) -> Result<Table, RustError> {
    let text = std::fs::read_to_string(path).map_err(RustError::io(path))?;
    text.parse::<Table>()
        .map_err(|error| RustError::Workspace(format!("{}: {error}", path.display())))
}

fn file_of(path: &Path, table: &Table) -> Result<File, RustError> {
    let flags = |value: &Value, key: &str| -> Result<Flags, RustError> {
        let wrong = || {
            RustError::Workspace(format!(
                "{}: {key} isn't a string or a list of strings",
                path.display()
            ))
        };
        match value {
            Value::String(text) => Ok(Flags::Split(
                text.split_whitespace().map(str::to_owned).collect(),
            )),
            Value::Array(items) => items
                .iter()
                .map(|item| item.as_str().map(str::to_owned).ok_or_else(wrong))
                .collect::<Result<_, _>>()
                .map(Flags::List),
            _ => Err(wrong()),
        }
    };
    let build = match table.get("build").and_then(|build| build.get("rustflags")) {
        Some(value) => Some(flags(value, "build.rustflags")?),
        None => None,
    };
    let mut targets = BTreeMap::new();
    if let Some(Value::Table(target)) = table.get("target") {
        for (key, entry) in target {
            if let Some(value) = entry.get("rustflags") {
                targets.insert(
                    key.clone(),
                    flags(value, &format!("target.{key}.rustflags"))?,
                );
            }
        }
    }
    Ok(File { build, targets })
}

/// a `cfg(...)` predicate as Cargo reads a `[target]` key (`cargo-platform`'s `CfgExpr`, which
/// Cargo 1.99.0 and 1.100.0 vendor at `crates/cargo-platform/src/cfg.rs`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Expr {
    Name(String),
    Value(String, String),
    All(Vec<Expr>),
    Any(Vec<Expr>),
    Not(Box<Expr>),
    True,
    False,
}

impl Expr {
    /// the predicate of a `cfg(...)` key. it's none for a key Cargo can't parse, which never
    /// matches.
    fn of_key(key: &str) -> Option<Self> {
        let inner = key.strip_prefix("cfg(")?.strip_suffix(')')?;
        let mut parser = Parser { rest: inner };
        let expr = parser.expr()?;
        parser.skip();
        parser.rest.is_empty().then_some(expr)
    }

    fn matches(&self, cfg: &[(String, Option<String>)]) -> bool {
        match self {
            Self::Name(name) => cfg.iter().any(|(n, v)| n == name && v.is_none()),
            Self::Value(name, value) => cfg
                .iter()
                .any(|(n, v)| n == name && v.as_deref() == Some(value)),
            Self::All(all) => all.iter().all(|expr| expr.matches(cfg)),
            Self::Any(any) => any.iter().any(|expr| expr.matches(cfg)),
            Self::Not(expr) => !expr.matches(cfg),
            Self::True => true,
            Self::False => false,
        }
    }
}

/// a recursive-descent reader of the grammar `cargo-platform` parses: an identifier, `name =
/// "value"`, `all(...)`, `any(...)`, `not(...)`, `true` and `false`. written here rather than
/// taken as a crate, since it's a few dozen lines and nothing else in the tree needs it.
struct Parser<'a> {
    rest: &'a str,
}

impl Parser<'_> {
    fn skip(&mut self) {
        self.rest = self.rest.trim_start();
    }

    fn eat(&mut self, token: char) -> bool {
        self.skip();
        match self.rest.strip_prefix(token) {
            Some(rest) => {
                self.rest = rest;
                true
            }
            None => false,
        }
    }

    fn ident(&mut self) -> Option<&str> {
        self.skip();
        let end = self
            .rest
            .find(|c: char| !(c.is_alphanumeric() || c == '_'))
            .unwrap_or(self.rest.len());
        let (ident, rest) = self.rest.split_at(end);
        let first = ident.chars().next()?;
        if !(first.is_alphabetic() || first == '_') {
            return None;
        }
        self.rest = rest;
        Some(ident)
    }

    fn string(&mut self) -> Option<String> {
        self.skip();
        let rest = self.rest.strip_prefix('"')?;
        let end = rest.find('"')?;
        self.rest = &rest[end + 1..];
        Some(rest[..end].to_owned())
    }

    fn list(&mut self) -> Option<Vec<Expr>> {
        if !self.eat('(') {
            return None;
        }
        let mut list = Vec::new();
        loop {
            if self.eat(')') {
                return Some(list);
            }
            list.push(self.expr()?);
            if !self.eat(',') {
                return self.eat(')').then_some(list);
            }
        }
    }

    fn expr(&mut self) -> Option<Expr> {
        let ident = self.ident()?.to_owned();
        self.skip();
        match ident.as_str() {
            "all" if self.rest.starts_with('(') => self.list().map(Expr::All),
            "any" if self.rest.starts_with('(') => self.list().map(Expr::Any),
            "not" if self.rest.starts_with('(') => {
                let mut list = self.list()?;
                (list.len() == 1).then(|| Expr::Not(Box::new(list.remove(0))))
            }
            "true" => Some(Expr::True),
            "false" => Some(Expr::False),
            _ if self.eat('=') => self.string().map(|value| Expr::Value(ident, value)),
            _ => Some(Expr::Name(ident)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Vec<(String, Option<String>)> {
        vec![
            ("unix".to_owned(), None),
            ("target_os".to_owned(), Some("linux".to_owned())),
            ("target_arch".to_owned(), Some("x86_64".to_owned())),
        ]
    }

    fn write(root: &Path, path: &str, text: &str) {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn a_cfg_key_matches_as_cargo_reads_it() {
        let cfg = cfg();
        for (key, matches) in [
            ("cfg(all())", true),
            ("cfg(any())", false),
            ("cfg(unix)", true),
            ("cfg(windows)", false),
            ("cfg(target_os = \"linux\")", true),
            ("cfg(all(unix, not(target_arch = \"aarch64\")))", true),
            ("cfg(any(windows, target_os=\"macos\"))", false),
            ("cfg(true)", true),
            ("cfg(not(true))", false),
            ("cfg(all(unix,))", true),
            ("cfg(unix", false),
            ("cfg(not(unix, windows))", false),
        ] {
            assert_eq!(
                Expr::of_key(key).is_some_and(|expr| expr.matches(&cfg)),
                matches,
                "{key}"
            );
        }
    }

    // the target tables take the place of `build.rustflags`, the triple's before each cfg key's in
    // key order, and each key's lists join with the file Cargo reads last first.
    #[test]
    fn the_flags_are_the_target_tables_joined_else_the_build_s() {
        let root = tempfile::tempdir().unwrap();
        let (repo, ws) = (root.path().join("repo"), root.path().join("repo/ws"));
        write(
            &repo,
            ".cargo/config.toml",
            "[build]\nrustflags = [\"-Cbuild\"]\n\
             [target.'cfg(unix)']\nrustflags = [\"--cfg\", \"outer\"]\n",
        );
        write(
            &ws,
            ".cargo/config.toml",
            "[target.'cfg(all())']\nrustflags = [\"--cfg\", \"all\"]\n\
             [target.'cfg(unix)']\nrustflags = [\"--cfg\", \"inner\"]\n\
             [target.x86_64-unknown-linux-gnu]\nrustflags = \"-Ctriple  -Cx\"\n",
        );
        let configs =
            Configs::read(&ws, &root.path().join("home"), &repo, std::iter::empty()).unwrap();
        let cfg = cfg();
        assert_eq!(
            configs
                .flags("x86_64-unknown-linux-gnu", Some(&cfg))
                .unwrap(),
            [
                "-Ctriple", "-Cx", "--cfg", "all", "--cfg", "outer", "--cfg", "inner"
            ]
        );
        assert_eq!(
            configs.flags("aarch64-unknown-linux-gnu", None).unwrap(),
            ["-Cbuild"]
        );
    }

    // a flag from the caller's variables or a config outside the repository that this build would
    // take is refused, naming where it's set, and a config outside that sets none is read as Cargo
    // reads it.
    #[test]
    fn rustflags_from_outside_the_repository_are_refused_by_name() {
        let root = tempfile::tempdir().unwrap();
        let (repo, home) = (root.path().join("repo"), root.path().join("home"));
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        write(
            &repo,
            ".cargo/config.toml",
            "[build]\nrustflags = [\"-Cx\"]\n",
        );
        assert_eq!(
            Configs::read(&repo, &home, &repo, std::iter::empty())
                .unwrap()
                .flags("t", None)
                .unwrap(),
            ["-Cx"]
        );
        let triple = "x86_64-unknown-linux-gnu";
        let flags = |environment: &[(&str, &str)]| {
            Configs::read(&repo, &home, &repo, environment.iter().copied())
                .and_then(|configs| configs.flags(triple, Some(&cfg())))
        };
        for name in ["RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS"] {
            let error = Configs::read(&repo, &home, &repo, [(name, "")]).unwrap_err();
            assert!(error.to_string().starts_with(name), "{error}");
        }
        for name in [
            "CARGO_BUILD_RUSTFLAGS",
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS",
        ] {
            let error = flags(&[(name, "")]).unwrap_err();
            assert!(error.to_string().starts_with(name), "{error}");
        }
        assert_eq!(
            flags(&[("CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS", "")]).unwrap(),
            ["-Cx"]
        );
        write(root.path(), ".cargo/config.toml", "[net]\noffline = true\n");
        assert_eq!(flags(&[]).unwrap(), ["-Cx"]);
        write(
            root.path(),
            ".cargo/config.toml",
            "[target.'cfg(all())']\nrustflags = [\"-Cy\"]\n",
        );
        let error = flags(&[]).unwrap_err();
        assert!(
            error
                .to_string()
                .contains(&root.path().join(".cargo/config.toml").display().to_string()),
            "{error}"
        );
        std::fs::remove_file(root.path().join(".cargo/config.toml")).unwrap();
        write(&home, "config.toml", "[build]\nrustflags = \"-Cz\"\n");
        let error = flags(&[]).unwrap_err();
        assert!(error.to_string().contains("home/config.toml"), "{error}");
    }

    // a config outside the repository is refused only for flags Cargo would give this build: a
    // table for another target is read as Cargo reads it, and a matching one is refused by name.
    #[test]
    fn outside_rustflags_are_refused_only_where_cargo_would_apply_them() {
        let root = tempfile::tempdir().unwrap();
        let (repo, home) = (root.path().join("repo"), root.path().join("home"));
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        write(
            &repo,
            ".cargo/config.toml",
            "[build]\nrustflags = [\"-Cx\"]\n",
        );
        write(
            root.path(),
            ".cargo/config.toml",
            "[target.aarch64-unknown-linux-gnu]\nrustflags = [\"-Cy\"]\n\
             [target.'cfg(windows)']\nrustflags = [\"-Cw\"]\n",
        );
        let cfg = cfg();
        let configs = Configs::read(&repo, &home, &repo, std::iter::empty()).unwrap();
        assert_eq!(
            configs
                .flags("x86_64-unknown-linux-gnu", Some(&cfg))
                .unwrap(),
            ["-Cx"]
        );
        write(
            root.path(),
            ".cargo/config.toml",
            "[target.'cfg(unix)']\nrustflags = [\"-Cy\"]\n",
        );
        let error = Configs::read(&repo, &home, &repo, std::iter::empty())
            .and_then(|configs| configs.flags("x86_64-unknown-linux-gnu", Some(&cfg)))
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains(&root.path().join(".cargo/config.toml").display().to_string()),
            "{error}"
        );
    }

    // Cargo follows an included config's own includes, so rustflags two includes deep are
    // refused as one include deep are.
    #[test]
    fn rustflags_two_includes_deep_are_refused() {
        let root = tempfile::tempdir().unwrap();
        let (repo, home) = (root.path().join("repo"), root.path().join("home"));
        write(&repo, ".cargo/config.toml", "include = [\"one.toml\"]\n");
        write(&repo, ".cargo/one.toml", "include = [\"two.toml\"]\n");
        write(
            &repo,
            ".cargo/two.toml",
            "[build]\nrustflags = [\"-Cdeep\"]\n",
        );
        let error = Configs::read(&repo, &home, &repo, std::iter::empty())
            .and_then(|configs| configs.flags("t", None))
            .unwrap_err();
        assert!(error.to_string().contains("two.toml"), "{error}");
    }

    #[test]
    fn a_repository_is_the_nearest_ancestor_holding_git_else_the_workspace() {
        let root = tempfile::tempdir().unwrap();
        let ws = root.path().join("repo/a/ws");
        std::fs::create_dir_all(&ws).unwrap();
        assert_eq!(repository(&ws), ws);
        std::fs::write(root.path().join("repo/.git"), "gitdir: elsewhere\n").unwrap();
        assert_eq!(repository(&ws), root.path().join("repo"));
    }

    #[test]
    fn rustflags_in_an_included_config_are_refused_and_a_string_merged_with_others_too() {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        let home = root.path().join("home");
        write(&repo, ".cargo/config.toml", "include = [\"more.toml\"]\n");
        write(
            &repo,
            ".cargo/more.toml",
            "[build]\nrustflags = [\"-Cx\"]\n",
        );
        let error = Configs::read(&repo, &home, &repo, std::iter::empty()).unwrap_err();
        assert!(error.to_string().contains("more.toml"), "{error}");
        write(
            &repo,
            ".cargo/config.toml",
            "[build]\nrustflags = \"-Ca\"\n",
        );
        write(
            &repo,
            "ws/.cargo/config.toml",
            "[build]\nrustflags = [\"-Cb\"]\n",
        );
        let configs = Configs::read(&repo.join("ws"), &home, &repo, std::iter::empty()).unwrap();
        assert!(configs.flags("t", None).is_err());
    }
}
