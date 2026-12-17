//! what a run gives a program and what it hands back: the inputs it was given and nothing else,
//! its exit and its output, and whether the sandbox can start here at all.

use std::io;
use std::path::PathBuf;

use shikumi_sandbox::{Availability, Bind, Cause, Exit, Sandbox, SandboxError};

use crate::common::*;

// the sandbox's invariant is that a program sees only what it's given. a file it wasn't given
// can't be read at the host path it has outside. given read-only, the same file reads, so the
// failure is the sandbox's and not the program's.
#[test]
fn a_program_can_read_only_what_it_was_given() {
    let (directory, root) = root();
    let secret = directory.path().join("undeclared");
    std::fs::create_dir(&secret).unwrap();
    std::fs::write(secret.join("file"), b"not yours\n").unwrap();
    let file = secret.join("file").to_string_lossy().into_owned();
    runtime().block_on(async {
        let sandbox = Sandbox::new(root.clone());
        let undeclared = sandbox
            .slot(view())
            .run(spec(&["cat", &file], Vec::new()), None)
            .await
            .unwrap();
        assert!(
            !undeclared.exit.success(),
            "an undeclared file was readable in the sandbox: {}",
            String::from_utf8_lossy(&undeclared.log)
        );
        let declared = sandbox
            .slot(view())
            .run(
                spec(
                    &["cat", &file],
                    vec![Bind {
                        source: secret.clone(),
                        target: secret.clone(),
                        writable: false,
                    }],
                ),
                None,
            )
            .await
            .unwrap();
        assert!(
            declared.exit.success(),
            "{}",
            String::from_utf8_lossy(&declared.log)
        );
        assert_eq!(declared.log, b"not yours\n");
        // named in a view, as a library is, the input is read there and nowhere else.
        let by_name = format!("{}/file", Given::Named.path());
        let script = format!("{bb} cat {by_name}; {bb} cat {file}", bb = bb());
        let named = sandbox
            .slot(view())
            .run(
                Given::Named.give(shell(&script, Vec::new()), secret.clone()),
                None,
            )
            .await
            .unwrap();
        assert!(
            named.log.starts_with(b"not yours\n"),
            "a named input wasn't read at its name: {}",
            String::from_utf8_lossy(&named.log)
        );
        assert!(
            !named.exit.success(),
            "a named input was readable at its host path too: {}",
            String::from_utf8_lossy(&named.log)
        );
    });
}

#[test]
fn a_read_only_input_cant_be_written_and_the_output_can() {
    let (directory, root) = root();
    let input = directory.path().join("input");
    let output = directory.path().join("output");
    std::fs::create_dir(&input).unwrap();
    std::fs::create_dir(&output).unwrap();
    let binds = vec![
        Bind {
            source: input.clone(),
            target: PathBuf::from("/in"),
            writable: false,
        },
        Bind {
            source: output.clone(),
            target: PathBuf::from("/out"),
            writable: true,
        },
    ];
    runtime().block_on(async {
        let sandbox = Sandbox::new(root.clone());
        let written = sandbox
            .slot(view())
            .run(spec(&["touch", "/in/x"], binds.clone()), None)
            .await
            .unwrap();
        assert!(!written.exit.success(), "a read-only input took a write");
        let made = sandbox
            .slot(view())
            .run(spec(&["touch", "/out/x"], binds), None)
            .await
            .unwrap();
        assert!(
            made.exit.success(),
            "{}",
            String::from_utf8_lossy(&made.log)
        );
    });
    assert!(!input.join("x").exists());
    assert!(output.join("x").exists());
}

