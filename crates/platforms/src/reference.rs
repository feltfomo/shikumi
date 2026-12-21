//! the matrix's tables of names, generated from the closed sets the result is made of into a marked
//! block of [`PAGE_PATH`], so the page's tables are those sets and nothing else.

use std::fmt::Write as _;

use crate::report::{Check, DaemonMode, Outcome};

pub(crate) const PAGE_PATH: &str = "docs/capabilities/testing.md";
const BEGIN: &str = "<!-- shikumi-platform reference --write . generates what follows -->\n";
const END: &str = "<!-- shikumi-platform reference ends -->\n";

fn table(block: &mut String, rows: impl Iterator<Item = (&'static str, &'static str)>) {
    block.push_str("\n| Name | Meaning |\n| --- | --- |\n");
    for (name, meaning) in rows {
        let _ = writeln!(block, "| `{name}` | {meaning} |");
    }
}

/// the generated block, its markers included.
pub(crate) fn block() -> String {
    let mut block = String::from(BEGIN);
    block.push_str("\nThe checks, one step each:\n");
    table(
        &mut block,
        Check::ALL
            .iter()
            .map(|check| (check.as_str(), check.meaning())),
    );
    block.push_str("\nThe fault each check's fault boot plants:\n");
    block.push_str("\n| Check | Fault |\n| --- | --- |\n");
    for check in Check::ALL {
        let _ = writeln!(block, "| `{}` | {} |", check.as_str(), check.fault());
    }
    block.push_str("\nThe daemon's modes:\n");
    table(
        &mut block,
        DaemonMode::ALL
            .iter()
            .map(|mode| (mode.as_str(), mode.meaning())),
    );
    block.push_str("\nHow a check ends:\n");
    table(
        &mut block,
        Outcome::ALL
            .iter()
            .map(|outcome| (outcome.as_str(), outcome.meaning())),
    );
    block.push('\n');
    block.push_str(END);
    block
}

/// `page` with its block replaced by the generated one, or none when it has no block.
pub(crate) fn regenerate(page: &str) -> Option<String> {
    let start = page.find(BEGIN)?;
    let end = page[start..].find(END)? + start + END.len();
    Some(format!("{}{}{}", &page[..start], block(), &page[end..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tracked_block_is_the_generated_one() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(PAGE_PATH);
        let tracked = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));
        assert!(
            regenerate(&tracked).as_deref() == Some(tracked.as_str()),
            "{PAGE_PATH}'s generated block is stale or missing; run `shikumi-platform reference --write .` from the repository's root"
        );
    }

    // every name of every set is a row, so a variant added without its row fails here.
    #[test]
    fn every_name_has_its_row() {
        let block = block();
        let names = Check::ALL
            .iter()
            .map(|c| (c.as_str(), c.meaning()))
            .chain(DaemonMode::ALL.iter().map(|m| (m.as_str(), m.meaning())))
            .chain(Outcome::ALL.iter().map(|o| (o.as_str(), o.meaning())));
        for (name, meaning) in names {
            assert!(
                block.contains(&format!("| `{name}` | {meaning} |")),
                "{name} has no row"
            );
        }
        for check in Check::ALL {
            assert!(
                block.contains(&format!("| `{}` | {} |", check.as_str(), check.fault())),
                "{check} has no fault row"
            );
        }
    }

    #[test]
    fn a_page_without_the_markers_isn_t_regenerated() {
        assert_eq!(regenerate("# a page\n"), None);
        let page = format!("before\n{BEGIN}stale\n{END}after\n");
        assert_eq!(
            regenerate(&page),
            Some(format!("before\n{}after\n", block()))
        );
    }
}
