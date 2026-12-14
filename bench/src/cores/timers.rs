//! each timed build's timer in a record, as the machine wrote through it: the machine's stall on
//! storage I/O, each process's bytes dirtied, and each block device's bytes written.

use std::fmt::Write as _;

use shikumi_contract::Text;

use super::contract::Sample;
use crate::record::Stall;

/// a timer to read: what to call it and where it runs, on the record's clock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Window {
    pub label: String,
    pub from_ns: u64,
    pub to_ns: u64,
}

/// what the machine wrote through one timer. its writers' bytes and its devices' aren't parts of
/// one another: a process's are counted as it dirties a page (Linux v7.3.1, mm/page-writeback.c,
/// `folio_account_dirtied`), a device's as writeback sends them, after any compression the
/// filesystem does and maybe after the timer, so neither is taken from the other.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimerWrites {
    pub label: String,
    pub wall_ns: u64,
    /// the machine's stall on storage I/O over it; none where a sample at either end has none.
    pub stall: Option<Stall>,
    /// each process that dirtied pages over it, by pid with its name and bytes, the most first.
    pub writers: Vec<(u32, String, u64)>,
    /// each block device's bytes written over it; none where a sample at either end has none.
    pub devices: Option<Vec<(Text, u64)>>,
}

/// what `samples` say the machine wrote through each of `windows`: each count from the last
/// sample at or before the window's start to the last at or before its end, each process's by
/// [`super::own_io`].
pub fn timer_writes(samples: &[Sample], windows: &[Window]) -> Vec<TimerWrites> {
    // each process's own writes between the window's two samples, by the one rule the record's
    // other I/O readings use: a child is taken off its parent only once a sample says it's gone.
    // a window with no sample before it starts at the first, and one with none by its end has
    // no writers.
    let place = |ns: u64| samples.partition_point(|sample| sample.at_ns <= ns);
    let stretches: Vec<Option<(usize, usize)>> = windows
        .iter()
        .map(|window| {
            let last = place(window.to_ns).checked_sub(1)?;
            Some((place(window.from_ns).saturating_sub(1), last))
        })
        .collect();
    let read: Vec<(usize, usize)> = stretches.iter().flatten().copied().collect();
    let mut owns = super::own_io_each(samples, &read).into_iter();
    windows
        .iter()
        .zip(&stretches)
        .map(|(window, stretch)| {
            let at = |ns: u64| {
                let k = samples.partition_point(|sample| sample.at_ns <= ns);
                (k > 0).then(|| &samples[k - 1])
            };
            let (before, after) = (at(window.from_ns), at(window.to_ns));
            let stall = before
                .zip(after)
                .and_then(|(b, a)| Some(a.io_pressure?.since(b.io_pressure?)));
            let devices = before.zip(after).and_then(|(b, a)| {
                let (b, a) = (b.devices.as_ref()?, a.devices.as_ref()?);
                Some(
                    a.iter()
                        .map(|device| {
                            let earlier = b
                                .iter()
                                .find(|before| before.name == device.name)
                                .map_or(device.sectors, |before| before.sectors);
                            (
                                device.name.clone(),
                                device.sectors.saturating_sub(earlier) * 512,
                            )
                        })
                        .collect(),
                )
            });
            let mut writers: Vec<(u32, String, u64)> = match stretch {
                None => Vec::new(),
                Some(_) => owns
                    .next()
                    .expect("each window with samples has its reading")
                    .0
                    .into_iter()
                    .filter(|own| own.bytes.write_bytes > 0)
                    .map(|own| {
                        (
                            own.key.pid,
                            own.comm.as_str().to_owned(),
                            own.bytes.write_bytes,
                        )
                    })
                    .collect(),
            };
            writers.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)));
            TimerWrites {
                label: window.label.clone(),
                wall_ns: window.to_ns.saturating_sub(window.from_ns),
                stall,
                writers,
                devices,
            }
        })
        .collect()
}

