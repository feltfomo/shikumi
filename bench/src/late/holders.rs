//! which threads may have held the lock a stretch's thread waited on, from the other threads'
//! switch-outs. such a thread switched out while the waiter waited, not in a futex wait of its
//! own, with the code the waiter took the lock from among its user frames. the frames show it was
//! inside that code, not that it held the lock, since the code can switch out before taking it or
//! after letting it go.

use super::breakdown::{called_from, chain_to};
use super::script::Switch;

/// a thread seen inside the code that takes a stretch's waiter's lock while the waiter waited:
/// where it switched out, and why it was off its CPU.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holding {
    pub tid: i64,
    /// when it switched out, in nanoseconds after its build's trace started.
    pub at_ns: u64,
    /// the code that takes the lock, which both it and the waiter were in.
    pub inside: String,
    /// its kernel chain past the scheduler's frames, to where it entered the kernel.
    pub kernel: String,
    /// its innermost user frames, which say whose call took it into the kernel.
    pub user: String,
}

/// the frames a lock's own machinery puts between the code that took it and the futex call: the C
/// library's `syscall` and the standard library's lock, and a frame no symbol names.
const PLUMBING: &[&str] = &[
    "syscall",
    "[",
    "std::sys::",
    "<std::sys::",
    "core::",
    "<core::",
];

/// the code that took the lock a futex wait's user frames wait on: past its machinery, the first
/// frame of the caller's own.
fn lock_site(user: &[String]) -> Option<&str> {
    user.iter()
        .map(String::as_str)
        .find(|frame| !PLUMBING.iter().any(|plumbing| frame.starts_with(plumbing)))
}

fn waits_on_a_futex(switch: &Switch) -> bool {
    switch
        .kernel
        .iter()
        .any(|frame| frame.contains("futex_wait"))
}

/// what a stretch's holder reading found: the code that took each lock its thread waited on in a
/// futex, and the threads seen holding one. a site with no holder is a lock whose holder never
/// switched out while the waiter waited.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Holders {
    pub looked_in: Vec<String>,
    pub found: Vec<Holding>,
}

/// the threads that held a lock thread `waiter` waited on over `(lo, hi)`, in nanoseconds after
/// `start_ns`, the build's trace's start on the capture's clock, beside the locks it looked for. a
/// holder can have switched out before the waiter blocked, so the switches read reach back as far
/// again as the stretch is long.
pub(super) fn holders(
    start_ns: u64,
    (lo, hi): (u64, u64),
    waiter: i64,
    switches: &[Switch],
) -> Holders {
    let from = (start_ns + lo).saturating_sub(hi - lo);
    let to = start_ns + hi;
    let within: Vec<&Switch> =
        crate::perf_data::within(switches, |switch| switch.at_ns, (from, to))
            .iter()
            .collect();
    let mut sites: Vec<&str> = within
        .iter()
        .filter(|switch| switch.tid == waiter && waits_on_a_futex(switch))
        .filter_map(|switch| lock_site(&switch.user))
        .collect();
    sites.sort_unstable();
    sites.dedup();
    let found = within
        .iter()
        .filter(|switch| switch.tid != waiter && !waits_on_a_futex(switch))
        .filter_map(|switch| {
            let inside = sites
                .iter()
                .find(|site| switch.user.iter().any(|frame| frame == *site))?;
            Some(Holding {
                tid: switch.tid,
                at_ns: switch.at_ns.saturating_sub(start_ns),
                inside: (*inside).to_owned(),
                kernel: chain_to(&switch.kernel, usize::MAX),
                user: called_from(&switch.user),
            })
        })
        .collect();
    Holders {
        looked_in: sites.into_iter().map(str::to_owned).collect(),
        found,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::late::fixtures::{MS, switch};

    fn with_user(mut switch: Switch, user: &[&str]) -> Switch {
        switch.user = user.iter().map(|frame| (*frame).to_owned()).collect();
        switch
    }

    // a waiter blocks in a futex at 120 ms under `app::take_lock`, past the lock's machinery,
    // over a stretch from 100 to 200 ms. thread 2 switched out inside `app::take_lock` at 50 ms,
    // in the stretch's length again before it, and is named. thread 3 switched out elsewhere,
    // thread 4 waited in a futex inside the same code, the waiter itself was switched out there at
    // 160 ms, and thread 5 switched out inside it after the stretch, and none of them is.
    #[test]
    fn a_thread_switched_out_inside_the_waiter_s_lock_code_is_named() {
        let futex = &["schedule", "futex_wait_queue"];
        let switches = vec![
            with_user(
                switch(2, 0, 50, &["schedule"]),
                &["app::take_lock", "app::main"],
            ),
            with_user(
                switch(1, 0, 120, futex),
                &[
                    "syscall",
                    "std::sys::sync::mutex::futex::Mutex::lock_contended",
                    "app::take_lock",
                    "app::main",
                ],
            ),
            with_user(switch(3, 0, 130, &["schedule"]), &["app::other"]),
            with_user(switch(4, 0, 140, futex), &["syscall", "app::take_lock"]),
            with_user(switch(1, 0, 160, &["schedule"]), &["app::take_lock"]),
            with_user(switch(5, 0, 300, &["schedule"]), &["app::take_lock"]),
        ];
        let read = holders(0, (100 * MS, 200 * MS), 1, &switches);
        assert_eq!(read.looked_in, ["app::take_lock"]);
        let named: Vec<(i64, u64)> = read
            .found
            .iter()
            .map(|holding| (holding.tid, holding.at_ns))
            .collect();
        assert_eq!(named, [(2, 50 * MS)], "{read:?}");
    }
}
