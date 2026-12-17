//! the declarations reference page, rendered from the vocabulary. `docs/reference/declarations.md`
//! is this page as tracked, and the gate's `declarations-reference` check fails when the two
//! differ.

use std::fmt::Write as _;

use crate::document::Code;
use crate::layer::{CATALOG, DECLARATION, MANIFEST};
use crate::vocabulary::{CONSTRUCTORS, Definition, Field, Key, Presence, Scalar, Type, names};

const INTRODUCTION: &str = "\
# Declarations reference

What a project's declaration and the repository's manifest may contain, and the finding codes the
checker reports. `shikumi registry reference` generates this page from the vocabulary the checker
checks with, so it can't describe anything else; regenerate it rather than editing it.
[The declarations capability page](../capabilities/declarations.md) says how declarations work.
";

// the text before a definition's table, naming each file, field and placeholder from its own
// definition.
fn before(definition: Definition) -> String {
    match definition {
        Definition::Declaration => format!(
            "\n## The declaration record\n\n\
             A project's `{}` returns `shikumi.project` applied to a record with these fields. A \
             field marked required has no default; one with a default takes it when it's absent. \
             `{}` stands for any identifier.\n\n",
            DECLARATION.name,
            Key::Identifier.placeholder()
        ),
        Definition::PackageLocation => format!(
            "\nEach namespace under `{}` is checked against the schema the manifest declares for \
             it, and a namespace without one is refused. A catalog package's location, the value of \
             a variable under `{}`, has these fields:\n\n",
            names::EXTENSIONS,
            names::ENV
        ),
        Definition::Manifest => format!(
            "\n## The manifest\n\n\
             `{}` at the repository root, a record or a function of `{}` returning one.\n\n",
            MANIFEST.name,
            MANIFEST.head()
        ),
        Definition::Catalog => format!(
            "\n## The catalog\n\n\
             `{}` in the directory the manifest names, a record or a function of `{}` returning \
             one. It names each package by its attribute path in the pinned nixpkgs, which Shikumi \
             resolves for each of the manifest's systems with the catalog's `{}` applied as its one \
             overlay. `{}` stands for the name of the nixpkgs attribute an entry replaces or \
             adds.\n\n",
            CATALOG.name,
            CATALOG.head(),
            names::OVERRIDES,
            Key::Attribute.placeholder()
        ),
    }
}

/// the page, as `shikumi registry reference` prints it.
pub fn page() -> String {
    let mut text = String::from(INTRODUCTION);
    for &definition in Definition::ALL {
        text.push_str(&before(definition));
        table(&mut text, &definition.record());
    }
    text.push_str(
        "\n## Types\n\n\
         The constructors in `shikumi.lib.types`, which extension schemas are written with.\n\n\
         | Constructor | Accepts |\n\
         | --- | --- |\n",
    );
    for scalar in Scalar::ALL {
        writeln!(text, "| `{}` | {} |", scalar.tag(), scalar.accepts()).unwrap();
    }
    for (constructor, accepts) in CONSTRUCTORS {
        writeln!(text, "| `{constructor}` | {accepts} |").unwrap();
    }
    text.push_str(
        "\nText, identifiers, paths, globs and JSON strings can't contain the repository's location \
         or refer to a store path, since the registry document carries neither.\n",
    );
    text.push_str("\n## Finding codes\n\n| Code | What it reports |\n| --- | --- |\n");
    for code in Code::ALL {
        writeln!(text, "| `{code}` | {} |", code.meaning()).unwrap();
    }
    wrapped(&text)
}

/// the widest a prose line of the page runs, the docs' width.
const WIDTH: usize = 100;

/// `text` with each prose line past [`WIDTH`] broken at its spaces, filling each line as far as it
/// goes. a table row or a heading can't break, so it stays whole.
fn wrapped(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let body = line.trim_end_matches('\n');
        if body.chars().count() <= WIDTH || body.starts_with('|') || body.starts_with('#') {
            out.push_str(line);
            continue;
        }
        let mut width = 0;
        for word in body.split(' ') {
            let length = word.chars().count();
            if width > 0 && width + 1 + length > WIDTH {
                out.push('\n');
                width = 0;
            } else if width > 0 {
                out.push(' ');
                width += 1;
            }
            out.push_str(word);
            width += length;
        }
        out.push_str(&line[body.len()..]);
    }
    out
}

