//! which form a worktree's derivations last took. every derivation of a form changes together, as
//! when each came to start with `shikumi-witness`, so a build in a worktree another form built in
//! finds nothing of that worktree's to reuse. the worktree's own directory keeps the form's name,
//! for its first build of a new one to say why it was cold. an older Shikumi neither reads nor
//! writes it, so one used in turn with this one changes nothing here.

use std::io;
use std::path::{Path, PathBuf};

use shikumi_engine::Produced;
use shikumi_outputs::Generations;
use shikumi_trace::Outcome;

/// the form this Shikumi's derivations take. it changes when a change to how every derivation is
/// made leaves nothing built before reusable, and no directory generation starts for it.
const FORM: &str = "witnessed\n";

/// what a worktree's first build of a form says, where another form built there before.
pub(crate) const REMADE: &str = "this version of Shikumi has every build say what its sandbox \
     showed it, which changes every derivation, so nothing built here before was reused and this \
     build started cold; the builds after it don't";

/// whether a build that gave `units` started cold: it ran some, and reused no output an earlier
/// build gave. `is_node` says which units are nodes. a node is the same file in every form, so one
/// the store has already is nothing reused.
pub(crate) fn started_cold(units: &[Produced], is_node: impl Fn(usize) -> bool) -> bool {
    let mut ran = false;
    for (unit, produced) in units.iter().enumerate() {
        match produced.outcome {
            Outcome::Ran { .. } => ran = true,
            Outcome::Reused if !is_node(unit) => return false,
            Outcome::Reused | Outcome::Written | Outcome::Failed { .. } => {}
        }
    }
    ran
}

/// a worktree's record of its form.
#[derive(Debug, Clone)]
pub(crate) struct Form(PathBuf);

impl Form {
    pub(crate) fn of(worktree: &Path) -> Self {
        Self(shikumi_outputs::worktree_dir(worktree).join("form"))
    }

    /// whether the worktree has this form recorded. a record that can't be read is none.
    pub(crate) fn is_ours(&self) -> bool {
        std::fs::read(&self.0).is_ok_and(|form| form == FORM.as_bytes())
    }

    /// whether what `generations` keeps was built in another form. a worktree nothing was built in
    /// has nothing to lose.
    pub(crate) fn remakes(&self, generations: &Generations) -> bool {
        !self.is_ours() && generations.list().is_ok_and(|kept| !kept.is_empty())
    }

    /// records this form, once a build of it is rooted. a crash part way leaves another text, whose
    /// one cost is that the next build says it again.
    pub(crate) fn record(&self) -> io::Result<()> {
        if let Some(directory) = self.0.parent() {
            std::fs::create_dir_all(directory)?;
        }
        std::fs::write(&self.0, FORM)
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;

    use super::*;

    /// a worktree at `root` a build rooted a generation in, as either Shikumi's build leaves it.
    fn built_in(root: &Path) -> Generations {
        let generations = Generations::for_worktree(root, NonZeroUsize::MIN);
        std::fs::create_dir_all(generations.dir()).unwrap();
        std::os::unix::fs::symlink(
            "/nix/store/00000000000000000000000000000000-shikumi-roots",
            generations.dir().join("generation-1"),
        )
        .unwrap();
        assert_eq!(generations.list().unwrap().len(), 1, "the plant isn't one");
        generations
    }

    // a build of derivations finds the nodes an older form's build added, since a node's bytes
    // don't change with the form. it started cold all the same. one that reused what a unit ran
    // for, as from another worktree's build of this form, didn't.
    #[test]
    fn a_build_that_reused_only_nodes_started_cold() {
        let ran = Outcome::Ran {
            run: shikumi_trace::Run::Derivation,
            provenance: shikumi_trace::Provenance::Built,
        };
        let built = |outcomes: &[Outcome]| -> Vec<Produced> {
            outcomes
                .iter()
                .map(|&outcome| Produced {
                    output: shikumi_derivation::StorePath::from_base_name(
                        "00000000000000000000000000000000-unit",
                    )
                    .unwrap(),
                    outcome,
                    sent: 0,
                })
                .collect()
        };
        let second_is_a_node = |unit| unit == 1;
        assert!(started_cold(
            &built(&[ran, Outcome::Reused]),
            second_is_a_node
        ));
        assert!(started_cold(
            &built(&[ran, Outcome::Written]),
            second_is_a_node
        ));
        assert!(!started_cold(
            &built(&[Outcome::Reused, Outcome::Reused, ran]),
            second_is_a_node
        ));
        assert!(!started_cold(
            &built(&[Outcome::Reused, Outcome::Reused]),
            second_is_a_node
        ));
    }

    // only the first build of a form, in a worktree another form built in, has a cold start to
    // explain. a new worktree's first build has none, and nor does any build after.
    #[test]
    fn only_a_worktree_another_form_built_in_is_remade_and_once() {
        let new = tempfile::tempdir().unwrap();
        let none = Generations::for_worktree(new.path(), NonZeroUsize::MIN);
        assert!(!Form::of(new.path()).remakes(&none));
        let older = tempfile::tempdir().unwrap();
        let generations = built_in(older.path());
        let form = Form::of(older.path());
        assert!(form.remakes(&generations));
        form.record().unwrap();
        assert!(!form.remakes(&generations));
        std::fs::write(&form.0, "another").unwrap();
        assert!(form.remakes(&generations));
    }
}
