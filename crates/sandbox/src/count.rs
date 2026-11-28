//! counts the filesystem, mount and connection calls a piece of work makes, every thread and
//! process it starts included, so a measurement can say how many syncs, creates or mounts a build
//! cost beside how long it took. a seccomp filter on the work's thread hands each counted call to
//! a listener, which counts it and lets it go on unchanged (`SECCOMP_USER_NOTIF_FLAG_CONTINUE`,
//! Linux 5.5 `include/uapi/linux/seccomp.h`), so the work runs as it would, only slower by a round
//! trip to the listener per counted call: a counted run is never a timed one.
//!
//! the filter outlives nothing it was given to: it stays on the work's thread and whatever that
//! starts, threads and processes alike, and the count ends once the last of them has gone, which
//! the listener hears as a hang-up (Linux 5.8). so whatever the work leaves running, such as a
//! process it started in a session of its own, is counted until it ends, and [`count`] waits for
//! it.
//!
//! it needs `no_new_privs` on the work's thread, which its children inherit, so the work can't
//! gain privileges through a set-user-ID program; the owned sandbox needs none.

use std::io;

shikumi_contract::closed_set! {
    /// a kind of call [`count`] counts.
    Operation {
        Fsync = "fsyncs": "fsync, fdatasync, syncfs, sync and sync_file_range calls",
        Create = "creates": "opens asked to create a file, creat and mknod calls",
        Unlink = "unlinks": "unlink calls, and unlinkat calls that don't remove a directory",
        Rename = "renames": "rename, renameat and renameat2 calls",
        Mkdir = "mkdirs": "mkdir and mkdirat calls",
        Rmdir = "rmdirs": "rmdir calls, and unlinkat calls that remove a directory",
        Mount = "mounts": "mount and move_mount calls",
        Unmount = "unmounts": "umount2 calls",
        Connect = "connections": "connect calls",
    }
}

/// how many calls of each [`Operation`] were made.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tally([u64; Operation::ALL.len()]);

impl Tally {
    pub fn get(&self, operation: Operation) -> u64 {
        self.0[operation as usize]
    }

    /// each operation with its count, in [`Operation::ALL`]'s order.
    pub fn iter(&self) -> impl Iterator<Item = (Operation, u64)> + '_ {
        Operation::ALL
            .iter()
            .map(|&operation| (operation, self.get(operation)))
    }
}

/// what a counted piece of work made: every call, and the calls of each program by the name of
/// the file it runs, so a count says whose calls they were.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Counts {
    total: Tally,
    programs: std::collections::BTreeMap<String, Tally>,
}

impl Counts {
    pub fn get(&self, operation: Operation) -> u64 {
        self.total.get(operation)
    }

    /// each operation with its count, in [`Operation::ALL`]'s order.
    pub fn iter(&self) -> impl Iterator<Item = (Operation, u64)> + '_ {
        self.total.iter()
    }

    /// every program's calls together.
    pub fn total(&self) -> &Tally {
        &self.total
    }

    /// each program's calls, by the name of the file it ran; `unknown` for a caller that had
    /// ended, or whose file couldn't be read, by the time its call was counted.
    pub fn programs(&self) -> impl Iterator<Item = (&str, &Tally)> {
        self.programs
            .iter()
            .map(|(name, tally)| (name.as_str(), tally))
    }
}

/// a process [`trace`] followed: what it ran with, what it saw mounted, and every call of it
/// that was counted, with the paths the call named.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Followed {
    pub args: Vec<String>,
    pub env: Vec<String>,
    /// its working directory, as its own mount namespace names it.
    pub cwd: String,
    /// each mount it saw, its mount point and its filesystem's type, from its mountinfo.
    pub mounts: Vec<(String, String)>,
    /// the name of the file it ran.
    pub program: String,
    /// each counted call, in the order the listener heard them.
    pub calls: Vec<Call>,
}

/// one counted call of a followed process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call {
    pub operation: Operation,
    /// the absolute paths it named as the process resolved them, every link followed; a call on
    /// a descriptor names what the descriptor's link says.
    pub paths: Vec<String>,
    /// when the listener heard it, from the trace's start.
    pub at: std::time::Duration,
}

