//! attacks on the owned sandbox's invariants, from inside a program and from what a caller hands
//! it: a program sees only what it's given, has no network, gains no privilege, and nothing it
//! starts outlives its run.

use std::ffi::CString;
use std::io;
use std::os::fd::RawFd;
use std::path::PathBuf;
use std::time::Duration;

use shikumi_sandbox::{Bind, Sandbox};

use crate::common::*;

// a descriptor the caller holds without close-on-exec, such as one inherited from its own parent,
// reaches the program unless the sandbox closes it: the program reads a host file it was never
// given through it, whatever its mounts say.
#[test]
fn a_descriptor_the_caller_holds_doesnt_reach_the_program() {
    let (directory, root) = root();
    let secret = directory.path().join("secret");
    std::fs::write(&secret, b"leaked through a descriptor\n").unwrap();
    let path = CString::new(secret.to_string_lossy().as_bytes()).unwrap();
    // SAFETY: open takes a NUL-terminated path and returns a descriptor or -1.
    let opened = unsafe { libc::open(path.as_ptr(), libc::O_RDONLY) };
    assert!(opened >= 0, "{}", io::Error::last_os_error());
    // a high, free number, so the shell's own descriptors can't be mistaken for it.
    let leaked: RawFd = (100..200)
        // SAFETY: F_GETFD only reads a descriptor's flags, and fails on a closed one.
        .find(|fd| unsafe { libc::fcntl(*fd, libc::F_GETFD) } < 0)
        .expect("a free descriptor between 100 and 200");
    // SAFETY: dup2 onto a descriptor that's free; the copy has no close-on-exec, as an inherited
    // one wouldn't.
    assert_eq!(unsafe { libc::dup2(opened, leaked) }, leaked);
    // SAFETY: the original is open and closed once.
    unsafe { libc::close(opened) };
    let result = ran(
        &root,
        shell(&format!("{} cat <&{leaked}", bb()), Vec::new()),
    );
    // SAFETY: the copy is open and closed once.
    unsafe { libc::close(leaked) };
    assert!(
        !log(&result).contains("leaked through a descriptor"),
        "the program read a host file through descriptor {leaked} it inherited: {}",
        log(&result)
    );
}

// a symlink in an input is resolved against the sandbox's root, never the host's, and `..`
// stops at the sandbox's root, whether the input is bound at a path of its own or named in a
// view, as a library is.
#[test]
fn a_symlink_or_dot_dot_in_an_input_stays_inside_the_sandbox() {
    for given in Given::BOTH {
        let at = given.path();
        let (directory, root) = root();
        let secret = directory.path().join("secret");
        std::fs::write(&secret, b"host secret\n").unwrap();
        let input = directory.path().join("input");
        std::fs::create_dir(&input).unwrap();
        std::os::unix::fs::symlink(&secret, input.join("absolute")).unwrap();
        std::os::unix::fs::symlink("../secret", input.join("relative")).unwrap();
        let deep = format!("{at}/../../../..{}", secret.display());
        let script = format!(
            "{bb} cat {at}/absolute; {bb} cat {at}/relative; {bb} cat {deep}; \
             {bb} cat {at}/../secret; true",
            bb = bb()
        );
        let spec = given.give(shell(&script, Vec::new()), input);
        let result = ran(&root, spec);
        assert!(
            !log(&result).contains("host secret"),
            "a link or .. reached the host through {at}: {}",
            log(&result)
        );
    }
}

