//! the canonical rlib. an incremental rustc names every object it writes
//! `<crate>.<cgu>.<temp>.rcgu.o`, `<temp>` being seven random base-36 characters chosen per
//! invocation, and lists the same names again in the rlib's `lib.rmeta-link` member. the temp is
//! `invocation_temp`, made in `rustc_interface/src/util.rs` only under incremental and kept in
//! `rustc_session/src/config.rs`, the same at 1.99.0 and 1.100.0. no flag sets it
//! (rust-lang/rust#139453). so two incremental compiles of the same sources write different
//! rlibs, and neither confirmation nor early cutoff could ever match one.
//!
//! the canonical rlib has the temp zeroed in those two places and nowhere else. the replacement
//! has the same length, so no offset in the archive moves and its symbol index, which points at
//! members by offset, stays right. only the headers, the name table and `lib.rmeta-link` are read
//! and rewritten, never the objects.
//!
//! the archive is read here rather than through an `ar` crate. the builder's bytes are part of
//! every unit's identity, so it takes no dependency for a format that needs only a header walk.

/// what the temp becomes.
const ZERO: &[u8; TEMP] = b"0000000";
/// the temp's length.
const TEMP: usize = 7;
const OBJECT: &[u8] = b".rcgu.o";
const MAGIC: &[u8] = b"!<arch>\n";
const HEADER: usize = 60;
/// the member listing the objects again, which rustc reads back when it links the rlib.
const LINK_METADATA: &[u8] = b"lib.rmeta-link";

use std::io::{self, Read, Seek, SeekFrom, Write};

/// why an rlib couldn't be made canonical.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RlibError(pub String);

impl std::fmt::Display for RlibError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "an rlib rustc wrote: {}", self.0)
    }
}

impl std::error::Error for RlibError {}

fn error(message: impl Into<String>) -> RlibError {
    RlibError(message.into())
}

/// one member's place in the archive, its header's offset and name field, and its data.
struct Member {
    header: u64,
    name: [u8; 16],
    data: std::ops::Range<u64>,
}

/// bytes to write over the archive at an offset, the same length as what they replace.
struct Edit {
    at: u64,
    bytes: Vec<u8>,
}

fn io_error(cause: io::Error) -> RlibError {
    error(format!("reading or writing it: {cause}"))
}

/// zeroes the temp in `archive`, in place. an archive whose objects carry no temp, as a compile
/// without incremental state writes, is left as it is. one with two temps is refused, since a
/// temp is per invocation and one rlib is one invocation's.
pub fn canonicalize(archive: &mut [u8]) -> Result<(), RlibError> {
    for edit in edits(&mut io::Cursor::new(&*archive))? {
        let at =
            usize::try_from(edit.at).expect("an edit lies inside the archive it was read from");
        archive[at..at + edit.bytes.len()].copy_from_slice(&edit.bytes);
    }
    Ok(())
}

/// [`canonicalize`] on the rlib at `path`, rewriting only the bytes that change. the object
/// members, nearly all of it, are never read.
pub fn canonicalize_file(path: &std::path::Path) -> Result<(), RlibError> {
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(io_error)?;
    for edit in edits(&mut file)? {
        file.seek(SeekFrom::Start(edit.at)).map_err(io_error)?;
        file.write_all(&edit.bytes).map_err(io_error)?;
    }
    Ok(())
}

fn read_range(
    archive: &mut (impl Read + Seek),
    range: &std::ops::Range<u64>,
) -> Result<Vec<u8>, RlibError> {
    archive
        .seek(SeekFrom::Start(range.start))
        .map_err(io_error)?;
    let mut bytes = vec![0u8; (range.end - range.start) as usize];
    archive.read_exact(&mut bytes).map_err(io_error)?;
    Ok(bytes)
}

