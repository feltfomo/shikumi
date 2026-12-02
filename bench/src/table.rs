//! a report's layout as a person reads it in a terminal: tables whose columns line up, and prose
//! wrapped to a terminal's width. the reports that print for a person lay out through this, so they
//! read alike and nothing runs off the screen when a pager cuts long lines.

/// which side of its column a cell keeps to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Align {
    Left,
    Right,
}

/// a table's columns, each a title and an alignment, and its rows of cells, one per column. it
/// renders each column padded to its widest cell, a rule under the header, two spaces between
/// columns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table {
    columns: Vec<(String, Align)>,
    rows: Vec<Vec<String>>,
}

impl Table {
    pub fn new(columns: &[(&str, Align)]) -> Self {
        Self {
            columns: columns
                .iter()
                .map(|(title, align)| ((*title).to_owned(), *align))
                .collect(),
            rows: Vec::new(),
        }
    }

    /// adds a row; a row with fewer cells than columns leaves the rest blank.
    pub fn row(&mut self, cells: Vec<String>) {
        self.rows.push(cells);
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// the table as lines, each ending in a newline, with no space at a line's end.
    pub fn render(&self) -> String {
        let width = |text: &str| text.chars().count();
        let widths: Vec<usize> = self
            .columns
            .iter()
            .enumerate()
            .map(|(at, (title, _))| {
                self.rows
                    .iter()
                    .filter_map(|row| row.get(at))
                    .map(|cell| width(cell))
                    .chain([width(title)])
                    .max()
                    .unwrap_or(0)
            })
            .collect();
        let line = |cells: &mut dyn Iterator<Item = &str>| {
            let mut out = String::new();
            for (at, ((_, align), cell)) in self.columns.iter().zip(cells).enumerate() {
                if at > 0 {
                    out.push_str("  ");
                }
                let pad = " ".repeat(widths[at].saturating_sub(width(cell)));
                match align {
                    Align::Left => {
                        out.push_str(cell);
                        out.push_str(&pad);
                    }
                    Align::Right => {
                        out.push_str(&pad);
                        out.push_str(cell);
                    }
                }
            }
            format!("{}\n", out.trim_end())
        };
        let mut out = line(&mut self.columns.iter().map(|(title, _)| title.as_str()));
        out.push_str(&line(
            &mut widths
                .iter()
                .map(|w| "-".repeat(*w))
                .collect::<Vec<_>>()
                .iter()
                .map(String::as_str),
        ));
        for row in &self.rows {
            out.push_str(&line(
                &mut (0..self.columns.len()).map(|at| row.get(at).map_or("", String::as_str)),
            ));
        }
        out
    }
}

/// nanoseconds as seconds, to the hundredth a reader needs.
pub fn seconds(ns: u64) -> String {
    format!("{:.2}", ns as f64 / 1e9)
}

/// where each report's terms are defined, which the report names at its foot so a reader can find
/// what a word it prints counts from the output itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Terms {
    Timeline,
    Comparison,
    Verdict,
}

impl Terms {
    pub const ALL: [Self; 3] = [Self::Timeline, Self::Comparison, Self::Verdict];

    /// the page under the repository's root that defines them.
    pub fn page(self) -> &'static str {
        match self {
            Self::Timeline | Self::Comparison => "docs/bench/readings.md",
            Self::Verdict => "docs/bench/bar.md",
        }
    }

    /// the heading of the page's section that defines them.
    pub fn section(self) -> &'static str {
        match self {
            Self::Timeline => "A build's timeline",
            Self::Comparison => "Each unit's compiler against Cargo's",
            Self::Verdict => "The verdict",
        }
    }

    /// the line a report ends with.
    pub fn line(self) -> String {
        format!(
            "\nWhat each term here counts is defined in {}, under \"{}\".\n",
            self.page(),
            self.section()
        )
    }
}

/// the width prose wraps to: inside the 100 columns a terminal is commonly given, with room for a
/// pager's margin.
pub const WIDTH: usize = 96;

/// `text` with each of its lines wrapped at spaces to [`WIDTH`], each line ending in a newline. a
/// word longer than the width, such as a path, stays whole on a line of its own.
pub fn wrap(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / WIDTH + 1);
    for line in text.lines() {
        let mut width = 0;
        for word in line.split(' ').filter(|word| !word.is_empty()) {
            let length = word.chars().count();
            if width > 0 && width + 1 + length > WIDTH {
                out.push('\n');
                width = 0;
            }
            if width > 0 {
                out.push(' ');
                width += 1;
            }
            out.push_str(word);
            width += length;
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // every row's columns start where the header's do, text kept to the left and numbers to the
    // right, whatever the cells' widths: a reader's eye runs down a column.
    #[test]
    fn every_column_lines_up_under_its_header() {
        let mut table = Table::new(&[("unit", Align::Left), ("wall (s)", Align::Right)]);
        table.row(vec!["jj_lib".to_owned(), "57.92".to_owned()]);
        table.row(vec![
            "a-much-longer-unit-name".to_owned(),
            "0.10".to_owned(),
        ]);
        let lines: Vec<String> = table.render().lines().map(str::to_owned).collect();
        assert_eq!(
            lines,
            [
                "unit                     wall (s)",
                "-----------------------  --------",
                "jj_lib                      57.92",
                "a-much-longer-unit-name      0.10",
            ]
        );
        let right_edge = lines[0].chars().count();
        assert!(lines.iter().all(|line| line.chars().count() == right_edge));
    }

    // prose a pager would cut at the screen's edge comes out in lines no wider than the width,
    // breaking only at spaces, its paragraphs kept apart and a word too long to fit kept whole.
    #[test]
    fn prose_wraps_inside_the_width_at_spaces() {
        let long = "the units that carry most of it ".repeat(10);
        let path = "x".repeat(WIDTH + 4);
        let wrapped = wrap(&format!("{long}\n\nthen {path} after"));
        assert!(
            wrapped
                .lines()
                .filter(|line| !line.contains(&path))
                .all(|line| line.chars().count() <= WIDTH),
            "{wrapped}"
        );
        assert_eq!(
            wrapped.split_whitespace().collect::<Vec<_>>(),
            format!("{long} then {path} after")
                .split_whitespace()
                .collect::<Vec<_>>()
        );
        assert!(wrapped.contains("\n\nthen\n"), "{wrapped}");
        assert!(wrapped.lines().any(|line| line == path), "{wrapped}");
    }

    // every section a report names for its terms is a heading on the page it names, so a heading
    // renamed or moved fails here rather than sending a reader nowhere.
    #[test]
    fn every_report_s_terms_name_a_section_that_exists() {
        for terms in Terms::ALL {
            let page = match terms.page() {
                "docs/bench/readings.md" => include_str!("../../docs/bench/readings.md"),
                "docs/bench/bar.md" => include_str!("../../docs/bench/bar.md"),
                other => panic!("{terms:?} names {other}, which this test doesn't read"),
            };
            assert!(
                page.lines().any(
                    |line| line.trim_start_matches('#').trim() == terms.section()
                        && line.starts_with('#')
                ),
                "{} has no heading {:?}",
                terms.page(),
                terms.section()
            );
        }
    }

    #[test]
    fn a_short_row_leaves_its_last_columns_blank() {
        let mut table = Table::new(&[("a", Align::Left), ("b", Align::Left)]);
        table.row(vec!["x".to_owned()]);
        assert_eq!(table.render().lines().last(), Some("x"));
    }
}