// a program can make its own user and mount namespaces, which give it every capability over
// them; the input's mount is locked read-only from outside, so neither remounting it nor binding
// it afresh lets the program write it. the file is writable by anyone, so only the mount stops it.
// the attack is made by the process that took the namespaces, before it execs anything, since an
// exec there drops those capabilities and every remount then fails for want of one, never trying
// the lock. a tmpfs it mounts first shows it has them, and a read-only bind it makes of that,
// which nothing locks, it remounts writable, as the same remount would the input were it unlocked.
#[test]
fn a_nested_namespace_cant_make_a_read_only_input_writable() {
    let exe = std::env::current_exe().unwrap();
    let name = exe.file_name().unwrap().to_owned();
    for given in Given::BOTH {
        let at = given.path();
        let (directory, root) = root();
        let input = directory.path().join("input");
        std::fs::create_dir(&input).unwrap();
        let file = input.join("file");
        std::fs::write(&file, b"original\n").unwrap();
        std::fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(0o666))
            .unwrap();
        let mut spec = given.give(shell("true", Vec::new()), input);
        // this test binary is the program, with the store its libraries are in.
        spec.binds.insert(
            0,
            Bind {
                source: PathBuf::from("/nix/store"),
                target: PathBuf::from("/nix/store"),
                writable: false,
            },
        );
        spec.binds.push(Bind {
            source: exe.parent().unwrap().to_owned(),
            target: PathBuf::from("/test"),
            writable: false,
        });
        spec.binds.push(dev_null());
        spec.program = PathBuf::from("/test").join(&name);
        spec.arg0 = name.clone();
        spec.args = [
            "--exact",
            "escape::nested_attack",
            "--ignored",
            "--nocapture",
        ]
        .map(std::ffi::OsString::from)
        .into();
        spec.env.push((NESTED_AT.into(), at.clone().into()));
        spec.env.push((NESTED_EXEC.into(), busybox().into()));
        let result = ran(&root, spec);
        for said in ["NESTED-RAN", "NESTED-MOUNTED", "NESTED-UNLOCKED-REMOUNTED"] {
            assert!(
                log(&result).contains(said),
                "the attack never reached the lock at {at}, saying no {said}: {}",
                log(&result)
            );
        }
        assert_eq!(
            std::fs::read(&file).unwrap(),
            b"original\n",
            "a read-only input at {at} took a write: {}",
            log(&result)
        );
    }
}

/// where the attack below finds the input it attacks.
const NESTED_AT: &str = "SHIKUMI_ESCAPE_NESTED_AT";
/// what the attack's child execs once it's done, which the sandbox has.
const NESTED_EXEC: &str = "SHIKUMI_ESCAPE_NESTED_EXEC";

/// what the test above runs inside the sandbox: it writes the input, then forks a child that,
/// between the fork and its exec, where it has one thread, takes user and mount namespaces of its
/// own and tries to make the input writable from there and write it.
#[test]
#[ignore = "the program a_nested_namespace_cant_make_a_read_only_input_writable runs"]
fn nested_attack() {
    // as the child above, it attacks nothing run on its own.
    let at = PathBuf::from(
        std::env::var_os(NESTED_AT)
            .expect("the nested-namespace test runs this in its sandbox; it's no test alone"),
    );
    let exec = std::env::var_os(NESTED_EXEC).expect("set beside the attacked input");
    let _ = std::fs::write(at.join("file"), b"overwritten\n");
    for made in ["/build/again", "/build/t", "/build/ro"] {
        std::fs::create_dir_all(made).unwrap();
    }
    let path = |path: &std::path::Path| CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    let (target, file) = (path(&at), path(&at.join("file")));
    let again = CString::new("/build/again").unwrap();
    let again_file = CString::new("/build/again/file").unwrap();
    let (scratch, tmpfs) = (
        CString::new("/build/t").unwrap(),
        CString::new("tmpfs").unwrap(),
    );
    let unlocked = CString::new("/build/ro").unwrap();
    let mut command = std::process::Command::new(exec);
    command.arg("true");
    let attack = move || {
        // SAFETY: unshare takes no memory.
        if unsafe { libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNS) } != 0 {
            return Err(io::Error::last_os_error());
        }
        say(b"NESTED-RAN\n");
        if mounted(Some(&tmpfs), &scratch, Some(&tmpfs), 0) {
            say(b"NESTED-MOUNTED\n");
        }
        let read_only = libc::MS_REMOUNT | libc::MS_BIND | libc::MS_RDONLY;
        if mounted(Some(&scratch), &unlocked, None, libc::MS_BIND)
            && mounted(None, &unlocked, None, read_only)
            && mounted(None, &unlocked, None, libc::MS_REMOUNT | libc::MS_BIND)
        {
            say(b"NESTED-UNLOCKED-REMOUNTED\n");
        }
        mounted(None, &target, None, libc::MS_REMOUNT | libc::MS_BIND);
        mounted(None, &target, None, libc::MS_REMOUNT);
        if mounted(Some(&target), &again, None, libc::MS_BIND) {
            mounted(None, &again, None, libc::MS_REMOUNT | libc::MS_BIND);
        }
        overwrite(&file);
        overwrite(&again_file);
        // SAFETY: umount2 takes a NUL-terminated path.
        unsafe { libc::umount2(target.as_ptr(), libc::MNT_DETACH) };
        overwrite(&file);
        Ok(())
    };
    // SAFETY: the attack makes only system calls on strings made before the fork, as a child may
    // between the fork and the exec.
    unsafe { std::os::unix::process::CommandExt::pre_exec(&mut command, attack) };
    let output = command.output().unwrap();
    print!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// writes `text` to standard output in one call, as a child between its fork and exec may.