/// the edits that zero the temp, reading only the headers, the name table and `lib.rmeta-link`.
fn edits(archive: &mut (impl Read + Seek)) -> Result<Vec<Edit>, RlibError> {
    let members = members(archive)?;
    let mut temp: Option<[u8; TEMP]> = None;
    let mut names = None;
    let mut link_metadata = None;
    let mut objects = 0usize;
    for member in &members {
        let field = trim(&member.name);
        if field == b"//" {
            names = Some(member.data.clone());
            continue;
        }
        let name = match field.strip_prefix(b"/") {
            // the symbol index and long names are read through the name table, below.
            Some(_) => continue,
            None => field.strip_suffix(b"/").unwrap_or(field),
        };
        if name == LINK_METADATA {
            link_metadata = Some(member.data.clone());
        } else if let Some(found) = temp_of(name) {
            objects += 1;
            agree(&mut temp, found)?;
        }
    }
    let table = match &names {
        Some(range) => Some((range.start, read_range(archive, range)?)),
        None => None,
    };
    if let Some((_, table)) = &table {
        for name in table.split(|&b| b == b'\n') {
            let name = name.strip_suffix(b"/").unwrap_or(name);
            if let Some(found) = temp_of(name) {
                objects += 1;
                agree(&mut temp, found)?;
            }
        }
    }
    let Some(temp) = temp else {
        return Ok(Vec::new());
    };
    let pattern: Vec<u8> = [b".", &temp[..], OBJECT].concat();
    let mut edits = Vec::new();
    let mut zeroed = 0;
    for member in &members {
        // short names sit in the header itself.
        let mut field = member.name;
        let count = zero(&mut field, &pattern);
        if count > 0 {
            zeroed += count;
            edits.push(Edit {
                at: member.header,
                bytes: field.to_vec(),
            });
        }
    }
    if let Some((at, mut table)) = table {
        zeroed += zero(&mut table, &pattern);
        edits.push(Edit { at, bytes: table });
    }
    if zeroed != objects {
        return Err(error(format!(
            "{objects} objects carry the temp, and {zeroed} names of them were found"
        )));
    }
    let range = link_metadata.ok_or_else(|| error("objects with a temp but no lib.rmeta-link"))?;
    let mut link = read_range(archive, &range)?;
    let listed = zero(&mut link, &pattern);
    if listed != objects {
        return Err(error(format!(
            "lib.rmeta-link lists {listed} of the {objects} objects"
        )));
    }
    edits.push(Edit {
        at: range.start,
        bytes: link,
    });
    Ok(edits)
}

fn agree(temp: &mut Option<[u8; TEMP]>, found: [u8; TEMP]) -> Result<(), RlibError> {
    match temp {
        Some(seen) if *seen != found => Err(error("its objects carry two temps")),
        _ => {
            *temp = Some(found);
            Ok(())
        }
    }
}

/// the temp of an object's name, seven lowercase base-36 characters between dots, just before
/// `.rcgu.o`. a name without one, such as a non-incremental `<crate>.<crate>.<hash>-cgu.0.rcgu.o`
/// (rustc 1.99.0 and 1.100.0, `temp_path_ext_for_cgu` in rustc_session/src/config.rs), has none.
fn temp_of(name: &[u8]) -> Option<[u8; TEMP]> {
    let stem = name.strip_suffix(OBJECT)?;
    let at = stem.len().checked_sub(TEMP + 1)?;
    let (dot, temp) = (stem[at], &stem[at + 1..]);
    (dot == b'.'
        && temp
            .iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()))
    .then(|| temp.try_into().expect("the temp is seven bytes"))
}

/// replaces every `pattern` in `bytes` with its zeroed form, returning how many it replaced.
fn zero(bytes: &mut [u8], pattern: &[u8]) -> usize {
    let mut count = 0;
    let mut at = 0;
    while at + pattern.len() <= bytes.len() {
        if &bytes[at..at + pattern.len()] == pattern {
            bytes[at + 1..at + 1 + TEMP].copy_from_slice(ZERO);
            count += 1;
            at += pattern.len();
        } else {
            at += 1;
        }
    }
    count
}

fn trim(field: &[u8]) -> &[u8] {
    let end = field.iter().rposition(|&b| b != b' ').map_or(0, |p| p + 1);
    &field[..end]
}