// read-only binds can cover one another. a bind laid over the directories made for an earlier one
// hides them, and a later target below it lands inside it, at a directory its source has, showing
// its own source.
#[test]
fn a_target_below_a_bind_that_hid_its_directories_still_lands() {
    let (directory, root) = root();
    let (deep, over, below) = (
        directory.path().join("deep"),
        directory.path().join("over"),
        directory.path().join("below"),
    );
    for (dir, file) in [(&deep, "deep"), (&over, "over"), (&below, "below")] {
        std::fs::create_dir(dir).unwrap();
        std::fs::write(dir.join(file), file).unwrap();
    }
    std::fs::create_dir_all(over.join("b/d")).unwrap();
    let bind = |source: &PathBuf, target: &str| Bind {
        source: source.clone(),
        target: PathBuf::from(target),
        writable: false,
    };
    let binds = vec![
        bind(&deep, "/a/b/c"),
        bind(&over, "/a"),
        bind(&below, "/a/b/d"),
    ];
    let ran = ran(&root, spec(&["cat", "/a/over", "/a/b/d/below"], binds));
    assert!(ran.exit.success(), "{}", log(&ran));
    assert_eq!(ran.log, b"overbelow");
}

// the program is exec'd from arguments and an environment the sandbox prepares itself, after
// its processes have blocked every signal. it has to start as any spawned process does, with
// what it was given, nothing blocked and SIGPIPE at its default though Rust ignores it. the
// shells that kill themselves aren't PID 1, which ignores signals it has no handler for.
#[test]
fn a_program_starts_with_its_arguments_environment_and_default_signals() {
    let (_directory, root) = root();
    let bb = bb();
    let script = format!(
        "echo \"$0 $1 $X\"; {bb} sh -c 'kill -PIPE $$'; echo $?; {bb} sh -c 'kill -TERM $$'; echo $?"
    );
    let mut spec = spec(&["sh", "-c", &script, "zero", "one"], Vec::new());
    spec.env.push(("X".into(), "x".into()));
    let ran = ran(&root, spec);
    assert_eq!(ran.exit, Exit::Code(0), "{}", log(&ran));
    // the shell may say how its child ended. the statuses are what's checked.
    let log = log(&ran);
    let lines: Vec<&str> = log.lines().filter(|line| *line != "Terminated").collect();
    assert_eq!(lines, ["zero one x", "141", "143"], "{log}");
}

// a program that can't be executed is the run's failure, with the error the exec gave, not a
// setup step's.
#[test]
fn a_program_that_isnt_there_fails_the_run_with_the_exec_s_error() {
    let (_directory, root) = root();
    let mut spec = spec(&[], Vec::new());
    spec.program = PathBuf::from("/nowhere/program");
    let ended = runtime().block_on(Sandbox::new(root.clone()).slot(view()).run(spec, None));
    let Err(SandboxError::Run(error)) = ended else {
        panic!("a missing program didn't fail the run: {ended:?}");
    };
    assert_eq!(error.kind(), io::ErrorKind::NotFound, "{error}");
}

// a run's processes must not copy the caller's memory. a fork would, and while its copy lived
// every page the caller wrote would fault and be copied. with a few runs alive at once, that would
// be most of what a small unit costs. here the caller rewrites memory it already wrote while a run
// is alive, which costs no fault unless the run's processes copied it.
#[test]
fn a_run_copies_none_of_the_caller_s_memory() {
    const PAGES: usize = 16 * 1024;
    let (_directory, root) = root();
    let mut memory = vec![1u8; PAGES * 4096];
    let faults = || {
        // SAFETY: rusage is plain data, and an all-zero one is valid.
        let mut usage = unsafe { std::mem::zeroed::<libc::rusage>() };
        // SAFETY: getrusage writes one rusage into a live local.
        unsafe { libc::getrusage(libc::RUSAGE_THREAD, &mut usage) };
        usage.ru_minflt
    };
    let faulted = runtime().block_on(async {
        let mut slot = Sandbox::new(root.clone()).slot(view());
        let run = slot.run(spec(&["sleep", "1"], Vec::new()), None);
        let rewrite = async {
            // long enough for the run's processes to have started and set up.
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let before = faults();
            for page in memory.chunks_mut(4096) {
                page[0] = page[0].wrapping_add(1);
            }
            faults() - before
        };
        let (ran, faulted) = tokio::join!(run, rewrite);
        assert_eq!(ran.unwrap().exit, Exit::Code(0));
        faulted
    });
    assert!(
        faulted < (PAGES / 16) as i64,
        "rewriting {PAGES} pages while a run was alive faulted {faulted} times"
    );
}

