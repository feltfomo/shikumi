//! a library's reach node: the file that names what a compile reading the library needs beside
//! the library itself, so a unit's action names only its direct libraries and the builder finds
//! the rest when it runs. a node names the direct libraries of its own library and their nodes,
//! never everything below, so it costs what a library's direct dependencies cost, and its store
//! path, which refers to each path it names, stands for every library under it.
//!
//! the backend writes a node and the builder reads it, both through [`Node`], one line per entry.

/// what a node names: libraries a compile reads at their named paths, build script runs whose
/// search paths a link takes, and the nodes of the libraries it names.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Node {
    /// each library, as the path rustc is given it at, named for its unit, and the store path
    /// that path shows.
    pub libraries: Vec<(String, String)>,
    /// each build script run whose recorded search paths a link takes, by store path.
    pub searched: Vec<String>,
    /// the nodes of the libraries it names, by store path.
    pub nodes: Vec<String>,
}

const LIBRARY: &str = "library";
const SEARCH: &str = "search";
const NODE: &str = "node";

/// why `word` can't stand in a node's line and be read back as itself, if it can't: it has to be
/// an absolute path with no whitespace in it, since a line is its words split by single spaces.
fn refused(word: &str) -> Option<&'static str> {
    if !word.starts_with('/') {
        Some("isn't an absolute path")
    } else if word.contains(char::is_whitespace) {
        Some("holds whitespace")
    } else {
        None
    }
}

impl Node {
    /// the node's file, or the first entry that couldn't be read back from it.
    pub fn render(&self) -> Result<String, String> {
        let words = self
            .libraries
            .iter()
            .flat_map(|(named, path)| [named, path])
            .chain(&self.searched)
            .chain(&self.nodes);
        if let Some((bad, why)) = words
            .into_iter()
            .find_map(|word| Some((word, refused(word)?)))
        {
            return Err(format!("a node can't name {bad:?}, which {why}"));
        }
        let mut text = String::with_capacity(
            self.libraries
                .iter()
                .map(|(named, path)| LIBRARY.len() + named.len() + path.len() + 3)
                .chain(
                    self.searched
                        .iter()
                        .map(|path| SEARCH.len() + path.len() + 2),
                )
                .chain(self.nodes.iter().map(|path| NODE.len() + path.len() + 2))
                .sum(),
        );
        let mut line = |words: &[&str]| {
            for (at, word) in words.iter().enumerate() {
                if at > 0 {
                    text.push(' ');
                }
                text.push_str(word);
            }
            text.push('\n');
        };
        for (named, path) in &self.libraries {
            line(&[LIBRARY, named, path]);
        }
        for path in &self.searched {
            line(&[SEARCH, path]);
        }
        for path in &self.nodes {
            line(&[NODE, path]);
        }
        Ok(text)
    }

    /// reads what [`Node::render`] wrote, and nothing else: every line ends in a newline, and
    /// every word after its first is a word `render` would write.
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut node = Self::default();
        if !text.is_empty() && !text.ends_with('\n') {
            return Err("a node's last line doesn't end".to_owned());
        }
        for line in text.split_terminator('\n') {
            let mut words = line.split(' ');
            let word = |word: Option<&str>| {
                word.filter(|word| refused(word).is_none())
                    .map(str::to_owned)
                    .ok_or_else(|| format!("a node's line isn't one it writes: {line:?}"))
            };
            match words.next() {
                Some(LIBRARY) => node
                    .libraries
                    .push((word(words.next())?, word(words.next())?)),
                Some(SEARCH) => node.searched.push(word(words.next())?),
                Some(NODE) => node.nodes.push(word(words.next())?),
                _ => return Err(format!("a node's line has no kind it writes: {line:?}")),
            }
            if words.next().is_some() {
                return Err(format!(
                    "a node's line has more words than its kind takes: {line:?}"
                ));
            }
        }
        Ok(node)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_node_reads_back_as_it_was_written() {
        let node = Node {
            libraries: vec![
                ("/s/.shikumi-a".to_owned(), "/s/aaa-a".to_owned()),
                ("/s/.shikumi-b".to_owned(), "/s/bbb-b".to_owned()),
            ],
            searched: vec!["/s/ccc-run".to_owned()],
            nodes: vec!["/s/ddd-a-node".to_owned()],
        };
        assert_eq!(Node::parse(&node.render().unwrap()), Ok(node));
    }

    #[test]
    fn a_line_a_node_never_writes_is_refused() {
        for line in [
            "library /s/.shikumi-a\n",
            "node /s/a /s/b\n",
            "other /s/a\n",
            "node \n",
            "node /s/a",
            "node /s/a\r\n",
            "node s/a\n",
            "node /s/a\tb\n",
        ] {
            assert!(Node::parse(line).is_err(), "read {line:?}");
        }
    }

    // a word that would split or end a line is refused when the node is written, so no entry
    // can read back as another, or as more than one, and the refusal names what's wrong with it.
    #[test]
    fn a_node_refuses_to_write_what_it_couldn_t_read_back() {
        for (named, why) in [
            ("", "isn't an absolute path"),
            ("relative", "isn't an absolute path"),
            ("/s/.shikumi-a /s/aaa-a\nsearch", "holds whitespace"),
            ("/s/a\rb", "holds whitespace"),
        ] {
            let node = Node {
                libraries: vec![(named.to_owned(), "/s/aaa-a".to_owned())],
                ..Node::default()
            };
            let refused = node.render().expect_err(named);
            assert!(refused.ends_with(why), "{named:?} was refused as {refused}");
        }
    }
}