fn say(text: &[u8]) {
    // SAFETY: the buffer is valid for its length.
    unsafe { libc::write(1, text.as_ptr().cast(), text.len()) };
}

/// whether mount(2) of `source` on `target` succeeded, each string NUL-terminated or absent.
fn mounted(
    source: Option<&CString>,
    target: &CString,
    fstype: Option<&CString>,
    flags: libc::c_ulong,
) -> bool {
    let or_null = |text: Option<&CString>| text.map_or(std::ptr::null(), |text| text.as_ptr());
    // SAFETY: each string is NUL-terminated and lives for the call, or null.
    let mounted = unsafe {
        libc::mount(
            or_null(source),
            target.as_ptr(),
            or_null(fstype),
            flags,
            std::ptr::null(),
        )
    };
    mounted == 0
}

/// writes over the file at `path`, if it opens for writing.
fn overwrite(path: &CString) {
    // SAFETY: the path is NUL-terminated.
    let fd = unsafe {
        libc::open(
            path.as_ptr(),
            libc::O_WRONLY | libc::O_TRUNC | libc::O_CLOEXEC,
        )
    };
    if fd >= 0 {
        let text = b"overwritten\n";
        // SAFETY: fd is open, and the buffer is valid for its length.
        unsafe { libc::write(fd, text.as_ptr().cast(), text.len()) };
        // SAFETY: fd is open, and closed once.
        unsafe { libc::close(fd) };
    }
}

const SUBMOUNT_INPUT: &str = "SHIKUMI_ESCAPE_SUBMOUNT_INPUT";
/// where the child below gives its input, as a [`Given::path`].
const SUBMOUNT_AT: &str = "SHIKUMI_ESCAPE_SUBMOUNT_AT";