/// runs `work` on a thread of its own and counts the calls it, and everything it starts, makes,
/// returning once the last of them has ended. where seccomp's listener isn't available, as on
/// any system but Linux 5.8 or later, it fails before running `work`.
pub fn count<T: Send>(work: impl FnOnce() -> T + Send) -> io::Result<(T, Counts)> {
    trace(work, |_| false).map(|(done, counts, _)| (done, counts))
}

/// [`count`], and also follows each process whose arguments `follow` picks, recording what it
/// ran with and the paths of its counted calls, read from the process while its call waits.
pub fn trace<T: Send>(
    work: impl FnOnce() -> T + Send,
    follow: impl Fn(&[String]) -> bool + Send,
) -> io::Result<(T, Counts, Vec<Followed>)> {
    #[cfg(target_os = "linux")]
    {
        linux::count(work, follow)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (work, follow);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "counting calls needs Linux's seccomp listener",
        ))
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    use std::collections::HashMap;

    use super::{Call, Counts, Followed, Operation};

    /// where `struct seccomp_data` holds a call's number, its architecture and the low half of its
    /// `n`th argument on a little-endian machine (Linux 5.12 `include/uapi/linux/seccomp.h`).
    const NR: u32 = 0;
    const ARCH: u32 = 4;
    const fn argument(n: u32) -> u32 {
        16 + 8 * n
    }

    #[cfg(target_arch = "x86_64")]
    const AUDIT_ARCH: u32 = 0xc000_003e;
    #[cfg(target_arch = "aarch64")]
    const AUDIT_ARCH: u32 = 0xc000_00b7;

    /// which calls count as which operation: a call by its number, or only when the low half of
    /// one of its arguments has, or lacks, some bits.
    #[derive(Clone, Copy)]
    enum Rule {
        Call(libc::c_long),
        With {
            call: libc::c_long,
            argument: u32,
            bits: u32,
            set: bool,
        },
    }

    impl Rule {
        fn call(self) -> libc::c_long {
            match self {
                Self::Call(call) | Self::With { call, .. } => call,
            }
        }
    }

    fn rules(operation: Operation) -> Vec<Rule> {
        use Rule::{Call, With};
        let creates = libc::O_CREAT as u32;
        let removes = libc::AT_REMOVEDIR as u32;
        let mut rules = match operation {
            Operation::Fsync => vec![
                Call(libc::SYS_fsync),
                Call(libc::SYS_fdatasync),
                Call(libc::SYS_syncfs),
                Call(libc::SYS_sync),
                Call(libc::SYS_sync_file_range),
            ],
            Operation::Create => vec![
                With {
                    call: libc::SYS_openat,
                    argument: 2,
                    bits: creates,
                    set: true,
                },
                Call(libc::SYS_mknodat),
            ],
            Operation::Unlink => vec![With {
                call: libc::SYS_unlinkat,
                argument: 2,
                bits: removes,
                set: false,
            }],
            Operation::Rename => vec![Call(libc::SYS_renameat), Call(libc::SYS_renameat2)],
            Operation::Mkdir => vec![Call(libc::SYS_mkdirat)],
            Operation::Rmdir => vec![With {
                call: libc::SYS_unlinkat,
                argument: 2,
                bits: removes,
                set: true,
            }],
            Operation::Mount => vec![Call(libc::SYS_mount), Call(libc::SYS_move_mount)],
            Operation::Unmount => vec![Call(libc::SYS_umount2)],
            Operation::Connect => vec![Call(libc::SYS_connect)],
        };
        // the calls aarch64 only has in their `at` forms.
        #[cfg(target_arch = "x86_64")]
        rules.extend(match operation {
            Operation::Create => vec![
                With {
                    call: libc::SYS_open,
                    argument: 1,
                    bits: creates,
                    set: true,
                },
                Call(libc::SYS_creat),
                Call(libc::SYS_mknod),
            ],
            Operation::Unlink => vec![Call(libc::SYS_unlink)],
            Operation::Rename => vec![Call(libc::SYS_rename)],
            Operation::Mkdir => vec![Call(libc::SYS_mkdir)],
            Operation::Rmdir => vec![Call(libc::SYS_rmdir)],
            _ => Vec::new(),
        });
        rules
    }

    fn load(at: u32) -> libc::sock_filter {
        libc::sock_filter {
            code: (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16,
            jt: 0,
            jf: 0,
            k: at,
        }
    }

    fn jump(test: u32, k: u32, jt: u8, jf: u8) -> libc::sock_filter {
        libc::sock_filter {
            code: (libc::BPF_JMP | test | libc::BPF_K) as u16,
            jt,
            jf,
            k,
        }
    }

    fn give(value: u32) -> libc::sock_filter {
        libc::sock_filter {
            code: (libc::BPF_RET | libc::BPF_K) as u16,
            jt: 0,
            jf: 0,
            k: value,
        }
    }

    /// the filter: a call of another architecture goes on, and each rule hands its calls to the
    /// listener. every rule loads the call's number again, so each is a block of its own.
    fn program() -> Vec<libc::sock_filter> {
        let (notify, allow) = (libc::SECCOMP_RET_USER_NOTIF, libc::SECCOMP_RET_ALLOW);
        let mut program = vec![
            load(ARCH),
            jump(libc::BPF_JEQ, AUDIT_ARCH, 1, 0),
            give(allow),
        ];
        for &operation in Operation::ALL {
            for rule in rules(operation) {
                program.push(load(NR));
                let call = rule.call() as u32;
                match rule {
                    Rule::Call(_) => {
                        program.push(jump(libc::BPF_JEQ, call, 0, 1));
                        program.push(give(notify));
                    }
                    Rule::With {
                        argument: at,
                        bits,
                        set,
                        ..
                    } => {
                        let (when_set, when_clear) = if set {
                            (notify, allow)
                        } else {
                            (allow, notify)
                        };
                        program.push(jump(libc::BPF_JEQ, call, 0, 4));
                        program.push(load(argument(at)));
                        program.push(jump(libc::BPF_JSET, bits, 0, 1));
                        program.push(give(when_set));
                        program.push(give(when_clear));
                    }
                }
            }
        }
        program.push(give(allow));
        program
    }

    /// the operation a call the listener heard of counts as, by the same rules the filter used.
    fn classify(call: libc::c_long, arguments: &[u64; 6]) -> Option<Operation> {
        Operation::ALL.iter().copied().find(|&operation| {
            rules(operation).into_iter().any(|rule| match rule {
                Rule::Call(number) => number == call,
                Rule::With {
                    call: number,
                    argument,
                    bits,
                    set,
                } => {
                    let low = arguments[argument as usize] as u32;
                    number == call && ((low & bits) != 0) == set
                }
            })
        })
    }

    /// installs the filter on this thread and gives its listener.
    fn install() -> io::Result<OwnedFd> {
        let mut filter = program();
        let program = libc::sock_fprog {
            len: u16::try_from(filter.len()).expect("the filter fits a BPF program"),
            filter: filter.as_mut_ptr(),
        };
        // SAFETY: prctl with these options takes plain values.
        if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the program points at the live filter, of the length it gives, for the call.
        let listener = unsafe {
            libc::syscall(
                libc::SYS_seccomp,
                libc::SECCOMP_SET_MODE_FILTER,
                libc::SECCOMP_FILTER_FLAG_NEW_LISTENER,
                &program as *const libc::sock_fprog,
            )
        };
        if listener < 0 {
            return Err(io::Error::last_os_error());
        }
        let listener = i32::try_from(listener).expect("a descriptor fits an int");
        // SAFETY: seccomp just gave this descriptor, which nothing else owns.
        Ok(unsafe { OwnedFd::from_raw_fd(listener) })
    }

    /// the name of the file the thread `tid`, as this process's pid namespace numbers it, runs.
    /// it's read while the thread waits for its answer, so it's still there.
    fn caller(tid: u32) -> String {
        std::fs::read_link(format!("/proc/{tid}/exe"))
            .ok()
            .and_then(|exe| {
                exe.file_name()
                    .map(|name| name.to_string_lossy().into_owned())
            })
            .unwrap_or_else(|| "unknown".to_owned())
    }

    /// the NUL-separated fields of a file under `/proc`.
    fn fields(path: &str) -> Vec<String> {
        std::fs::read(path)
            .map(|bytes| {
                bytes
                    .split(|&byte| byte == 0)
                    .filter(|field| !field.is_empty())
                    .map(|field| String::from_utf8_lossy(field).into_owned())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// the thread group `tid` belongs to, from its status.
    fn group(tid: u32) -> Option<u32> {
        std::fs::read_to_string(format!("/proc/{tid}/status"))
            .ok()?
            .lines()
            .find_map(|line| line.strip_prefix("Tgid:"))?
            .trim()
            .parse()
            .ok()
    }

    /// each mount point the process sees and its filesystem's type (`proc_pid_mountinfo(5)`: the
    /// fifth field, and the first after the ` - `).
    fn mounts(pid: u32) -> Vec<(String, String)> {
        let Ok(info) = std::fs::read_to_string(format!("/proc/{pid}/mountinfo")) else {
            return Vec::new();
        };
        info.lines()
            .filter_map(|line| {
                let (before, after) = line.split_once(" - ")?;
                let point = before.split(' ').nth(4)?;
                let kind = after.split(' ').next()?;
                Some((point.to_owned(), kind.to_owned()))
            })
            .collect()
    }

    /// the NUL-terminated string at `address` in thread `tid`'s memory, read through `/proc`, a
    /// page at most at a time so no read crosses into a page that isn't mapped.
    fn string_at(tid: u32, address: u64) -> Option<String> {
        use std::os::unix::fs::FileExt;
        let memory = std::fs::File::open(format!("/proc/{tid}/mem")).ok()?;
        let mut bytes = Vec::new();
        let mut at = address;
        while bytes.len() < libc::PATH_MAX as usize {
            let room = 4096 - (at % 4096) as usize;
            let mut chunk = vec![0; room];
            let read = memory.read_at(&mut chunk, at).ok()?;
            if read == 0 {
                return None;
            }
            if let Some(end) = chunk[..read].iter().position(|&byte| byte == 0) {
                bytes.extend_from_slice(&chunk[..end]);
                return Some(String::from_utf8_lossy(&bytes).into_owned());
            }
            bytes.extend_from_slice(&chunk[..read]);
            at += read as u64;
        }
        None
    }

    /// `path`, named relative to the descriptor `dirfd` of thread `tid`, as an absolute path in
    /// the thread's own mount namespace, every link on the way to its last component followed,
    /// so it names where the call's bytes land.
    fn resolved(tid: u32, dirfd: i64, path: String) -> String {
        let named = if path.starts_with('/') {
            path
        } else {
            let base = match dirfd as i32 {
                libc::AT_FDCWD => std::fs::read_link(format!("/proc/{tid}/cwd")),
                fd => std::fs::read_link(format!("/proc/{tid}/fd/{fd}")),
            };
            match base {
                Ok(base) => format!("{}/{path}", base.display()),
                Err(_) => return format!("?/{path}"),
            }
        };
        let named = std::path::Path::new(&named);
        match (named.parent(), named.file_name()) {
            (Some(parent), Some(name)) => {
                let parent = through_links(tid, &parent.display().to_string());
                format!(
                    "{}/{}",
                    parent.trim_end_matches('/'),
                    name.to_string_lossy()
                )
            }
            _ => named.display().to_string(),
        }
    }

    /// `path`, absolute in thread `tid`'s mount namespace, with every link in it followed, read
    /// through the thread's root, so an absolute link's target is the thread's own. a component
    /// that can't be read is kept as it's named.
    fn through_links(tid: u32, path: &str) -> String {
        let mut pending: Vec<String> = path
            .split('/')
            .filter(|part| !part.is_empty())
            .map(str::to_owned)
            .rev()
            .collect();
        let mut done: Vec<String> = Vec::new();
        let mut followed = 0;
        while let Some(part) = pending.pop() {
            match part.as_str() {
                "." => continue,
                ".." => {
                    done.pop();
                    continue;
                }
                _ => {}
            }
            let here = format!(
                "/{}",
                done.iter()
                    .chain([&part])
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("/")
            );
            match std::fs::read_link(format!("/proc/{tid}/root{here}")) {
                Ok(target) if followed < 40 => {
                    followed += 1;
                    let target = target.display().to_string();
                    if target.starts_with('/') {
                        done.clear();
                    }
                    pending.extend(
                        target
                            .split('/')
                            .filter(|part| !part.is_empty())
                            .map(str::to_owned)
                            .rev(),
                    );
                }
                _ => done.push(part),
            }
        }
        format!("/{}", done.join("/"))
    }

    /// the paths a call names, by where each sits among its arguments: a path with the
    /// descriptor it's relative to, a path relative to the working directory, or a descriptor.
    fn paths(tid: u32, call: libc::c_long, arguments: &[u64; 6]) -> Vec<String> {
        let at = |dirfd: usize, path: usize| {
            string_at(tid, arguments[path])
                .map(|named| resolved(tid, arguments[dirfd] as i64, named))
        };
        let plain = |path: usize| {
            string_at(tid, arguments[path])
                .map(|named| resolved(tid, i64::from(libc::AT_FDCWD), named))
        };
        let descriptor = |fd: usize| {
            std::fs::read_link(format!("/proc/{tid}/fd/{}", arguments[fd] as i32))
                .ok()
                .map(|link| link.display().to_string())
        };
        let named: Vec<Option<String>> = match call {
            libc::SYS_openat | libc::SYS_mknodat | libc::SYS_mkdirat | libc::SYS_unlinkat => {
                vec![at(0, 1)]
            }
            libc::SYS_renameat | libc::SYS_renameat2 | libc::SYS_move_mount => {
                vec![at(0, 1), at(2, 3)]
            }
            libc::SYS_mount => vec![plain(0), plain(1)],
            libc::SYS_umount2 => vec![plain(0)],
            libc::SYS_fsync
            | libc::SYS_fdatasync
            | libc::SYS_syncfs
            | libc::SYS_sync_file_range => {
                vec![descriptor(0)]
            }
            #[cfg(target_arch = "x86_64")]
            libc::SYS_open
            | libc::SYS_creat
            | libc::SYS_mknod
            | libc::SYS_mkdir
            | libc::SYS_unlink
            | libc::SYS_rmdir => vec![plain(0)],
            #[cfg(target_arch = "x86_64")]
            libc::SYS_rename => vec![plain(0), plain(1)],
            _ => Vec::new(),
        };
        named.into_iter().flatten().collect()
    }

    /// what a followed process's next call is recorded under: the group, once it's known whether
    /// `follow` picks it. a thread that execs keeps its id and changes its arguments, so the
    /// arguments are read again on each call.
    fn followed<'a>(
        tid: u32,
        follow: &dyn Fn(&[String]) -> bool,
        processes: &'a mut HashMap<u32, Followed>,
    ) -> Option<&'a mut Followed> {
        let pid = group(tid)?;
        let args = fields(&format!("/proc/{pid}/cmdline"));
        if !follow(&args) {
            return None;
        }
        let process = processes.entry(pid).or_insert_with(|| Followed {
            env: fields(&format!("/proc/{pid}/environ")),
            cwd: std::fs::read_link(format!("/proc/{pid}/cwd"))
                .map(|cwd| cwd.display().to_string())
                .unwrap_or_default(),
            mounts: mounts(pid),
            ..Followed::default()
        });
        process.args = args;
        process.program = caller(tid);
        Some(process)
    }

    /// answers every call the listener hears of by letting it go on, counting it, until no task
    /// is left under the filter, and records the calls of each process `follow` picks.
    fn serve(
        listener: &OwnedFd,
        follow: &dyn Fn(&[String]) -> bool,
    ) -> io::Result<(Counts, Vec<Followed>)> {
        let mut counts = Counts::default();
        let mut processes: HashMap<u32, Followed> = HashMap::new();
        let started = std::time::Instant::now();
        loop {
            let mut poll = libc::pollfd {
                fd: listener.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one pollfd, live for the call.
            if unsafe { libc::poll(&mut poll, 1, -1) } < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            if poll.revents & libc::POLLIN == 0 {
                if poll.revents & libc::POLLHUP != 0 {
                    let mut followed: Vec<(u32, Followed)> = processes.into_iter().collect();
                    followed.sort_by_key(|(pid, _)| *pid);
                    return Ok((counts, followed.into_iter().map(|(_, one)| one).collect()));
                }
                continue;
            }
            // SAFETY: an all-zero seccomp_notif is the empty request the ioctl asks for.
            let mut notice: libc::seccomp_notif = unsafe { std::mem::zeroed() };
            // SAFETY: the ioctl writes one seccomp_notif into the live one it's given.
            let received = unsafe {
                libc::ioctl(
                    listener.as_raw_fd(),
                    libc::SECCOMP_IOCTL_NOTIF_RECV,
                    &mut notice as *mut libc::seccomp_notif,
                )
            };
            if received != 0 {
                // the caller was killed, or its call interrupted, between the two: nothing to
                // answer or count.
                let error = io::Error::last_os_error();
                match error.raw_os_error() {
                    Some(libc::ENOENT | libc::EINTR) => continue,
                    _ => return Err(error),
                }
            }
            if let Some(operation) = classify(libc::c_long::from(notice.data.nr), &notice.data.args)
            {
                counts.total.0[operation as usize] += 1;
                counts.programs.entry(caller(notice.pid)).or_default().0[operation as usize] += 1;
                let call = libc::c_long::from(notice.data.nr);
                if let Some(process) = followed(notice.pid, follow, &mut processes) {
                    let named = paths(notice.pid, call, &notice.data.args);
                    process.calls.push(Call {
                        operation,
                        paths: named,
                        at: started.elapsed(),
                    });
                }
            }
            let mut answer = libc::seccomp_notif_resp {
                id: notice.id,
                val: 0,
                error: 0,
                flags: libc::SECCOMP_USER_NOTIF_FLAG_CONTINUE as u32,
            };
            // SAFETY: the ioctl reads the live seccomp_notif_resp it's given.
            let sent = unsafe {
                libc::ioctl(
                    listener.as_raw_fd(),
                    libc::SECCOMP_IOCTL_NOTIF_SEND,
                    &mut answer as *mut libc::seccomp_notif_resp,
                )
            };
            if sent != 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::ENOENT) {
                    return Err(error);
                }
            }
        }
    }

    pub(super) fn count<T: Send>(
        work: impl FnOnce() -> T + Send,
        follow: impl Fn(&[String]) -> bool + Send,
    ) -> io::Result<(T, Counts, Vec<Followed>)> {
        std::thread::scope(|scope| {
            let (give, listener) = std::sync::mpsc::sync_channel::<io::Result<OwnedFd>>(1);
            let (start, started) = std::sync::mpsc::sync_channel::<()>(1);
            let worker = scope.spawn(move || {
                let _site = shikumi_parallel::thread_site();
                let installed = install();
                let ok = installed.is_ok();
                let _ = give.send(installed);
                // the listener is served before the work makes its first counted call, since an
                // unanswered one would wait for good.
                (ok && started.recv().is_ok()).then(work)
            });
            let listener = listener
                .recv()
                .expect("the worker says whether its filter is on")?;
            let serving = scope.spawn(move || {
                let _site = shikumi_parallel::thread_site();
                serve(&listener, &follow)
            });
            let _ = start.send(());
            let done = worker.join().expect("the counted work doesn't panic");
            let (counts, followed) = serving
                .join()
                .expect("serving the listener doesn't panic")?;
            Ok((
                done.expect("the work runs once its filter is on"),
                counts,
                followed,
            ))
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        // every operation's calls are counted as that operation and nothing else, from the
        // work's own thread, a thread it starts and a process it runs, and calls outside the
        // rules aren't counted at all.
        #[test]
        fn each_operation_is_counted_from_threads_and_processes_the_work_starts() {
            let directory = tempfile::tempdir().unwrap();
            let at = directory.path().to_owned();
            let ((), counts) = super::super::count(|| {
                let file = at.join("file");
                std::fs::write(&file, b"x").unwrap();
                std::fs::File::open(&file).unwrap().sync_all().unwrap();
                std::fs::read(&file).unwrap();
                std::thread::scope(|scope| {
                    scope.spawn(|| std::fs::create_dir(at.join("dir")).unwrap());
                });
                std::fs::rename(&file, at.join("moved")).unwrap();
                std::fs::remove_file(at.join("moved")).unwrap();
                std::fs::remove_dir(at.join("dir")).unwrap();
                let made = std::process::Command::new("mkdir")
                    .arg(at.join("theirs"))
                    .status()
                    .unwrap();
                assert!(made.success());
            })
            .unwrap();
            assert_eq!(counts.get(Operation::Fsync), 1, "{counts:?}");
            assert_eq!(counts.get(Operation::Create), 1, "{counts:?}");
            assert_eq!(counts.get(Operation::Rename), 1, "{counts:?}");
            assert_eq!(counts.get(Operation::Unlink), 1, "{counts:?}");
            assert_eq!(counts.get(Operation::Rmdir), 1, "{counts:?}");
            assert_eq!(counts.get(Operation::Mkdir), 2, "{counts:?}");
            assert_eq!(counts.get(Operation::Mount), 0, "{counts:?}");
        }

        // a followed process is recorded with what it ran with and the paths its calls named,
        // and one `follow` doesn't pick isn't.
        #[test]
        fn a_followed_process_s_calls_are_recorded_with_their_paths() {
            let directory = tempfile::tempdir().unwrap();
            let at = directory.path().to_owned();
            let ((), _, followed) = super::super::trace(
                || {
                    for name in ["picked", "other"] {
                        let made = std::process::Command::new("mkdir")
                            .arg(at.join(name))
                            .env("SHIKUMI_TRACE_PROBE", name)
                            .status()
                            .unwrap();
                        assert!(made.success());
                    }
                },
                |args| args.iter().any(|arg| arg.ends_with("/picked")),
            )
            .unwrap();
            assert_eq!(followed.len(), 1, "{followed:?}");
            let picked = &followed[0];
            assert!(
                picked
                    .env
                    .contains(&"SHIKUMI_TRACE_PROBE=picked".to_owned())
            );
            assert!(!picked.mounts.is_empty());
            let wanted = at.join("picked").display().to_string();
            assert!(
                picked
                    .calls
                    .iter()
                    .any(|call| call.operation == Operation::Mkdir
                        && call.paths == std::slice::from_ref(&wanted)),
                "{:?}",
                picked.calls
            );
        }

        /// the namespace-only half of the link test, as a test binary names it.
        const LINKED_INSIDE: &str =
            "count::linux::tests::a_call_through_a_link_is_recorded_where_it_lands_inside";

        // a call made through a link into another mount is recorded at the link's target, so the
        // mount it's matched to is the one its bytes land on. the other mount is a memory
        // filesystem of the test's own, so nothing of the machine's is written.
        #[test]
        fn a_call_through_a_link_is_recorded_where_it_lands() {
            shikumi_testing::passes_with_memory(LINKED_INSIDE, 16 << 20);
        }

        #[test]
        #[ignore = "run in a namespace of its own by a_call_through_a_link_is_recorded_where_it_lands"]
        fn a_call_through_a_link_is_recorded_where_it_lands_inside() {
            shikumi_testing::in_memory_of_its_own();
            let other = std::path::Path::new(shikumi_testing::MEMORY);
            let (here, there) = (
                tempfile::tempdir().unwrap(),
                tempfile::tempdir_in(other).unwrap(),
            );
            let link = here.path().join("link");
            std::os::unix::fs::symlink(there.path(), &link).unwrap();
            let file = link.join("made");
            let ((), _, followed) = super::super::trace(
                || {
                    let made = std::process::Command::new("touch")
                        .arg(&file)
                        .status()
                        .unwrap();
                    assert!(made.success());
                },
                |args| args.iter().any(|arg| arg.ends_with("/link/made")),
            )
            .unwrap();
            let landed = there.path().join("made").display().to_string();
            let calls = &followed[0].calls;
            assert!(
                calls.iter().any(|call| call.operation == Operation::Create
                    && call.paths == std::slice::from_ref(&landed)),
                "{calls:?}"
            );
        }

        // the link test's namespace-only half refuses to run any other way, as `--run-ignored
        // all` runs it, and says why. it's run here not through its wrapper but in a namespace
        // with a memory filesystem of its own all the same, so even a half that wouldn't refuse
        // writes nothing of the machine's.
        #[test]
        fn the_link_test_run_outside_its_namespace_refuses_and_says_why() {
            let mut command = shikumi_testing::rerun(LINKED_INSIDE);
            shikumi_testing::in_namespace(&mut command, Some(16 << 20));
            let ran = command.output().unwrap();
            let (stdout, stderr) = (
                String::from_utf8_lossy(&ran.stdout),
                String::from_utf8_lossy(&ran.stderr),
            );
            assert!(
                !ran.status.success() && !stdout.contains("1 passed"),
                "a namespace-only test ran outside its namespace:\n{stdout}\n{stderr}"
            );
            assert!(
                stderr.contains("runs only in a namespace with a memory filesystem of its own"),
                "the refusal doesn't say why:\n{stdout}\n{stderr}"
            );
        }

        // a filter's program hands a call to the listener exactly when classify counts it.
        #[test]
        fn the_filter_and_the_count_agree_on_an_argument_rule() {
            let mut arguments = [0u64; 6];
            arguments[2] = libc::AT_REMOVEDIR as u64;
            assert_eq!(
                classify(libc::SYS_unlinkat, &arguments),
                Some(Operation::Rmdir)
            );
            arguments[2] = 0;
            assert_eq!(
                classify(libc::SYS_unlinkat, &arguments),
                Some(Operation::Unlink)
            );
            assert_eq!(classify(libc::SYS_openat, &arguments), None);
        }
    }
}
