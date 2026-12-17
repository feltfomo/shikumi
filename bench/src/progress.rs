//! progress for a report's long read, on stderr, so a read that takes a while never looks like a
//! hang and the report on stdout stays as it is however it's redirected.

use std::io::Write;
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// how long a read runs before it says anything.
const QUIET: Duration = Duration::from_secs(1);
/// how often it says it after that.
const EVERY: Duration = Duration::from_secs(1);

/// runs `read`, saying on stderr what it's reading while it runs past a second.
pub fn reading<T>(what: &str, read: impl FnOnce() -> T) -> T {
    reading_to(what, std::io::stderr(), QUIET, EVERY, read)
}

/// [`reading`], saying it to `sink` once `quiet` has passed and each `every` after.
fn reading_to<T>(
    what: &str,
    mut sink: impl Write + Send,
    quiet: Duration,
    every: Duration,
    read: impl FnOnce() -> T,
) -> T {
    let started = Instant::now();
    let (done, finished) = mpsc::channel::<()>();
    shikumi_parallel::thread::beside(|scope| {
        // a ticker that can't start leaves the read to go on unannounced.
        let ticker = scope.start("progress", move || {
            let mut wait = quiet;
            // a sink that's gone, such as a closed terminal, stops the progress, never the read.
            while let Err(mpsc::RecvTimeoutError::Timeout) = finished.recv_timeout(wait) {
                wait = every;
                if writeln!(
                    sink,
                    "{what}: still reading, {:.0} s so far",
                    started.elapsed().as_secs_f64()
                )
                .is_err()
                {
                    return;
                }
            }
        });
        let read = read();
        let _ = done.send(());
        if let Ok(ticker) = ticker {
            let _ = ticker.join();
        }
        read
    })
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::thread;

    use super::*;

    /// a sink a test reads back.
    #[derive(Clone, Default)]
    struct Said(Arc<Mutex<Vec<u8>>>);

    impl Write for Said {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Said {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    // a read that runs past the quiet spell says so on the progress sink. it says it again each
    // spell while it runs, and never after it returns. the report's text carries none of it.
    #[test]
    fn a_slow_read_says_it_s_reading_on_its_own_sink_only() {
        let said = Said::default();
        let report = reading_to(
            "bar late",
            said.clone(),
            Duration::from_millis(20),
            Duration::from_millis(20),
            || {
                thread::sleep(Duration::from_millis(150));
                "the report\n".to_owned()
            },
        );
        assert_eq!(report, "the report\n");
        let text = said.text();
        assert!(
            text.matches("bar late: still reading").count() >= 2,
            "{text:?}"
        );
        thread::sleep(Duration::from_millis(60));
        assert_eq!(
            said.text(),
            text,
            "the progress went on after the read returned"
        );
        assert!(!report.contains("reading"));
    }

    // a read that ends within the quiet spell says nothing at all.
    #[test]
    fn a_quick_read_says_nothing() {
        let said = Said::default();
        let read = reading_to(
            "bar compared",
            said.clone(),
            Duration::from_secs(5),
            Duration::from_secs(5),
            || 7,
        );
        assert_eq!(read, 7);
        assert_eq!(said.text(), "");
    }
}