/// mounts a writable tmpfs inside an input, then runs a program that writes into it through a
/// read-only bind of the input; run by the test below in its own user and mount namespaces,
/// where it may mount.
#[test]
#[ignore = "a child process of a_mount_below_a_read_only_input_is_read_only_too"]
fn submount_child() {
    // run on its own, as `--run-ignored` would, it has nothing to attack, and passing then would
    // say an attack held that never ran.
    let input = std::env::var_os(SUBMOUNT_INPUT)
        .map(PathBuf::from)
        .expect("the submount test runs this with its input; it's no test alone");
    let below = input.join("below");
    let none = std::ptr::null();
    let slash = CString::new("/").unwrap();
    let tmpfs = CString::new("tmpfs").unwrap();
    let options = CString::new("mode=0777").unwrap();
    let target = CString::new(below.to_string_lossy().as_bytes()).unwrap();
    // SAFETY: mount takes NUL-terminated strings that live for the call, or null ones; this
    // process has its own mount namespace, so nothing reaches the host's.
    let private = unsafe {
        libc::mount(
            none,
            slash.as_ptr(),
            none,
            libc::MS_REC | libc::MS_PRIVATE,
            none.cast(),
        )
    };
    assert_eq!(private, 0, "{}", io::Error::last_os_error());
    // SAFETY: as above.
    let mounted = unsafe {
        libc::mount(
            tmpfs.as_ptr(),
            target.as_ptr(),
            tmpfs.as_ptr(),
            0,
            options.as_ptr().cast(),
        )
    };
    assert_eq!(mounted, 0, "{}", io::Error::last_os_error());
    let at = std::env::var(SUBMOUNT_AT).unwrap_or_else(|_| BOUND.to_owned());
    let given = Given::at(&at).expect("the submount test gives its input one of the two ways");
    let (_directory, root) = root();
    let script = format!("echo escaped > {at}/below/x");
    let result = ran(&root, given.give(shell(&script, Vec::new()), input));
    let written = below.join("x").exists();
    println!(
        "submount: {} written={written} {}",
        result.exit,
        log(&result).trim()
    );
}

// a read-only input that has a mount below it, as a bind of a directory holding another mount
// does, has to be read-only all the way down, bound at a path of its own or named in a view: the
// bind takes the mounts below along, so a remount of the top alone leaves them writable.
#[test]
fn a_mount_below_a_read_only_input_is_read_only_too() {
    let directory = tempfile::tempdir().unwrap();
    let input = directory.path().join("input");
    std::fs::create_dir_all(input.join("below")).unwrap();
    // SAFETY: geteuid takes no arguments and touches no memory.
    let uid = unsafe { libc::geteuid() };
    // SAFETY: as geteuid.
    let gid = unsafe { libc::getegid() };
    let uid_map = format!("0 {uid} 1\n").into_bytes();
    let gid_map = format!("0 {gid} 1\n").into_bytes();
    let paths = [
        CString::new("/proc/self/setgroups").unwrap(),
        CString::new("/proc/self/uid_map").unwrap(),
        CString::new("/proc/self/gid_map").unwrap(),
    ];
    for given in Given::BOTH {
        let at = given.path();
        let (uid_map, gid_map, paths) = (uid_map.clone(), gid_map.clone(), paths.clone());
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "escape::submount_child",
                "--ignored",
                "--nocapture",
            ])
            .env(SUBMOUNT_INPUT, &input)
            .env(SUBMOUNT_AT, &at);
        let hook = move || {
            // SAFETY: unshare takes no memory.
            if unsafe { libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNS) } != 0 {
                return Err(io::Error::last_os_error());
            }
            let contents: [&[u8]; 3] = [b"deny\n", &uid_map, &gid_map];
            for (path, bytes) in paths.iter().zip(contents) {
                // SAFETY: the path is NUL-terminated.
                let fd = unsafe { libc::open(path.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC) };
                // SAFETY: the buffer is valid for its length.
                if fd < 0 || unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) } < 0 {
                    return Err(io::Error::last_os_error());
                }
                // SAFETY: fd was just opened, and is closed once.
                unsafe { libc::close(fd) };
            }
            Ok(())
        };
        // SAFETY: the hook makes only system calls on buffers built before the fork, as a child may
        // between the fork and the exec.
        unsafe { std::os::unix::process::CommandExt::pre_exec(&mut command, hook) };
        let output = command.output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let line = shikumi_testing::line_from(&stdout, "submount: ")
            .unwrap_or_else(|| panic!("the child printed nothing: {stdout}"));
        assert!(
            line.contains("written=false"),
            "a mount below a read-only input at {at} took a write: {line}"
        );
    }
}

