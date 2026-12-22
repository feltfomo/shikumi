//! where a candidate's own binary keeps what the bench reads of it. a candidate built from this
//! tree keeps it where the product's own crates say. one from before Shikumi's directories had
//! generations keeps it straight in the directories every generation shares, which only the bench
//! still reads. a job's directories are one candidate's.

use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};

use shikumi_outputs::Generations;
use shikumi_state::{Database, StateDir};

/// the state database of a candidate from before generations whose `XDG_STATE_HOME` is `state`, if
/// that's whose it is. a cold row's downloads are given to every candidate in this tree's own
/// database, so one of those beside it says nothing.
fn before(state: &Path) -> Option<PathBuf> {
    let database = state.join("shikumi").join("state.sqlite");
    database.exists().then_some(database)
}

/// the state database of the build whose `XDG_STATE_HOME` is `state`.
pub(crate) fn database(state: &Path) -> PathBuf {
    before(state).unwrap_or_else(|| StateDir::in_state_home(state).database())
}

/// the generations of the worktree at `worktree`.
pub(crate) fn generations(worktree: &Path) -> Generations {
    let own = Generations::for_worktree(worktree, NonZeroUsize::MIN);
    let before = worktree.join(".shikumi").join("roots");
    if !own.dir().exists() && before.exists() {
        Generations::new(before, NonZeroUsize::MIN)
    } else {
        own
    }
}

/// the sessions directory of the worktree at `worktree` whose builds' `XDG_CACHE_HOME` is `cache`.
pub(crate) fn sessions(cache: &Path, worktree: &Path) -> PathBuf {
    let before = cache.join("shikumi").join("outputs-v1");
    let own = shikumi_cache::CacheDir::in_home(cache);
    let cache = if !own.root().exists() && before.exists() {
        shikumi_cache::CacheDir::new(before)
    } else {
        own
    };
    shikumi_engine::Sessions::of(&cache, generations(worktree).dir()).dir
}

/// opens the copy at `copy` of the state database of the build whose `XDG_STATE_HOME` is `state`. a
/// database from before generations isn't one the state crate opens, so what the bench asks of it,
/// its outputs and its action index, is brought into a new one beside the copy.
pub(crate) fn open_copy(state: &Path, copy: &Path) -> Result<Database, String> {
    if before(state).is_none() {
        return Database::open(copy).map_err(|error| error.to_string());
    }
    let brought = shikumi_state::beside(copy, ".brought");
    let database = Database::open(&brought).map_err(|error| error.to_string())?;
    let bringing = || {
        let writing = rusqlite::Connection::open(&brought)?;
        writing.execute(
            "ATTACH DATABASE ?1 AS before",
            [copy.to_string_lossy().as_ref()],
        )?;
        writing.execute_batch(
            "INSERT INTO outputs (path, provenance, nar_hash, redistributable, family, home)
                 SELECT path, provenance, nar_hash, redistributable, family, home
                 FROM before.outputs;
             INSERT INTO actions (derivation, output, origin)
                 SELECT derivation, output, 0 FROM before.actions;",
        )
    };
    bringing().map_err(|error: rusqlite::Error| {
        format!(
            "reading {}, from before generations: {error}",
            copy.display()
        )
    })?;
    Ok(database)
}

/// removes what builds from before generations whose states were in `tree` left in the memory
/// filesystem at `memory`: each directory whose record beside it names one of those states.
pub(crate) fn sweep_before(memory: &Path, tree: &Path) -> Vec<String> {
    let user = memory.join(format!("shikumi-{}", rustix::process::getuid().as_raw()));
    let Ok(entries) = std::fs::read_dir(&user) else {
        return Vec::new();
    };
    let mut left = Vec::new();
    for entry in entries.flatten() {
        let record = entry.path();
        let Some(directory) = record.to_str().and_then(|path| path.strip_suffix(".for")) else {
            continue;
        };
        let names_ours = std::fs::read_to_string(&record)
            .is_ok_and(|text| text.lines().any(|line| Path::new(line).starts_with(tree)));
        if !names_ours {
            continue;
        }
        let removed = shikumi_tree::remove_tree(Path::new(directory))
            .and_then(|()| std::fs::remove_file(&record));
        if let Err(error) = removed {
            left.push(format!("{directory}: {error}"));
        }
    }
    left
}

#[cfg(test)]
mod tests {
    use super::*;

    // a candidate from before generations is read where it kept things, though the downloads a cold
    // row gives it left a database of this tree's beside its own. one of this tree is read where
    // the product says.
    #[test]
    fn a_candidate_is_read_where_its_own_binary_kept_things() {
        let directory = tempfile::tempdir().unwrap();
        let (state, worktree) = (directory.path().join("state"), directory.path().join("w"));
        std::fs::create_dir_all(state.join("shikumi")).unwrap();
        std::fs::create_dir_all(worktree.join(".shikumi/roots")).unwrap();
        let old = state.join("shikumi/state.sqlite");
        let writing = rusqlite::Connection::open(&old).unwrap();
        writing
            .execute_batch(
                "CREATE TABLE outputs (path TEXT, provenance INTEGER, nar_hash BLOB,
                     redistributable INTEGER, family TEXT, home INTEGER);
                 CREATE TABLE actions (derivation TEXT, output TEXT);
                 INSERT INTO actions VALUES ('0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-a.drv',
                     '0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-a');",
            )
            .unwrap();
        drop(writing);
        assert_eq!(database(&state), old);
        assert_eq!(
            generations(&worktree).dir(),
            worktree.join(".shikumi/roots")
        );
        let opened = open_copy(&state, &old).unwrap();
        let entries = opened.read(|read| read.action_entries()).unwrap();
        assert_eq!(entries.len(), 1);

        let own = |state: &Path| StateDir::in_state_home(state).database();
        drop(Database::open(&own(&state)).unwrap());
        assert_eq!(database(&state), old);
        let state = directory.path().join("another");
        drop(Database::open(&own(&state)).unwrap());
        assert_eq!(database(&state), own(&state));
        let roots = Generations::for_worktree(&worktree, NonZeroUsize::MIN);
        std::fs::create_dir_all(roots.dir()).unwrap();
        assert_eq!(generations(&worktree).dir(), roots.dir());
    }
}