fn table(text: &mut String, record: &Type) {
    text.push_str("| Field | Type | Presence | What it is |\n| --- | --- | --- | --- |\n");
    walk("", record, &mut |path, shown, field| {
        let presence = match &field.presence {
            Presence::Required => "required".to_owned(),
            Presence::Optional => "optional".to_owned(),
            Presence::Default(empty) => format!("default `{}`", empty.nix()),
        };
        writeln!(
            text,
            "| `{path}` | {shown} | {presence} | {} |",
            field.description.unwrap_or("")
        )
        .unwrap();
    });
}

// every field of a record, depth first in the record's order, with its path as the page writes it
// and its type as the page shows it. a record's fields follow it. so do the fields of the record
// each entry of an attribute set holds, under the key's placeholder, such as `<name>`.
fn walk(prefix: &str, ty: &Type, visit: &mut impl FnMut(&str, &str, &Field)) {
    let Type::Record(record) = ty else {
        return;
    };
    for (name, field) in record.fields() {
        let path = format!("{prefix}{name}");
        let (shown, inner) = match &field.ty {
            Type::Record(_) => ("record".to_owned(), Some((format!("{path}."), &field.ty))),
            Type::Attrs { key, element } if matches!(**element, Type::Record(_)) => (
                "attribute set of records".to_owned(),
                Some((format!("{path}.{}.", key.placeholder()), &**element)),
            ),
            other => (other.describe(), None),
        };
        visit(&path, &shown, field);
        if let Some((prefix, inner)) = inner {
            walk(&prefix, inner, visit);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // every definition the page has to render, named as the test reports it.
    fn definitions() -> Vec<(String, Type)> {
        Definition::ALL
            .iter()
            .map(|definition| (format!("{definition:?}"), definition.record()))
            .collect()
    }

    // each field of each definition whose row the page lacks: its path, type, presence and a
    // description, as the definition says them.
    fn missing_rows(page: &str) -> Vec<String> {
        let mut missing = Vec::new();
        for (name, definition) in definitions() {
            walk("", &definition, &mut |path, shown, field| {
                let row = format!("| `{path}` | {shown} |");
                let described = field
                    .description
                    .is_some_and(|description| page.contains(&format!("| {description} |")));
                if !page.contains(&row) || !described {
                    missing.push(format!("{name}: {path}"));
                }
            });
        }
        missing
    }

    // the gate compares the tracked page with the generator. this holds the generator to the
    // definitions, so a field the checker reads can't be left off the page.
    #[test]
    fn every_field_of_every_definition_has_a_row_with_its_description() {
        assert_eq!(missing_rows(&page()), Vec::<String>::new());
        for (name, definition) in definitions() {
            walk("", &definition, &mut |path, _, field| {
                assert!(
                    field.description.is_some(),
                    "{name}: {path} has no description"
                );
            });
        }
    }

    #[test]
    fn a_page_without_one_of_the_rows_is_caught() {
        let whole = page();
        for (removed, definition) in [
            ("| `projects` |", "Manifest: projects"),
            (
                "| `steps.<name>.after` |",
                "Declaration: steps.<name>.after",
            ),
        ] {
            let page: String = whole
                .lines()
                .filter(|line| !line.starts_with(removed))
                .map(|line| format!("{line}\n"))
                .collect();
            assert_eq!(missing_rows(&page), [definition]);
        }
    }

    // the page says how each file the layer reads is called, as the layer calls it.
    #[test]
    fn the_page_names_each_files_arguments_as_the_layer_offers_them() {
        let page = page();
        for file in [MANIFEST, DECLARATION, CATALOG] {
            let named = format!("`{}`", file.name);
            assert!(page.contains(&named), "{named}");
        }
        for file in [MANIFEST, CATALOG] {
            let head = format!("a function of `{}`", file.head());
            assert!(
                page.contains(&head),
                "the page doesn't say `{}` is {head}",
                file.name
            );
        }
    }

    #[test]
    fn every_code_has_a_row() {
        let page = page();
        for code in Code::ALL {
            assert!(page.contains(&format!("| `{code}` |")), "{code}");
        }
    }

    // a prose line past the width breaks at its spaces, each line filled as far as it goes, and a
    // table row stays whole however long.
    #[test]
    fn prose_wraps_at_the_width_and_tables_stay_whole() {
        let words = vec!["word"; 30].join(" ");
        let row = format!("| {words} |");
        let text = wrapped(&format!("{words}\n{row}\nshort\n"));
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0].len(), 99);
        assert_eq!(lines[1], ["word"; 10].join(" "));
        assert_eq!(&lines[2..], [row.as_str(), "short"]);
        assert!(
            page()
                .lines()
                .all(|line| line.len() <= WIDTH || line.starts_with('|'))
        );
    }
}