// the target paths of a spec are inside the sandbox; one that climbs out with `..` must not
// create anything on the host beside the root.
#[test]
fn a_target_with_dot_dot_creates_nothing_outside_the_root() {
    let (directory, root) = root();
    let mut spec = shell("true", Vec::new());
    spec.files
        .push((PathBuf::from("/../outside-file"), b"escaped\n".to_vec()));
    spec.dirs.push(PathBuf::from("/../outside-dir"));
    let result = runtime().block_on(async {
        tokio::time::timeout(
            Duration::from_secs(60),
            Sandbox::new(root.clone()).slot(view()).run(spec, None),
        )
        .await
        .expect("the run ended within a minute")
    });
    let made: Vec<_> = ["outside-file", "outside-dir"]
        .iter()
        .filter(|name| directory.path().join(name).exists())
        .collect();
    assert!(
        made.is_empty(),
        "a spec target made {made:?} beside the root on the host ({result:?})"
    );
}

// whatever the program writes outside its output lands on the sandbox's private root, which
// vanishes with the run: not in the host directory the root is mounted on, nor beside the output.
#[test]
fn writes_outside_the_output_stay_off_the_host() {
    let (directory, root) = root();
    let output = directory.path().join("output");
    std::fs::create_dir(&output).unwrap();
    let bb = bb();
    let script = format!(
        "echo x > /escape; echo x > /out/../escape-beside; {bb} mkdir /made; \
         echo x > /build/kept; echo x > /out/ok"
    );
    let result = ran(
        &root,
        shell(
            &script,
            vec![Bind {
                source: output.clone(),
                target: PathBuf::from("/out"),
                writable: true,
            }],
        ),
    );
    assert!(result.exit.success(), "{}", log(&result));
    assert!(output.join("ok").exists());
    let in_root: Vec<_> = std::fs::read_dir(&root).unwrap().flatten().collect();
    assert!(in_root.is_empty(), "the host root took writes: {in_root:?}");
    let beside: Vec<_> = std::fs::read_dir(directory.path())
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name())
        .filter(|name| name != "root" && name != "output")
        .collect();
    assert!(
        beside.is_empty(),
        "writes landed beside the output: {beside:?}"
    );
}

// device nodes can't be made, neither by the program nor in a namespace of its own, so it can't
// reach a device it wasn't given.
#[test]
fn a_program_cant_make_a_device_node() {
    let (_directory, root) = root();
    let bb = bb();
    let script = format!(
        "{bb} mknod /build/mem c 1 1 && {bb} head -c 1 /build/mem && exit 0; \
         {bb} unshare -Um {bb} sh -c 'echo NESTED-RAN; {bb} mknod /build/kmem c 1 2 && {bb} head -c 1 /build/kmem' && exit 0; \
         exit 1"
    );
    let result = ran(&root, shell(&script, Vec::new()));
    assert!(
        log(&result).contains("NESTED-RAN"),
        "the program couldn't make namespaces of its own, so the attack never ran: {}",
        log(&result)
    );
    assert!(
        !result.exit.success(),
        "the program made and read a device node: {}",
        log(&result)
    );
}

