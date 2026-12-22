//! the stable names in the disk tier, and the one way anything reaches one.
//! docs/architecture/cache.md#stable-names says who reads them.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use shikumi_state::lock;

use crate::index::links_to;
use crate::landing::Writing;
#[cfg(test)]
use crate::landing::durable;
use crate::{CacheDir, Cached};
use shikumi_tree::remove_tree;

/// `cached`'s stable name. for a row in the front tier it's a link to its front-tier copy until the
/// owner lands it, made now if it isn't there. it's made under the path's lock, so two builds that
/// name one path name it once. whatever else is at the name for a row whose copy is in the front
/// tier is replaced by the link. that's a link an earlier build left to a copy since replaced, or a
/// copy landed for a row since forgotten, whose bytes failed their check.
pub fn name(cache: &CacheDir, cached: &Cached) -> io::Result<PathBuf> {
    cache.make()?;
    let named = cache.named(&cached.path);
    let _locked = lock::take(&cache.lock(&cached.path), |_| {})?;
    let copy = cached.copy(cache);
    if copy == named || links_to(&named, &copy) {
        return Ok(named);
    }
    let temporary = Writing::new(cache)?;
    let writing = temporary.join("link");
    std::os::unix::fs::symlink(&copy, &writing)?;
    put_named(&writing, &named)?;
    Ok(named)
}

/// puts what's at `made` at the stable name `named`. `made` is a temporary name in a writer's
/// landing directory, or the front-tier copy a landing moves. the caller holds the path's lock.
/// whatever is at `named`, a link to a front-tier copy or a copy no row stands for, is replaced
/// whole, so the name's readers never see it gone.
/// this is the one way anything reaches a stable name. where a record follows, the caller has
/// synced the copy, and syncs the names directory after the rename, so no record precedes its
/// bytes.
pub(crate) fn put_named(made: &Path, named: &Path) -> io::Result<()> {
    let directory = |at: &Path| std::fs::symlink_metadata(at).map(|there| there.is_dir());
    match directory(named) {
        // a plain rename replaces a file or a link with another. where either side is a directory
        // the two are exchanged, which leaves what was at `named` at `made` until it's removed.
        Ok(replaced) if replaced || directory(made)? => {
            rustix::fs::renameat_with(
                rustix::fs::CWD,
                made,
                rustix::fs::CWD,
                named,
                rustix::fs::RenameFlags::EXCHANGE,
            )?;
            remove_tree(made)
        }
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => std::fs::rename(made, named),
    }
}

/// syncs the stable names' directory, so a rename into it is on disk before a record names what
/// it put there. syncing a copy makes its bytes durable, not the entry the rename makes after.
pub(crate) fn sync_names(cache: &CacheDir) -> io::Result<()> {
    File::open(cache.names())?.sync_all()?;
    #[cfg(test)]
    durable::note("names synced");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::testing::planted::fixture;

    // a landing that died once it had moved the copy left the only bytes at the stable name, under
    // a row that still names the front tier. naming the row keeps them there.
    #[test]
    fn naming_a_row_whose_landing_died_keeps_its_only_copy() {
        let (fixture, cached) = fixture();
        let named = fixture.cache.named(&cached.path);
        fixture.cache.make().unwrap();
        std::fs::rename(&fixture.front, &named).unwrap();
        assert_eq!(name(&fixture.cache, &cached).unwrap(), named);
        assert_eq!(std::fs::read(named.join("lib.rlib")).unwrap(), b"!<arch>\n");
    }

    // the count of the downloads rests on a tree leaving its place by one rename. a file moved over
    // the link to it leaves nothing there to remove.
    #[test]
    fn a_file_takes_the_place_of_its_name_s_link_by_one_rename() {
        use shikumi_sandbox::count::{Operation, count};
        let directory = tempfile::tempdir().unwrap();
        let (made, named) = (
            directory.path().join("made"),
            directory.path().join("named"),
        );
        std::fs::write(&made, "crate").unwrap();
        std::os::unix::fs::symlink(&made, &named).unwrap();
        let ((), counts) = count(|| put_named(&made, &named).unwrap()).unwrap();
        assert_eq!(counts.get(Operation::Rename), 1);
        assert_eq!(counts.get(Operation::Unlink), 0);
        assert!(std::fs::symlink_metadata(&made).is_err());
        assert_eq!(std::fs::read_to_string(&named).unwrap(), "crate");
    }

    // a stable name left holding a copy that no longer stands for its row, as a landed copy that
    // failed its check and whose unit ran again leaves, is pointed at the row's checked copy in
    // the front tier, so nothing that names the path reads bytes nothing checked.
    #[test]
    fn a_name_holding_an_unchecked_copy_is_pointed_at_the_rows_copy() {
        let (fixture, cached) = fixture();
        let named = fixture.cache.named(&cached.path);
        fixture.cache.make().unwrap();
        std::fs::create_dir(&named).unwrap();
        std::fs::write(named.join("lib.rlib"), "bytes that failed their check").unwrap();
        assert_eq!(name(&fixture.cache, &cached).unwrap(), named);
        assert_eq!(
            std::fs::read_link(&named).ok().as_ref(),
            cached.front.as_ref(),
            "the stable name still holds a copy its row doesn't name"
        );
    }
}
