//! what vouches for a binding. docs/architecture/provenance.md#bindings says what each origin may
//! be used for.

use shikumi_contract::Provenance;
use shikumi_derivation::StorePath;

shikumi_closed::closed_set! {
    /// what vouches for a binding, the least worth first. the column holds each one's place here,
    /// so the order is the schema's too.
    pub enum Origin (meaning: &'static str) {
        /// this machine produced or reused the output some way it can't vouch for.
        Asserted => { meaning: "this machine made or reused it some way it can't vouch for" },
        /// a daemon built the derivation, and nothing says it sandboxed the build, or one the build
        /// rests on. only an older Shikumi writes it.
        Unshown => { meaning: "built by a daemon, sandbox unshown" },
        /// a daemon built the derivation, the build said it ran sandboxed, and so did everything it
        /// was built from.
        Here => { meaning: "built here, in a sandbox the build itself reported" },
        /// a key the reading worktree trusts signed a statement that says so.
        Signed => { meaning: "signed by a key the reading worktree trusts" },
    }
}

impl Origin {
    /// what a binding with this origin is worth once what it was built from is counted, each input
    /// by its own worth. nothing is worth more than what it was built from. what no action made,
    /// such as a toolchain or a checked download, isn't among `inputs` and takes nothing away.
    pub fn resting_on(self, inputs: impl IntoIterator<Item = Self>) -> Self {
        inputs.into_iter().fold(self, Self::min)
    }

    /// what an output recorded with `provenance` is worth to what's built from it, by its record
    /// alone. an older Shikumi recorded every daemon's build as built, with nothing to say it was
    /// sandboxed, so that's all built shows.
    pub fn of_output(provenance: Provenance) -> Self {
        match provenance {
            Provenance::Asserted => Self::Asserted,
            Provenance::Built => Self::Unshown,
        }
    }
}

crate::held_by_place!(Origin);

/// what says "this action gave this output": the action's derivation, the content-addressed output,
/// and what vouches for that. the output's bytes prove themselves by their address, and nothing
/// but the origin vouches for the binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binding {
    pub derivation: StorePath,
    pub output: StorePath,
    pub origin: Origin,
}

#[cfg(test)]
mod tests {
    use super::*;

    // a binding is worth what the least of it is, whatever made it.
    #[test]
    fn nothing_is_worth_more_than_what_it_was_built_from() {
        use Origin::{Asserted, Here, Signed, Unshown};
        assert_eq!(Here.resting_on([]), Here);
        assert_eq!(Here.resting_on([Signed, Here]), Here);
        assert_eq!(Here.resting_on([Signed, Unshown]), Unshown);
        assert_eq!(Unshown.resting_on([Signed, Asserted, Here]), Asserted);
        assert_eq!(Asserted.resting_on([Signed]), Asserted);
    }

    // the page's table is the set's, row for row.
    #[test]
    fn the_provenance_page_has_every_origin() {
        let page = include_str!("../../../docs/architecture/provenance.md");
        for origin in Origin::ALL {
            let row = format!("| {origin:?} | {} |", origin.meaning());
            assert!(
                page.contains(&row),
                "docs/architecture/provenance.md lacks: {row}"
            );
        }
    }
}