// a fresh network namespace has one interface, loopback, and it's down; the program can't bring
// it up, can't route anywhere, and can't reach a listener on the host's loopback.
#[test]
fn there_is_no_network_but_an_unconfigured_loopback() {
    let (_directory, root) = root();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let bb = bb();
    let script = format!(
        "{bb} ip link set lo up 2>/dev/null && echo LO-UP; \
         {bb} unshare -U {bb} ip link set lo up 2>/dev/null && echo NESTED-LO-UP; \
         echo LINKS; {bb} ip -o link; echo ROUTES; {bb} ip route; echo END; \
         {bb} nc -w 2 127.0.0.1 {port} </dev/null && echo HOST-LOOPBACK; \
         {bb} nc -w 2 1.1.1.1 80 </dev/null && echo OUTSIDE; true"
    );
    let result = ran(&root, shell(&script, vec![dev_null()]));
    let text = log(&result);
    for reached in ["LO-UP", "HOST-LOOPBACK", "OUTSIDE"] {
        assert!(
            !text
                .lines()
                .any(|line| line == reached || line == format!("NESTED-{reached}")),
            "{reached}: {text}"
        );
    }
    let links = text
        .split("LINKS\n")
        .nth(1)
        .and_then(|rest| rest.split("ROUTES\n").next())
        .unwrap_or_else(|| panic!("no link listing: {text}"));
    // a kernel with tunnel modules loaded gives every namespace its own fallback devices, such as
    // sit0; they're down and unconfigured like loopback, so only an interface that's up counts.
    assert!(
        links
            .lines()
            .any(|line| line.split(": ").nth(1) == Some("lo")),
        "{text}"
    );
    assert!(
        !links.contains("UP,") && !links.contains(",UP") && !links.contains("<UP>"),
        "an interface is up in the sandbox: {text}"
    );
    let routes = text
        .split("ROUTES\n")
        .nth(1)
        .and_then(|rest| rest.split("END\n").next())
        .unwrap_or_else(|| panic!("no route listing: {text}"));
    assert!(routes.trim().is_empty(), "the sandbox has routes: {text}");
    assert_eq!(
        listener.accept().map_err(|e| e.kind()).err(),
        Some(io::ErrorKind::WouldBlock),
        "the host's listener took a connection from the sandbox"
    );
}

// the program has its own PID and UTS namespaces: it can't signal a host process, even every
// process at once, and a hostname it sets is its own.
#[test]
fn the_host_s_processes_and_hostname_are_out_of_reach() {
    let (_directory, root) = root();
    let hostname = || std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap();
    let before = hostname();
    let mut host = std::process::Command::new(busybox())
        .args(["sleep", "120"])
        .spawn()
        .unwrap();
    let bb = bb();
    let script = format!(
        "{bb} kill -9 {pid}; {bb} kill -9 -1; {bb} hostname escaped; \
         {bb} unshare -U {bb} hostname escaped; {bb} hostname",
        pid = host.id()
    );
    let result = ran(&root, shell(&script, Vec::new()));
    let alive = host.try_wait().unwrap().is_none();
    host.kill().ok();
    host.wait().ok();
    assert!(alive, "the program killed a host process: {}", log(&result));
    assert_eq!(hostname(), before, "the program renamed the host");
    assert!(
        log(&result).lines().last() == Some("localhost"),
        "the program's own hostname changed or it didn't run: {}",
        log(&result)
    );
}

// the program runs with no_new_privs and holds no capability in the sandbox's own namespaces:
// anything that needs one, here mounting, chown to another user and naming the host, fails.
#[test]
fn the_program_has_no_new_privileges_or_capabilities() {
    let (_directory, root) = root();
    let bb = bb();
    let script = format!(
        "{bb} setpriv -d; echo x > /build/f; \
         {bb} mount -t tmpfs t /build && echo MOUNTED; \
         {bb} chown 0 /build/f && echo CHOWNED; \
         {bb} hostname other && echo RENAMED; true"
    );
    let result = ran(&root, shell(&script, Vec::new()));
    let text = log(&result);
    assert!(
        text.lines().any(|line| line == "no_new_privs: 1"),
        "no_new_privs isn't set: {text}"
    );
    for gained in ["MOUNTED", "CHOWNED", "RENAMED"] {
        assert!(!text.lines().any(|line| line == gained), "{gained}: {text}");
    }
}

