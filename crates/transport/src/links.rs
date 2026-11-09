//! the links a garbage collector root is made of. each transport that makes its own links, rather
//! than having the Nix CLI make them, makes them here, and so does anything else that needs a link
//! to a store path replaced in one rename, such as a root generation that isn't itself a root.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::TransportError;

pub(crate) fn absolute(path: &Path) -> Result<PathBuf, TransportError> {
    std::path::absolute(path).map_err(TransportError::io(path))
}

/// points each link at its target, replacing an older link but never a file or directory, which
/// would be someone's data. every link appears in one rename, so a collector running meanwhile sees
/// the old root or the new one, never neither. the whole batch is one blocking task, since each
/// link takes several filesystem calls.
pub async fn make_links(links: Vec<(PathBuf, String)>) -> Result<Vec<PathBuf>, TransportError> {
    tokio::task::spawn_blocking(move || {
        links
            .into_iter()
            .map(|(link, target)| make_link(&link, &target))
            .collect()
    })
    .await
    .expect("making links doesn't panic")
}

fn make_link(link: &Path, target: &str) -> Result<PathBuf, TransportError> {
    let link = absolute(link)?;
    let io = TransportError::io;
    if let Ok(existing) = std::fs::symlink_metadata(&link)
        && !existing.file_type().is_symlink()
    {
        return Err(TransportError::Io {
            path: link,
            source: io::Error::new(io::ErrorKind::AlreadyExists, "exists and isn't a symlink"),
        });
    }
    let parent = link.parent().unwrap_or(Path::new("/"));
    std::fs::create_dir_all(parent).map_err(io(parent))?;
    let temporary = temporary(&link);
    std::os::unix::fs::symlink(target, &temporary).map_err(io(&temporary))?;
    std::fs::rename(&temporary, &link).map_err(io(&link))?;
    Ok(link)
}

/// a name beside `link`, or any file being replaced by a rename, that no other call uses, in
/// this process or another: the process id separates processes, and a counter separates the calls
/// of one. [`is_temporary`] recognizes it.
pub(crate) fn temporary(link: &Path) -> PathBuf {
    static CALLS: AtomicU64 = AtomicU64::new(0);
    let mut temporary = link.to_owned().into_os_string();
    temporary.push(format!(
        ".tmp-{}-{}",
        std::process::id(),
        CALLS.fetch_add(1, Ordering::Relaxed)
    ));
    PathBuf::from(temporary)
}

/// whether a file name is one [`temporary`] makes, which a process that died between making it
/// and renaming it leaves behind.
pub fn is_temporary(name: &str) -> bool {
    name.rsplit_once(".tmp-")
        .and_then(|(_, rest)| rest.split_once('-'))
        .is_some_and(|(pid, call)| {
            [pid, call]
                .iter()
                .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    // two roots of one link made at once, as two commands writing the same root would, each need
    // a temporary of their own: with a shared one, one call's cleanup or rename takes the other's
    // link, and that call fails or roots the wrong path.
    #[test]
    fn two_links_made_at_once_never_share_a_temporary() {
        let link = Path::new("/work/roots/current");
        assert_ne!(temporary(link), temporary(link));
    }

    #[test]
    fn a_temporary_is_recognized_by_its_name_alone() {
        let made = temporary(Path::new("/work/roots/generation-3"));
        let name = made.file_name().unwrap().to_str().unwrap();
        assert!(is_temporary(name), "{name}");
        for other in ["generation-3", "root", "generation-3.tmp-", "root.tmp-12-x"] {
            assert!(!is_temporary(other), "{other}");
        }
    }

    #[test]
    fn a_link_replaces_an_older_link_but_never_a_file() {
        let directory = tempfile::tempdir().unwrap();
        let link = directory.path().join("roots").join("current");
        let file = directory.path().join("data");
        std::fs::write(&file, b"someone's").unwrap();
        let made = runtime()
            .block_on(make_links(vec![
                (link.clone(), "/nix/store/old".to_owned()),
                (link.clone(), "/nix/store/new".to_owned()),
            ]))
            .unwrap();
        assert_eq!(made, vec![link.clone(), link.clone()]);
        assert_eq!(
            std::fs::read_link(&link).unwrap(),
            Path::new("/nix/store/new")
        );
        assert!(
            runtime()
                .block_on(make_links(vec![(
                    file.clone(),
                    "/nix/store/new".to_owned()
                )]))
                .is_err()
        );
        assert_eq!(std::fs::read(&file).unwrap(), b"someone's");
        let left: Vec<_> = std::fs::read_dir(link.parent().unwrap()).unwrap().collect();
        assert_eq!(left.len(), 1, "no temporary is left behind");
    }
}
