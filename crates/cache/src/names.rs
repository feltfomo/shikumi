//! the stable names in the disk tier, and the one way anything reaches one.
//! docs/architecture/cache.md#stable-names says who reads them.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use shikumi_state::lock;

use crate::landing::Writing;
#[cfg(test)]
use crate::landing::durable;
use crate::sweep::remove;
use crate::{CacheDir, Cached};

/// `cached`'s stable name. for a row in the front tier it's a link to its front-tier copy until
/// the owner lands it, made now if it isn't there. it's made under the path's lock, so two builds
/// that name one path name it once. whatever else is at the name for a row in the front tier is
/// replaced by the link. that's a link an earlier build left to a copy since replaced, or a copy
/// landed for a row since forgotten, whose bytes failed their check.
pub fn name(cache: &CacheDir, cached: &Cached) -> io::Result<PathBuf> {
    cache.make()?;
    let named = cache.named(&cached.path);
    let _locked = lock::take(&cache.lock(&cached.path), |_| {})?;
    let Some(front) = &cached.front else {
        return Ok(named);
    };
    if std::fs::read_link(&named).is_ok_and(|target| target == *front) {
        return Ok(named);
    }
    let temporary = Writing::new(cache)?;
    let writing = temporary.join("link");
    std::os::unix::fs::symlink(front, &writing)?;
    put_named(&writing, &named)?;
    Ok(named)
}

/// puts what's at `made`, a temporary name in a writer's landing directory, at the stable name
/// `named`. the caller holds the path's lock. whatever is there, a link to a front-tier copy or a
/// copy no row stands for, is swapped for it whole, so the name's readers never see it gone.
/// this is the one way anything reaches a stable name. where a record follows, the caller has
/// synced the copy, and syncs the names directory after the rename, so no record precedes its
/// bytes.
pub(crate) fn put_named(made: &Path, named: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(named) {
        Ok(_) => {
            rustix::fs::renameat_with(
                rustix::fs::CWD,
                made,
                rustix::fs::CWD,
                named,
                rustix::fs::RenameFlags::EXCHANGE,
            )?;
            remove(made)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => std::fs::rename(made, named),
        Err(error) => Err(error),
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
