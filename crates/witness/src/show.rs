//! showing a unit each source it lists as that source's sorted copy, at its own store path.

use std::io;
use std::path::Path;

use crate::copy::{Room, fill};

shikumi_closed::closed_set! {
    /// why a unit was shown a source as the store has it, in whatever order that gives. `name` is
    /// how the line writes it, and `because` says it to a person, after "since".
    pub enum AsFound (name: &'static str, because: &'static str) {
        /// the copy listed in an order that isn't its names'.
        Order => { name: "order", because: "its copy didn't list in name order" },
        /// the copy didn't fit in the memory it was given.
        Space => { name: "space", because: "it's larger than a copy may be" },
        /// the copy couldn't be made or mounted, as where a machine refuses a user namespace.
        Refused => { name: "refused", because: "its copy couldn't be made" },
    }
}

/// shows the tree at `source`, a directory, as its sorted copy from here on, in this process's own
/// mount namespace and whatever it starts, with the copy's room out of `room`. where it can't,
/// `source` stays as it was.
#[cfg(target_os = "linux")]
pub fn sorted(source: &Path, room: &mut Room) -> Result<(), AsFound> {
    use std::os::fd::AsRawFd as _;

    let refused = |_: io::Error| AsFound::Refused;
    // read through a descriptor opened first, since the mount hides the tree at its path.
    let opened = std::fs::File::open(source).map_err(refused)?;
    let under = format!("/proc/self/fd/{}", opened.as_raw_fd());
    linux::mount_memory(source).map_err(refused)?;
    let shown = fill(Path::new(&under), source, room)
        .and_then(|()| linux::read_only(source).map_err(refused));
    if shown.is_err() {
        linux::unmount(source).map_err(refused)?;
    }
    shown
}

#[cfg(not(target_os = "linux"))]
pub fn sorted(_: &Path, _: &mut Room) -> Result<(), AsFound> {
    Err(AsFound::Refused)
}

/// gives this process a user and a mount namespace of its own, as the user and group it is, so it
/// can mount what only it and its children see, and says whether it did. where it's false, the
/// process is in the namespaces it was started in. an error leaves it in one that's half made,
/// where nothing should run. only a process with one thread may call it.
#[cfg(target_os = "linux")]
pub fn own_namespace() -> io::Result<bool> {
    linux::own_namespace()
}

#[cfg(not(target_os = "linux"))]
pub fn own_namespace() -> io::Result<bool> {
    Ok(false)
}

