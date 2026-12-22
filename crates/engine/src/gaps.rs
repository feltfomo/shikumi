//! when none of a build's compilers runs, which is when the build may write to a disk, a database
//! or a store of its own. docs/architecture/execution.md, under What runs beside a compiler, says
//! what waits for it.

use std::sync::Mutex;

use tokio::sync::Notify;

shikumi_closed::closed_set! {
    /// what's written for a unit built as a derivation beside other units' compilers, since the
    /// daemon reads what a unit needs from the store. nothing else a build writes may be. `what` is
    /// how the page names it, and `tables` the state database's tables it writes.
    pub enum Excepted (what: &'static str, tables: &'static [&'static str]) {
        Derivation => { what: "a unit's `.drv` add", tables: &[] },
        Fetch => { what: "the daemon's build of a fetch, with its `.drv` add", tables: &[] },
        Readdress => {
            what: "re-addressing a unit's output, and the record of the re-addressed copy",
            tables: &["outputs", "store_refs"],
        },
        Node => { what: "a written node's add", tables: &[] },
        StorePaths => {
            what: "the rows of the record of store paths, each before the add it's for",
            tables: &["store_paths"],
        },
        Worth => {
            what: "what a unit's output is worth",
            tables: &["outputs", "actions", "gave"],
        },
    }
}

/// a build's compilers and its own writes, which never overlap. several of either run at once.
#[derive(Debug, Default)]
pub(crate) struct Gaps {
    now: Mutex<Now>,
    changed: Notify,
}

#[derive(Debug, Default)]
struct Now {
    compiling: usize,
    writing: usize,
}

/// a unit that may have a compiler running, from the last thing it waits for to its program's end.
#[derive(Debug)]
pub(crate) struct Compiling<'a>(&'a Gaps);

/// a stretch in which no compiler of the build's starts.
#[derive(Debug)]
pub(crate) struct Gap<'a>(&'a Gaps);

impl Gaps {
    /// waits out the build's own writes, and holds them back until it's dropped.
    pub(crate) async fn compiling(&self) -> Compiling<'_> {
        self.enter(|now| {
            let free = now.writing == 0;
            now.compiling += usize::from(free);
            free
        })
        .await;
        Compiling(self)
    }

    /// waits until none of the build's compilers runs, and holds the next ones back until it's
    /// dropped. a compiler that could start isn't held back for it before then.
    pub(crate) async fn gap(&self) -> Gap<'_> {
        self.enter(|now| {
            let free = now.compiling == 0;
            now.writing += usize::from(free);
            free
        })
        .await;
        Gap(self)
    }

    async fn enter(&self, enters: impl Fn(&mut Now) -> bool) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if enters(&mut self.now()) {
                return;
            }
            changed.await;
        }
    }

    fn now(&self) -> std::sync::MutexGuard<'_, Now> {
        self.now.lock().expect("no panic holds the build's gaps")
    }
}

impl Drop for Compiling<'_> {
    fn drop(&mut self) {
        self.0.now().compiling -= 1;
        self.0.changed.notify_waiters();
    }
}

impl Drop for Gap<'_> {
    fn drop(&mut self) {
        self.0.now().writing -= 1;
        self.0.changed.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // the page lists what may run beside a compiler, and nothing the code doesn't.
    #[test]
    fn the_page_lists_each_write_a_compiler_may_run_beside() {
        let page = include_str!("../../../docs/architecture/execution.md");
        let (_, section) = page.split_once("### What runs beside a compiler").unwrap();
        let (_, listed) = section
            .split_once("run beside other units' compilers:")
            .unwrap();
        let listed: Vec<String> = listed
            .trim_start()
            .lines()
            .take_while(|line| !line.is_empty())
            .map(|line| {
                line.trim_start_matches("- ")
                    .trim_end_matches([';', '.'])
                    .to_owned()
            })
            .collect();
        let excepted: Vec<&str> = Excepted::ALL.iter().map(|one| one.what()).collect();
        assert_eq!(listed, excepted);
    }

    // a write waits for every compiler, and a compiler that comes while it's under way waits for
    // it, so neither ever runs beside the other.
    #[test]
    fn a_gap_opens_once_no_compiler_runs_and_holds_the_next_back() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let gaps = Gaps::default();
            let (first, second) = (gaps.compiling().await, gaps.compiling().await);
            let gap = gaps.gap();
            tokio::pin!(gap);
            assert!(futures_now(&mut gap).await.is_none());
            drop(first);
            assert!(futures_now(&mut gap).await.is_none());
            drop(second);
            let open = futures_now(&mut gap).await.expect("no compiler runs");
            let next = gaps.compiling();
            tokio::pin!(next);
            assert!(futures_now(&mut next).await.is_none());
            drop(open);
            assert!(futures_now(&mut next).await.is_some());
        });
    }

    /// what `future` gives if it's done when polled now.
    async fn futures_now<F: Future + Unpin>(future: &mut F) -> Option<F::Output> {
        std::future::poll_fn(|context| {
            std::task::Poll::Ready(match std::pin::Pin::new(&mut *future).poll(context) {
                std::task::Poll::Ready(output) => Some(output),
                std::task::Poll::Pending => None,
            })
        })
        .await
    }
}
