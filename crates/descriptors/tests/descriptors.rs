//! a process's descriptor limit and table. each check changes the process's own limit or table, so
//! it runs in a process of its own, rerun from this binary.

use shikumi_descriptors::{Limit, RanOut, SetsItsOwnLimit};

/// set in the process a check runs in.
const CHILD: &str = "SHIKUMI_DESCRIPTORS_CHILD";

/// the soft limit the checks start a process with, below any hard limit a test machine has.
const STARTED_AT: u64 = 1000;

fn in_child() -> bool {
    std::env::var_os(CHILD).is_some()
}

/// the size of this process's descriptor table, as /proc says it.
fn table_size() -> usize {
    std::fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("FDSize:"))
        .expect("/proc/self/status names the descriptor table's size")
        .trim()
        .parse()
        .unwrap()
}

// a build raises its soft limit to its hard one, and every program it starts gets back the soft
// limit the build was started with, so a tool sees what it would have under Cargo.
#[test]
fn a_program_started_gets_back_the_limit_its_starter_was_given() {
    shikumi_testing::passes_alone("given_back", CHILD);
}

#[test]
#[ignore = "run by a_program_started_gets_back_the_limit_its_starter_was_given alone"]
fn given_back() {
    if !in_child() {
        return;
    }
    let hard = Limit::now().hard;
    assert!(
        hard.is_none_or(|hard| hard > STARTED_AT),
        "the hard limit {hard:?} leaves nothing to raise"
    );
    shikumi_testing::set_descriptor_limit(Some(STARTED_AT), hard);
    let raised = shikumi_descriptors::raise_limit();
    assert!(raised.refused.is_none(), "{raised:?}");
    assert_eq!(Limit::now().soft, hard, "the soft limit wasn't raised");
    let output = shikumi_descriptors::command(shikumi_testing::busybox())
        .args(["sh", "-c", "ulimit -S -n"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        STARTED_AT.to_string(),
        "the program didn't get back the limit the process started with"
    );
}

/// set in the owner [`owner_s_program`] starts.
const OWNER: &str = "SHIKUMI_DESCRIPTORS_OWNER";

/// what the owner prints before the soft limit its program saw.
const SAW: &str = "the owner's program saw ";

// an owner is started from a build that raised its limit, with no limit given back, and raises its
// own; a program the owner starts still gets back the soft limit the build was started with, not
// the build's raised one the owner inherited.
#[test]
fn a_program_an_owner_starts_gets_back_the_limit_its_build_was_given() {
    shikumi_testing::passes_alone("owner_s_program", CHILD);
}

#[test]
#[ignore = "run by a_program_an_owner_starts_gets_back_the_limit_its_build_was_given alone"]
fn owner_s_program() {
    if !in_child() {
        return;
    }
    let hard = Limit::now().hard;
    assert!(
        hard.is_none_or(|hard| hard > STARTED_AT),
        "the hard limit {hard:?} leaves nothing to raise"
    );
    shikumi_testing::set_descriptor_limit(Some(STARTED_AT), hard);
    let raised = shikumi_descriptors::raise_limit();
    assert!(raised.refused.is_none(), "{raised:?}");
    let output = shikumi_descriptors::setting_its_own_limit(
        std::env::current_exe().unwrap(),
        SetsItsOwnLimit::Ingest,
    )
    .args(shikumi_testing::only_ignored("owner"))
    .env(OWNER, "1")
    .env_remove(CHILD)
    .output()
    .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        shikumi_testing::line_from(&stdout, SAW),
        Some(format!("{SAW}{STARTED_AT}").as_str()),
        "the owner's program didn't get back the limit the build started with: {stdout}"
    );
}

#[test]
#[ignore = "run by owner_s_program as the owner it starts"]
fn owner() {
    if std::env::var_os(OWNER).is_none() {
        return;
    }
    let raised = shikumi_descriptors::raise_limit();
    assert!(raised.refused.is_none(), "{raised:?}");
    let output = shikumi_descriptors::command(shikumi_testing::busybox())
        .args(["sh", "-c", "ulimit -S -n"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    println!("{SAW}{}", String::from_utf8_lossy(&output.stdout).trim());
}

// a process whose hard limit is its soft one can't raise it, and goes on there. once it runs out
// of descriptors, its error is one the build's message names, and what that says names the limit,
// the hard limit and how to raise it.
#[test]
fn a_process_that_can_t_raise_its_limit_says_what_it_ran_out_at() {
    shikumi_testing::passes_alone("ran_out", CHILD);
}

#[test]
#[ignore = "run by a_process_that_can_t_raise_its_limit_says_what_it_ran_out_at alone"]
fn ran_out() {
    if !in_child() {
        return;
    }
    shikumi_testing::set_descriptor_limit(Some(1024), Some(1024));
    let raised = shikumi_descriptors::raise_limit();
    assert!(raised.refused.is_none(), "{raised:?}");
    assert_eq!(shikumi_descriptors::given_back(), None);
    let mut open = Vec::new();
    let error = loop {
        match std::fs::File::open("/dev/null") {
            Ok(file) => open.push(file),
            Err(error) => break error,
        }
    };
    let errno = error
        .raw_os_error()
        .expect("the open failed in a system call");
    assert!(shikumi_descriptors::ran_out(errno), "{error}");
    let said = RanOut(Limit::now()).to_string();
    assert!(
        said.contains("soft limit of 1024")
            && said.contains("hard limit of 1024")
            && said.contains("LimitNOFILE"),
        "{said}"
    );
}

// grown once, the table holds as many descriptors as it was grown for, opened from several threads,
// without growing again: a growth while threads share the table waits a grace period, which the
// build's threads would wait behind.
#[test]
fn a_grown_table_holds_its_descriptors_without_growing() {
    shikumi_testing::passes_alone("grown_table", CHILD);
}

#[test]
#[ignore = "run by a_grown_table_holds_its_descriptors_without_growing alone"]
fn grown_table() {
    if !in_child() {
        return;
    }
    let size = shikumi_descriptors::grow_table().unwrap().size;
    let table = table_size();
    // up to the size grown for, less what's open already and a margin for the harness's own.
    let open = std::fs::read_dir("/proc/self/fd").unwrap().count();
    let each = size.saturating_sub(open + 16) / 4;
    let threads: Vec<_> = (0..4)
        .map(|_| {
            std::thread::spawn(move || {
                (0..each)
                    .map(|_| std::fs::File::open("/dev/null").unwrap())
                    .collect::<Vec<_>>()
            })
        })
        .collect();
    let files: Vec<_> = threads
        .into_iter()
        .flat_map(|thread| thread.join().unwrap())
        .collect();
    let after = table_size();
    assert!(
        table >= size && after == table,
        "the table held {table} after growing for {size}, and {after} once {} descriptors had \
         opened from four threads",
        files.len()
    );
}