/// the calls std has no form of. they're declared here and libc isn't taken, since its version
/// would be part of this program, and a new one would move every derivation, a fetch's included.
/// the values are Linux's own, from include/uapi/linux/sched.h and mount.h (v7.3).
#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::{CStr, CString, c_char, c_int, c_ulong, c_void};
    use std::io;
    use std::os::unix::ffi::OsStrExt as _;
    use std::path::Path;

    use crate::copy::{COPY_BYTES, COPY_ENTRIES};

    const CLONE_NEWNS: c_int = 0x0002_0000;
    const CLONE_NEWUSER: c_int = 0x1000_0000;
    const MS_RDONLY: c_ulong = 1;
    const MS_NOSUID: c_ulong = 2;
    const MS_NODEV: c_ulong = 4;
    const MS_REMOUNT: c_ulong = 32;
    const MS_BIND: c_ulong = 4096;
    const MS_REC: c_ulong = 0x4000;
    const MS_PRIVATE: c_ulong = 1 << 18;
    const MNT_DETACH: c_int = 2;

    unsafe extern "C" {
        safe fn unshare(flags: c_int) -> c_int;
        fn fork() -> c_int;
        fn waitpid(process: c_int, status: *mut c_int, options: c_int) -> c_int;
        safe fn _exit(status: c_int) -> !;
        safe fn getuid() -> u32;
        safe fn getgid() -> u32;
        fn mount(
            source: *const c_char,
            target: *const c_char,
            kind: *const c_char,
            flags: c_ulong,
            data: *const c_void,
        ) -> c_int;
        fn umount2(target: *const c_char, flags: c_int) -> c_int;
    }

    fn done(status: c_int) -> io::Result<()> {
        match status {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }

    fn named(path: &Path) -> io::Result<CString> {
        Ok(CString::new(path.as_os_str().as_bytes())?)
    }

    fn mounted(at: &CStr, kind: &CStr, flags: c_ulong, data: &CStr) -> io::Result<()> {
        // SAFETY: every pointer is to a string that ends in a NUL and outlives the call, which
        // reads them and keeps none.
        done(unsafe {
            mount(
                kind.as_ptr(),
                at.as_ptr(),
                kind.as_ptr(),
                flags,
                data.as_ptr().cast(),
            )
        })
    }

    /// a child tries it all first, since a process can't leave a user namespace it has made, and a
    /// machine can let one be made and refuse every capability in it, as Ubuntu 24.04 does.
    pub(super) fn own_namespace() -> io::Result<bool> {
        // read before the namespace, where they're nobody's until they're mapped.
        let ids = (getuid(), getgid());
        if !a_child_can_mount(ids) || unshared().is_err() {
            return Ok(false);
        }
        mapped(ids)?;
        Ok(true)
    }

    fn unshared() -> io::Result<()> {
        done(unshare(CLONE_NEWUSER | CLONE_NEWNS))
    }

    /// makes the namespace this process has just entered one it can mount in, as `user` and
    /// `group`.
    fn mapped((user, group): (u32, u32)) -> io::Result<()> {
        // an unprivileged process maps its group only once it can't call setgroups.
        std::fs::write("/proc/self/setgroups", "deny")?;
        std::fs::write("/proc/self/uid_map", format!("{user} {user} 1"))?;
        std::fs::write("/proc/self/gid_map", format!("{group} {group} 1"))?;
        // private, so a mount here reaches no other namespace.
        mounted(c"/", c"", MS_REC | MS_PRIVATE, c"")
    }

    /// whether a child of this process gets a namespace of its own and mounts memory in it.
    fn a_child_can_mount(ids: (u32, u32)) -> bool {
        // SAFETY: the process has one thread, so no lock the child needs is held by another.
        let child = unsafe { fork() };
        if child == 0 {
            let tried = unshared()
                .and_then(|()| mapped(ids))
                .and_then(|()| mount_memory(Path::new("/")));
            // without this process's own exit handlers, which are the parent's to run.
            _exit(c_int::from(tried.is_err()));
        }
        if child < 0 {
            return false;
        }
        let mut status = 0;
        loop {
            // SAFETY: the pointer is to a c_int that outlives the call.
            match done(unsafe { waitpid(child, &raw mut status, 0) }.min(0)) {
                Ok(()) => return status == 0,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return false,
            }
        }
    }

    /// mounts a memory filesystem at `at` with twice the room a unit's copies may take, so what
    /// refuses a source is [`Room`](crate::copy::Room), whatever the kernel counts beside it.
    pub(super) fn mount_memory(at: &Path) -> io::Result<()> {
        let (bytes, entries) = (2 * COPY_BYTES, 2 * COPY_ENTRIES);
        let data = CString::new(format!("size={bytes},nr_inodes={entries},mode=755"))?;
        mounted(&named(at)?, c"tmpfs", MS_NOSUID | MS_NODEV, &data)
    }

    pub(super) fn read_only(at: &Path) -> io::Result<()> {
        let flags = MS_REMOUNT | MS_BIND | MS_RDONLY | MS_NOSUID | MS_NODEV;
        mounted(&named(at)?, c"", flags, c"")
    }

    pub(super) fn unmount(at: &Path) -> io::Result<()> {
        let at = named(at)?;
        // SAFETY: the pointer is to a string that ends in a NUL and outlives the call.
        done(unsafe { umount2(at.as_ptr(), MNT_DETACH) })
    }
}