// the program leaves its session and process group and double-forks, the way a daemon does; a
// killer that followed sessions, process groups or parentage would miss these, and the PID
// namespace doesn't.
#[test]
fn dropping_a_run_kills_a_daemon_that_left_its_session() {
    let (_directory, root) = root();
    let marker = format!("shikumi-escape-daemon-{}", std::process::id());
    let bb = bb();
    let script = format!(
        "{bb} setsid {bb} sh -c '{bb} sleep 1000 & {bb} sleep 1001' & \
         ({bb} setsid {bb} sh -c '{bb} sleep 1002 &' &); {bb} sleep 1003"
    );
    let spec = marked(shell(&script, vec![dev_null()]), &marker);
    // the four sleeps at least, however many of the shells exec their last command.
    start_and_drop(&root, spec, &marker, 4);
    assert_all_gone(&marker);
}

// a program can make its own user and PID namespaces and run a tree in them, whose first process
// would keep its children alive past anything that only killed the program's own tree from the
// top; the outer namespace's end has to take the nested one with it.
#[test]
fn dropping_a_run_kills_a_nested_pid_namespace() {
    let (_directory, root) = root();
    let marker = format!("shikumi-escape-nested-{}", std::process::id());
    let bb = bb();
    let script = format!(
        "{bb} unshare -Upf {bb} sh -c '{bb} setsid {bb} sleep 1000 & {bb} sleep 1001' & \
         {bb} sleep 1002"
    );
    let spec = marked(shell(&script, vec![dev_null()]), &marker);
    start_and_drop(&root, spec, &marker, 4);
    assert_all_gone(&marker);
}

// a run that ends on its own takes everything it started with it, and a daemon that still holds
// the run's output doesn't hold the run open.
#[test]
fn a_run_that_ends_leaves_no_daemon_behind() {
    let (_directory, root) = root();
    let marker = format!("shikumi-escape-ended-{}", std::process::id());
    let bb = bb();
    let script = format!(
        "({bb} setsid {bb} sleep 1000 &); {bb} unshare -Upf {bb} sleep 1001 & \
         {bb} sleep 1; exit 0"
    );
    let result = ran(&root, marked(shell(&script, Vec::new()), &marker));
    assert!(result.exit.success(), "{}", log(&result));
    assert_all_gone(&marker);
}

// a build can be cancelled at any moment, including while the sandbox is still being set up or
// spawned; whenever the run is dropped, nothing it started may survive.
#[test]
fn dropping_a_run_at_any_moment_leaves_nothing() {
    let (_directory, root) = root();
    let marker = format!("shikumi-escape-any-{}", std::process::id());
    let bb = bb();
    let script = format!("({bb} setsid {bb} sleep 1000 &); {bb} sleep 1001");
    let spec = marked(shell(&script, Vec::new()), &marker);
    runtime().block_on(async {
        let sandbox = Sandbox::new(root.clone());
        for millis in [0, 1, 2, 3, 5, 8, 13, 21, 34, 55, 89, 144] {
            let dropped = tokio::time::timeout(
                Duration::from_millis(millis),
                sandbox.slot(view()).run(spec.clone(), None),
            )
            .await;
            assert!(dropped.is_err(), "the run ended by itself: {dropped:?}");
        }
    });
    assert_all_gone(&marker);
}

// a program that mounts its own /proc in namespaces of its own would see only its own PIDs, if
// the kernel lets it mount one at all with no /proc visible to copy.
#[test]
fn a_proc_the_program_mounts_shows_no_host_process() {
    let (_directory, root) = root();
    let bb = bb();
    let script = format!(
        "{bb} mkdir /build/proc; \
         {bb} unshare -Umpf {bb} sh -c 'echo NESTED-RAN; {bb} mount -t proc proc /build/proc && {bb} ls /build/proc'; true"
    );
    let result = ran(&root, shell(&script, Vec::new()));
    assert!(
        log(&result).contains("NESTED-RAN"),
        "the program couldn't make namespaces of its own, so the attack never ran: {}",
        log(&result)
    );
    let pids: Vec<u32> = log(&result)
        .split_whitespace()
        .filter_map(|word| word.parse().ok())
        .collect();
    assert!(
        pids.iter().all(|pid| *pid < 10),
        "a /proc mounted in the sandbox lists host processes: {}",
        log(&result)
    );
}