/// the reading as text, each timer's figures, its devices' bytes and its biggest writers.
pub fn render_timer_writes(timers: &[TimerWrites]) -> String {
    let mut out = String::new();
    if timers.is_empty() {
        return out;
    }
    let mib = crate::mib;
    writeln!(
        out,
        "\neach timed build's timer, what the machine wrote through it: its stall on storage I/O, \
         some/full in seconds; the MiB its processes dirtied, counted as each page was dirtied, \
         beside the MiB each block device wrote, counted as writeback sent it, compressed or \
         later; the two are different counts, and neither is a part of the other. then the \
         biggest writers by bytes dirtied, each parent's less what the children it reaped inside \
         the timer carried; what a child wrote after its last sample stays on its reaper:"
    )
    .expect("writing to a String can't fail");
    for timer in timers {
        let stall = crate::record::Stall::shown(timer.stall, crate::record::StallUnit::Seconds);
        let named: u64 = timer.writers.iter().map(|(_, _, bytes)| bytes).sum();
        writeln!(
            out,
            "  {}: {:.2} s, stall {stall}, processes dirtied {:.1} MiB",
            timer.label,
            timer.wall_ns as f64 / 1e9,
            mib(named)
        )
        .expect("writing to a String can't fail");
        match &timer.devices {
            None => {
                writeln!(out, "    devices not read").expect("writing to a String can't fail");
            }
            Some(devices) => {
                for (name, bytes) in devices.iter().filter(|(_, bytes)| *bytes > 0) {
                    writeln!(
                        out,
                        "    device {} wrote {:.1} MiB",
                        name.as_str(),
                        mib(*bytes)
                    )
                    .expect("writing to a String can't fail");
                }
            }
        }
        for (pid, name, bytes) in timer.writers.iter().take(5) {
            writeln!(out, "    {pid} {name} dirtied {:.1} MiB", mib(*bytes))
                .expect("writing to a String can't fail");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cores::contract::ProcessIo;
    use crate::cores::fixtures::*;

    fn writing(pid: u32, bytes: u64) -> crate::cores::contract::Process {
        crate::cores::contract::Process {
            io: Some(ProcessIo {
                read_bytes: 0,
                write_bytes: bytes,
                cancelled_write_bytes: 0,
                read_call_bytes: Some(0),
                write_call_bytes: Some(bytes),
            }),
            ..process(pid, 1, 1000, 0)
        }
    }

    fn at(
        ms: u64,
        stall_us: u64,
        sectors: u64,
        processes: Vec<crate::cores::contract::Process>,
    ) -> Sample {
        Sample {
            io_pressure: Some(Stall {
                some_us: stall_us,
                full_us: stall_us / 2,
            }),
            devices: Some(vec![crate::cores::contract::DeviceWrites {
                name: Text::new("dm-0").unwrap(),
                sectors,
            }]),
            processes,
            ..job_sample(ms, 0)
        }
    }

    // a child of pid 10 dirties 2 MiB inside a timer from 100 to 300 ms and goes quiet, so the
    // samples stop listing it, though no sample says it's gone: it wasn't reaped, so nothing of
    // its count is in its parent's, and the parent keeps the 5 MiB it dirtied itself.
    #[test]
    fn a_live_child_that_went_quiet_is_never_taken_off_its_parent() {
        const MIB: u64 = 1 << 20;
        let child = crate::cores::contract::Process {
            ppid: 10,
            ..writing(11, 2 * MIB)
        };
        let samples = vec![
            at(0, 0, 0, vec![writing(10, 0)]),
            at(100, 0, 0, vec![writing(10, 0)]),
            at(150, 0, 0, vec![writing(10, MIB), child]),
            at(300, 0, 0, vec![writing(10, 5 * MIB)]),
        ];
        let read = timer_writes(
            &samples,
            &[Window {
                label: "round 0 edit Shikumi".to_owned(),
                from_ns: 100_000_000,
                to_ns: 300_000_000,
            }],
        );
        let writers: Vec<(u32, u64)> = read[0]
            .writers
            .iter()
            .map(|(pid, _, bytes)| (*pid, *bytes))
            .collect();
        assert_eq!(writers, [(10, 5 * MIB), (11, 2 * MIB)]);
    }

    // over a timer from 100 to 300 ms, a process that wrote 4 MiB before it and 6 more inside
    // counts its 6; one that began inside counts all it wrote; the device's 16 MiB over it are its
    // own count; the stall is what grew between the ends.
    #[test]
    fn a_timer_s_writes_are_each_process_s_and_the_device_s() {
        const MIB: u64 = 1 << 20;
        let samples = vec![
            at(0, 0, 0, vec![writing(7, 2 * MIB)]),
            at(100, 1_000_000, 1000, vec![writing(7, 4 * MIB)]),
            at(
                200,
                2_000_000,
                20_000,
                vec![writing(7, 8 * MIB), writing(9, MIB)],
            ),
            at(
                300,
                4_000_000,
                1000 + 16 * 2048,
                vec![writing(7, 10 * MIB), writing(9, 4 * MIB)],
            ),
            at(400, 9_000_000, 90_000, vec![writing(7, 20 * MIB)]),
        ];
        let read = timer_writes(
            &samples,
            &[Window {
                label: "round 0 edit Shikumi".to_owned(),
                from_ns: 100_000_000,
                to_ns: 300_000_000,
            }],
        );
        assert_eq!(read.len(), 1);
        assert_eq!(
            read[0].stall,
            Some(Stall {
                some_us: 3_000_000,
                full_us: 1_500_000
            })
        );
        assert_eq!(
            read[0].writers,
            [
                (7, "planted".to_owned(), 6 * MIB),
                (9, "planted".to_owned(), 4 * MIB)
            ]
        );
        assert_eq!(
            read[0].devices,
            Some(vec![(Text::new("dm-0").unwrap(), 16 * MIB)])
        );
    }

    // a parent that reaps a child inside the timer takes the child's whole count into its own,
    // as the kernel does: the parent wrote 1 MiB itself, its child 3 MiB before the timer and 5
    // inside, and a child that ended before the timer gave its 2 MiB to the parent before it
    // too. the parent is counted its 1 MiB and the child its 5, so their sum is what was written.
    #[test]
    fn a_reaping_parent_is_counted_its_own_writes_not_its_children_s() {
        const MIB: u64 = 1 << 20;
        let child = |pid, bytes| crate::cores::contract::Process {
            ppid: 7,
            ..writing(pid, bytes)
        };
        // a sample lists a process gone once it has exited since the sample before, as the
        // recorder does.
        let gone = |mut sample: Sample, pid: u32| {
            sample.gone = vec![child(pid, 0).key()];
            sample
        };
        let samples = vec![
            at(0, 0, 0, vec![writing(7, 0), child(8, 2 * MIB)]),
            gone(
                at(100, 0, 0, vec![writing(7, 2 * MIB), child(9, 3 * MIB)]),
                8,
            ),
            at(200, 0, 0, vec![writing(7, 2 * MIB), child(9, 8 * MIB)]),
            gone(at(300, 0, 0, vec![writing(7, 11 * MIB)]), 9),
        ];
        let read = timer_writes(
            &samples,
            &[Window {
                label: "round 0 edit Shikumi".to_owned(),
                from_ns: 100_000_000,
                to_ns: 300_000_000,
            }],
        );
        assert_eq!(
            read[0].writers,
            [
                (9, "planted".to_owned(), 5 * MIB),
                (7, "planted".to_owned(), MIB)
            ]
        );
    }

    // a device's bytes and the processes' bytes dirtied are printed side by side, each named for
    // what it counts, and no difference of the two is printed as if one were a part of the other.
    #[test]
    fn a_device_s_bytes_and_the_processes_dirtied_are_printed_apart() {
        const MIB: u64 = 1 << 20;
        let text = render_timer_writes(&[TimerWrites {
            label: "round 2 edit Shikumi".to_owned(),
            wall_ns: 15_000_000_000,
            stall: None,
            writers: vec![(7, "shikumi".to_owned(), 3 * MIB)],
            devices: Some(vec![(Text::new("dm-0").unwrap(), 2 * MIB)]),
        }]);
        assert!(text.contains("processes dirtied 3.0 MiB"), "{text}");
        assert!(text.contains("device dm-0 wrote 2.0 MiB"), "{text}");
        assert!(text.contains("7 shikumi dirtied 3.0 MiB"), "{text}");
        assert!(!text.contains("-1.0"), "{text}");
    }
}