/// the members of a GNU archive, as rustc's `ar` writer lays one out. that's the global header,
/// then each member's 60-byte header and its data, padded to an even offset. it reads the headers
/// alone.
fn members(archive: &mut (impl Read + Seek)) -> Result<Vec<Member>, RlibError> {
    let len = archive.seek(SeekFrom::End(0)).map_err(io_error)?;
    archive.seek(SeekFrom::Start(0)).map_err(io_error)?;
    let mut magic = [0u8; MAGIC.len()];
    if archive.read_exact(&mut magic).is_err() || magic != MAGIC {
        return Err(error("not an ar archive"));
    }
    let mut members = Vec::new();
    let mut at = MAGIC.len() as u64;
    while at < len {
        let mut header = [0u8; HEADER];
        archive.seek(SeekFrom::Start(at)).map_err(io_error)?;
        archive
            .read_exact(&mut header)
            .map_err(|_| error(format!("a member header cut short at {at}")))?;
        if &header[58..] != b"`\n" {
            return Err(error(format!("no member header at {at}")));
        }
        let size: u64 = std::str::from_utf8(&header[48..58])
            .ok()
            .and_then(|size| size.trim().parse().ok())
            .ok_or_else(|| error(format!("a member size that isn't a number at {at}")))?;
        let start = at + HEADER as u64;
        let end = start
            .checked_add(size)
            .filter(|&end| end <= len)
            .ok_or_else(|| error(format!("a member at {at} runs past the end")))?;
        members.push(Member {
            header: at,
            name: header[..16]
                .try_into()
                .expect("a header's name field is 16 bytes"),
            data: start..end,
        });
        at = end + (size & 1);
    }
    Ok(members)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(name: &str, data: &[u8]) -> Vec<u8> {
        let mut out = format!(
            "{name:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
            0,
            0,
            0,
            644,
            data.len()
        )
        .into_bytes();
        out.extend_from_slice(data);
        if data.len() % 2 == 1 {
            out.push(b'\n');
        }
        out
    }

    /// an rlib as an incremental rustc writes one, with long object names in the name table, each
    /// named again in lib.rmeta-link.
    fn rlib(temp: &str) -> Vec<u8> {
        let a = format!("p.2c0lx0vympxcg7tdz07j3jyti.{temp}.rcgu.o");
        let b = format!("p.4t16nepltab1bj2xg3q8vh0kz.{temp}.rcgu.o");
        let table = format!("{a}/\n{b}/\n");
        let link = format!("\x7fELF..*{a}\x01*{b}\x01");
        let mut out = MAGIC.to_vec();
        out.extend(member("/", b"\0\0\0\0"));
        out.extend(member("//", table.as_bytes()));
        out.extend(member("lib.rmeta/", b"metadata"));
        out.extend(member("lib.rmeta-link/", link.as_bytes()));
        out.extend(member("/0", b"object a"));
        out.extend(member(&format!("/{}", a.len() + 2), b"object b"));
        out
    }

    // two incremental compiles of the same sources differ only by the temp. the canonical rlibs
    // are the same bytes, the same length as before.
    #[test]
    fn two_temps_give_one_canonical_rlib() {
        let (mut first, mut second) = (rlib("009j7iz"), rlib("1yc7g16"));
        assert_ne!(first, second);
        let length = first.len();
        canonicalize(&mut first).unwrap();
        canonicalize(&mut second).unwrap();
        assert_eq!(first, second);
        assert_eq!(first.len(), length);
        assert_eq!(first, rlib("0000000"));
    }

    // the builder canonicalizes the rlib it copied, on disk, by rewriting only what changes. the
    // file comes out as the in-memory form does.
    #[test]
    fn an_rlib_on_disk_comes_out_as_the_one_in_memory_does() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("libp.rlib");
        std::fs::write(&path, rlib("009j7iz")).unwrap();
        canonicalize_file(&path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), rlib("0000000"));
    }

    #[test]
    fn an_rlib_without_a_temp_is_left_alone() {
        let mut out = MAGIC.to_vec();
        out.extend(member("lib.rmeta/", b"metadata"));
        out.extend(member("p.cgu.0.rcgu.o/", b"object"));
        let before = out.clone();
        canonicalize(&mut out).unwrap();
        assert_eq!(out, before);
    }

    // a lib.rmeta-link that doesn't repeat the temp for every object would leave a name the linker
    // reads pointing at no member.
    #[test]
    fn a_link_listing_that_misses_an_object_is_refused() {
        let mut broken = rlib("009j7iz");
        let at = broken
            .windows(9)
            .rposition(|w| w == b"009j7iz.r")
            .expect("the listing names the temp");
        broken[at] = b'x';
        assert!(canonicalize(&mut broken).is_err());
        assert!(canonicalize(&mut b"not an archive".to_vec()).is_err());
    }
}
