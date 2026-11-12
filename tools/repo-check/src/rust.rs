//! which bytes of a Rust file are code, for the checks that read Rust source: a word in a comment
//! or in a string or character literal is only text. the scan is written here rather than taken
//! from a Rust parser such as `syn`, which would build the whole syntax tree of every file to
//! answer what stepping over comments and literals answers.

pub(crate) fn applies(path: &str) -> bool {
    path.ends_with(".rs")
}

/// calls `visit` with the position of every byte of `contents` that's code, in order.
pub(crate) fn code(contents: &[u8], mut visit: impl FnMut(usize)) {
    let mut at = 0;
    while at < contents.len() {
        at = match contents[at] {
            b'/' if contents.get(at + 1) == Some(&b'/') => line_end(contents, at),
            b'/' if contents.get(at + 1) == Some(&b'*') => block_end(contents, at),
            b'"' => string_end(contents, at + 1),
            b'r' | b'b' if !ident_byte(at.checked_sub(1).map(|before| contents[before])) => {
                literal_end(contents, at).unwrap_or_else(|| {
                    visit(at);
                    at + 1
                })
            }
            b'\'' => character_end(contents, at),
            _ => {
                visit(at);
                at + 1
            }
        };
    }
}

/// the identifier starting at `from`, when `from` is where one starts rather than inside one.
pub(crate) fn ident_at(contents: &[u8], from: usize) -> Option<&[u8]> {
    let first = *contents.get(from)?;
    let starts = (first.is_ascii_alphabetic() || first == b'_')
        && !ident_byte(from.checked_sub(1).map(|before| contents[before]));
    starts.then(|| ident(contents, from).0)
}

pub(crate) fn ident_byte(byte: Option<u8>) -> bool {
    byte.is_some_and(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

/// the identifier starting at `from`, and where it ends.
pub(crate) fn ident(contents: &[u8], from: usize) -> (&[u8], usize) {
    let from = from.min(contents.len());
    let length = contents[from..]
        .iter()
        .take_while(|&&byte| ident_byte(Some(byte)))
        .count();
    (&contents[from..from + length], from + length)
}

fn line_end(contents: &[u8], from: usize) -> usize {
    contents[from..]
        .iter()
        .position(|&byte| byte == b'\n')
        .map_or(contents.len(), |end| from + end)
}

/// past a block comment starting at `from`, nested ones included, as Rust nests them.
fn block_end(contents: &[u8], from: usize) -> usize {
    let mut depth = 0;
    let mut at = from;
    while at < contents.len() {
        match (contents[at], contents.get(at + 1)) {
            (b'/', Some(b'*')) => {
                depth += 1;
                at += 2;
            }
            (b'*', Some(b'/')) => {
                depth -= 1;
                at += 2;
                if depth == 0 {
                    return at;
                }
            }
            _ => at += 1,
        }
    }
    at
}

/// past the closing quote of a string whose body starts at `from`, escapes included.
fn string_end(contents: &[u8], from: usize) -> usize {
    let mut at = from;
    while at < contents.len() {
        match contents[at] {
            b'\\' => at += 2,
            b'"' => return at + 1,
            _ => at += 1,
        }
    }
    at
}

/// past a byte string, a raw string or a raw byte string starting at `from`, or none when what's
/// there is an identifier.
fn literal_end(contents: &[u8], from: usize) -> Option<usize> {
    let mut at = from;
    if contents[at] == b'b' {
        at += 1;
        match contents.get(at) {
            Some(b'"') => return Some(string_end(contents, at + 1)),
            Some(b'\'') => return Some(character_end(contents, at)),
            Some(b'r') => {}
            _ => return None,
        }
    }
    at += 1;
    let hashes = contents[at..]
        .iter()
        .take_while(|&&byte| byte == b'#')
        .count();
    at += hashes;
    if contents.get(at) != Some(&b'"') {
        return None;
    }
    let mut closing = vec![b'"'];
    closing.extend(std::iter::repeat_n(b'#', hashes));
    Some(
        contents[at + 1..]
            .windows(closing.len())
            .position(|window| window == closing.as_slice())
            .map_or(contents.len(), |end| at + 1 + end + closing.len()),
    )
}

/// past a character literal starting at `from`, or just past the quote of a lifetime or label.
fn character_end(contents: &[u8], from: usize) -> usize {
    match contents.get(from + 1) {
        Some(b'\\') => contents[from + 2..]
            .iter()
            .skip(1)
            .position(|&byte| byte == b'\'')
            .map_or(contents.len(), |end| from + 4 + end),
        Some(&first) => {
            // a character is one UTF-8 sequence, whose length its first byte gives.
            let length = match first {
                0x00..=0x7f => 1,
                0xc0..=0xdf => 2,
                0xe0..=0xef => 3,
                _ => 4,
            };
            if contents.get(from + 1 + length) == Some(&b'\'') {
                from + 2 + length
            } else {
                from + 1
            }
        }
        None => from + 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code_of(source: &str) -> String {
        let mut kept = Vec::new();
        code(source.as_bytes(), |at| kept.push(source.as_bytes()[at]));
        String::from_utf8(kept).unwrap()
    }

    // comments, nested ones included, and every kind of string and character literal are text;
    // what's around them, lifetimes and identifiers that start like a literal's prefix, is code.
    #[test]
    fn comments_and_literals_are_not_code() {
        let source = "a // b\n\
                      c /* d /* e */ f */ g\n\
                      \"h \\\" i\" r#\"j \" k\"# br\"l\" b'm' '\\'' 'n'\n\
                      fn o<'p>(rb: &'p str, br: u8) {}\n";
        assert_eq!(
            code_of(source),
            "a \nc  g\n     \nfn o<p>(rb: &p str, br: u8) {}\n"
        );
    }

    #[test]
    fn an_identifier_starts_only_at_its_first_byte() {
        let source = b"x.remove_dir_all(y)";
        assert_eq!(ident_at(source, 2), Some(&b"remove_dir_all"[..]));
        assert_eq!(ident_at(source, 3), None);
        assert_eq!(ident_at(source, 1), None);
    }

    #[test]
    fn only_rust_files_are_read() {
        assert!(applies("crates/a/src/lib.rs"));
        assert!(!applies("docs/reference/rust-style.md"));
    }
}