#[test]
fn a_program_s_exit_code_and_output_come_back() {
    let (_directory, root) = root();
    runtime().block_on(async {
        let ran = Sandbox::new(root.clone())
            .slot(view())
            .run(
                spec(&["sh", "-c", "echo out; echo err >&2; exit 3"], Vec::new()),
                None,
            )
            .await
            .unwrap();
        assert_eq!(ran.exit, Exit::Code(3));
        assert_eq!(ran.log, b"out\nerr\n");
        let t = ran.times;
        assert!(t.spawn_ns <= t.setup_start_ns, "{t:?}");
        assert!(t.setup_start_ns <= t.setup_end_ns, "{t:?}");
        assert!(t.setup_end_ns <= t.exit_ns, "{t:?}");
    });
}

#[test]
fn the_probe_finds_the_sandbox_available_here() {
    let (_directory, root) = root();
    let availability = runtime().block_on(Sandbox::new(root).probe());
    assert_eq!(availability, Availability::Available);
}

const PROBE_ROOT: &str = "SHIKUMI_SANDBOX_PROBE_ROOT";

/// prints what the probe finds, run by the test below in a process the kernel won't let
/// create a user namespace.
#[test]
#[ignore = "a child process of a_probe_the_kernel_refuses_says_why"]
fn probe_and_print() {
    // run on its own, as `--run-ignored` would, it has nothing to do, and passing then
    // would vouch for nothing.
    let root = std::env::var_os(PROBE_ROOT)
        .expect("a_probe_the_kernel_refuses_says_why runs this; it's no test alone");
    let availability = runtime().block_on(Sandbox::new(PathBuf::from(root)).probe());
    println!("probe: {availability:?}");
}

// the kernel refuses a user namespace to a process whose own user has no mapping in the
// namespace it's in, which is how this test makes the sandbox unavailable for real. it runs
// the probe in a process that entered a new user namespace and mapped nobody. the probe has to
// say it's unavailable, at which step and why, not fail or claim it works.
#[test]
fn a_probe_the_kernel_refuses_says_why() {
    let (_directory, root) = root();
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "run::probe_and_print",
            "--ignored",
            "--nocapture",
        ])
        .env(PROBE_ROOT, &root);
    let hook = || {
        // SAFETY: unshare takes no memory.
        if unsafe { libc::unshare(libc::CLONE_NEWUSER) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    };
    // SAFETY: the hook makes one system call, as a child may between the fork and the exec.
    unsafe { std::os::unix::process::CommandExt::pre_exec(&mut command, hook) };
    let output = command.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let line = shikumi_testing::line_from(&stdout, "probe: ")
        .unwrap_or_else(|| panic!("the probe printed nothing: {stdout}"));
    assert!(
        line.contains("Unavailable")
            && line.contains("Unshare")
            && line.contains(&libc::EPERM.to_string()),
        "{line}"
    );
}

// a probe can fail before any setup step runs, here on a root no system call could take. no
// namespace was tried, so it must not say one was refused, nor offer a kernel setting as the fix.
#[test]
fn a_probe_that_fails_before_its_setup_says_no_namespace_was_tried() {
    let root = PathBuf::from(
        <std::ffi::OsString as std::os::unix::ffi::OsStringExt>::from_vec(
            b"/tmp/shikumi-\0-root".to_vec(),
        ),
    );
    let availability = runtime().block_on(Sandbox::new(root).probe());
    let Availability::Unavailable(cause) = availability else {
        panic!("a probe on a root with a NUL in it found the sandbox available");
    };
    assert!(
        matches!(cause, Cause::Failed(_)),
        "the probe blamed a setup step it never ran: {cause:?}"
    );
    assert!(
        cause.to_string().contains("no namespace was tried"),
        "{cause}"
    );
}
