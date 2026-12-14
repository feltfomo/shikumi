//! the load a row holds on the machine's memory so its Shikumi build starts near the reserve and
//! the build's own growth drains it: one memfd's pages, sized from one reading of the machine's
//! available memory, written in full, held across the build's timer and given back on every path.
//! the kernel frees a memfd's pages with its last descriptor, which only the bench holds, so a
//! bench that ends however it ends gives them back.

use std::os::fd::OwnedFd;
use std::path::Path;
use std::time::Duration;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use shikumi_state::memory::{Machine, RESERVE};

/// how often a held load reads the machine, as the engine's reserve does while a run is in memory.
const EVERY: Duration = Duration::from_millis(100);

/// how many of the programs holding the most resident memory a load names.
const PROGRAMS: usize = 8;

/// the bytes a fill writes per call: one buffer of it is allocated per fill, and a 20 GB load
/// takes about 1300 calls.
const SLICE: usize = 16 << 20;

/// a program's resident memory, summed over its processes, as a load names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Program {
    /// the program's name, as the kernel keeps it.
    pub name: String,
    /// its processes' resident memory together, in bytes.
    pub resident_bytes: u64,
}

/// how a held load ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Released {
    /// at its row's end, after the build's timer stopped.
    End,
    /// early, as a reading fell under the reserve: the engine hadn't drained in time, so the
    /// bench gave its load back rather than press on the machine.
    UnderReserve,
}

/// what a row's load was and did, as its record keeps it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub struct HeldLoad {
    /// the bytes the load held.
    pub bytes: u64,
    /// the available memory the load was sized to leave: the reserve, its margin and a run's
    /// room for every slot, each the engine's own value.
    pub target_bytes: u64,
    /// `MemAvailable` as read to size the load.
    pub available_before_bytes: u64,
    /// `MemAvailable` just after the load was held.
    pub available_after_bytes: u64,
    pub released: Released,
    /// for a load given back early, how long after it was held, in nanoseconds; null for one
    /// held to its row's end.
    #[serde(deserialize_with = "Option::deserialize")]
    pub released_after_ns: Option<u64>,
    /// the programs holding the most resident memory as the load was sized, the most first: a
    /// drain another session's programs caused is told apart from one the load caused.
    pub programs: Vec<Program>,
}

/// a load sized from one reading, not yet held.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sized {
    pub bytes: u64,
    pub target_bytes: u64,
    pub available_bytes: u64,
    pub programs: Vec<Program>,
}

/// the available memory a load leaves for a build of `slots`: the engine's own line, the reserve,
/// the margin above it a reading drains at and a run's charge for each slot, so the first runs place
/// in memory and the build's growth past them drains it while the machine is still over the
/// reserve.
pub fn target(slots: usize) -> u64 {
    shikumi_engine::near_reserve(slots)
}

/// a load for a build of `slots`, from one reading of `machine` and the programs `proc` lists:
/// the reading less [`target`]. a reading that can't be taken, or that's already at or under the
/// target, refuses the row by name, since a row that can't drain measures nothing it's for.
pub fn size(machine: &Machine, proc: &Path, slots: usize) -> Result<Sized, String> {
    let target_bytes = target(slots);
    let available_bytes = machine
        .available()
        .ok_or("the machine's available memory can't be read, so no load is sized")?;
    if available_bytes <= target_bytes {
        return Err(format!(
            "the machine has {available_bytes} bytes available, not more than the {target_bytes} \
             a load leaves, so the row can't be held near the reserve"
        ));
    }
    Ok(Sized {
        bytes: available_bytes - target_bytes,
        target_bytes,
        available_bytes,
        programs: programs(proc),
    })
}

/// the programs holding the most resident memory under `proc`, each summed over its processes by
/// the name the kernel keeps, the most first. a process that ends while it's read is left out.
pub fn programs(proc: &Path) -> Vec<Program> {
    let mut held: std::collections::BTreeMap<String, u64> = std::collections::BTreeMap::new();
    let Ok(entries) = std::fs::read_dir(proc) else {
        return Vec::new();
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        if !entry
            .file_name()
            .to_string_lossy()
            .bytes()
            .all(|b| b.is_ascii_digit())
        {
            continue;
        }
        let Ok(status) = std::fs::read_to_string(dir.join("status")) else {
            continue;
        };
        let field = |name: &str| {
            status
                .lines()
                .find_map(|line| line.strip_prefix(name))
                .map(str::trim)
        };
        let (Some(name), Some(resident)) = (field("Name:"), field("VmRSS:")) else {
            continue;
        };
        let Some(kib) = resident
            .strip_suffix("kB")
            .and_then(|kib| kib.trim().parse::<u64>().ok())
        else {
            continue;
        };
        *held.entry(name.to_owned()).or_default() += kib << 10;
    }
    let mut programs: Vec<Program> = held
        .into_iter()
        .map(|(name, resident_bytes)| Program {
            name,
            resident_bytes,
        })
        .collect();
    programs.sort_by(|a, b| {
        b.resident_bytes
            .cmp(&a.resident_bytes)
            .then(a.name.cmp(&b.name))
    });
    programs.truncate(PROGRAMS);
    programs
}

/// a load held on the machine: its memfd, and the watch that gives it back under the reserve.
#[derive(Debug)]
pub struct Load {
    sized: Sized,
    available_after_bytes: u64,
    stop: Option<std::sync::mpsc::Sender<()>>,
    watch: Option<std::thread::JoinHandle<Option<u64>>>,
}

impl Load {
    /// holds `sized`'s bytes in a memfd and watches `machine` every [`EVERY`] until it's released,
    /// shrinking the memfd to nothing at the first reading under the reserve.
    pub fn hold(sized: Sized, machine: Machine) -> std::io::Result<Self> {
        let fd: OwnedFd =
            rustix::fs::memfd_create("shikumi-bench-load", rustix::fs::MemfdFlags::CLOEXEC)?;
        fill(&fd, sized.bytes)?;
        let available_after_bytes = machine.available().unwrap_or(0);
        let started = std::time::Instant::now();
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        let watch = std::thread::Builder::new()
            .name("bench-load".to_owned())
            .spawn(move || {
                while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                    stopped.recv_timeout(EVERY)
                {
                    if machine
                        .available()
                        .is_some_and(|available| available < RESERVE)
                    {
                        let _ = rustix::fs::ftruncate(&fd, 0);
                        return Some(
                            u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
                        );
                    }
                }
                drop(fd);
                None
            })?;
        Ok(Self {
            sized,
            available_after_bytes,
            stop: Some(stop),
            watch: Some(watch),
        })
    }

    /// gives the load back and says what it was and did.
    pub fn release(mut self) -> HeldLoad {
        let early = self.end();
        HeldLoad {
            bytes: self.sized.bytes,
            target_bytes: self.sized.target_bytes,
            available_before_bytes: self.sized.available_bytes,
            available_after_bytes: self.available_after_bytes,
            released: match early {
                Some(_) => Released::UnderReserve,
                None => Released::End,
            },
            released_after_ns: early,
            programs: std::mem::take(&mut self.sized.programs),
        }
    }

    /// stops the watch, which drops the memfd as it returns, and gives back when it shrank the
    /// load early, if it did.
    fn end(&mut self) -> Option<u64> {
        drop(self.stop.take());
        self.watch.take()?.join().ok().flatten()
    }
}

/// writes `bytes` zero bytes into `fd` from its start, a slice at a time.
///
/// the load is written rather than fallocated. shmem's fallocate leaves each page it makes
/// uninitialized until the call returns, and quits with ENOMEM once reclaim has tried to swap
/// more of those pages than it has made (mm/shmem.c at v7.3, `shmem_fallocate` and
/// `shmem_writeout`). a load sized this close to available memory meets that whenever filling it
/// needs swap. a written page is initialized, so reclaim swaps it as it would any other, and the
/// watch gives the load back if the machine falls under the reserve.
fn fill(fd: &OwnedFd, bytes: u64) -> std::io::Result<()> {
    let slice = vec![0u8; SLICE];
    let mut written = 0u64;
    while written < bytes {
        let left = usize::try_from(bytes - written).unwrap_or(usize::MAX);
        match rustix::io::write(fd, &slice[..left.min(SLICE)]) {
            Ok(n) => written += n as u64,
            Err(rustix::io::Errno::INTR) => {}
            Err(errno) => return Err(errno.into()),
        }
    }
    Ok(())
}

impl Drop for Load {
    // a row that fails before its release still gives the load back here.
    fn drop(&mut self) {
        self.end();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// a meminfo file under `directory` saying `available` bytes are available.
    fn planted(directory: &Path, available: u64) -> Machine {
        let meminfo = directory.join("meminfo");
        std::fs::write(
            &meminfo,
            format!(
                "MemTotal:       {} kB\nMemAvailable:   {} kB\n",
                64 << 20,
                available >> 10
            ),
        )
        .unwrap();
        Machine::at(&meminfo)
    }

    // a load is the reading less the target, and the target is the engine's reserve, margin and
    // a run's charge for each slot; a reading at the target or under it refuses the row.
    #[test]
    fn a_load_leaves_the_engine_s_drain_line_and_a_low_reading_refuses_the_row() {
        let directory = tempfile::tempdir().unwrap();
        let target = RESERVE + shikumi_engine::MARGIN + 4 * shikumi_engine::RUN_CHARGE;
        assert_eq!(super::target(4), target);
        let sized = size(
            &planted(directory.path(), target + (5 << 30)),
            directory.path(),
            4,
        )
        .unwrap();
        assert_eq!((sized.bytes, sized.target_bytes), (5 << 30, target));
        let refused = size(&planted(directory.path(), target), directory.path(), 4).unwrap_err();
        assert!(
            refused.contains("can't be held near the reserve"),
            "{refused}"
        );
    }

    // the programs are summed by name over their processes, the most first, and no more than
    // eight are named.
    #[test]
    fn the_programs_holding_the_most_are_summed_by_name() {
        let proc = tempfile::tempdir().unwrap();
        let process = |pid: u32, name: &str, kib: u64| {
            let dir = proc.path().join(pid.to_string());
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(
                dir.join("status"),
                format!("Name:\t{name}\nVmRSS:\t   {kib} kB\n"),
            )
            .unwrap();
        };
        process(1, "rustc", 100);
        process(2, "rustc", 300);
        process(3, "shikumi", 200);
        for pid in 10..20 {
            process(pid, &format!("small-{pid}"), 1);
        }
        std::fs::create_dir(proc.path().join("self")).unwrap();
        let named = programs(proc.path());
        assert_eq!(named.len(), PROGRAMS);
        assert_eq!(
            named[..2],
            [
                Program {
                    name: "rustc".to_owned(),
                    resident_bytes: 400 << 10
                },
                Program {
                    name: "shikumi".to_owned(),
                    resident_bytes: 200 << 10
                },
            ]
        );
    }

    // a fill leaves every byte of the load written. shmem answers SEEK_DATA with a hole for a page
    // it hasn't initialized, as a fallocated one is until written (mm/filemap.c at v7.3,
    // `folio_seek_hole_data`, for a mapping with no `is_partially_uptodate`, as shmem's has
    // none). this pins that the fill writes. that a written fill holds where a fallocated one
    // quits needs a fill that has to swap, which only a memory-capped scope makes, so that proof
    // is the bench run in one, not a test.
    #[test]
    fn a_fill_writes_every_page_of_the_load() {
        let fd = rustix::fs::memfd_create("load-test", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
        // past several slices and into a partial one.
        let bytes = 4 * SLICE as u64 + 4096;
        fill(&fd, bytes).unwrap();
        let seek = |whence| rustix::fs::seek(&fd, whence);
        assert_eq!(seek(rustix::fs::SeekFrom::Data(0)), Ok(0));
        assert_eq!(seek(rustix::fs::SeekFrom::Hole(0)), Ok(bytes));
    }

    // a load whose machine reads under the reserve while it's held is given back early, and says
    // so; one released at its row's end says that.
    #[test]
    fn a_reading_under_the_reserve_gives_the_load_back_early() {
        let directory = tempfile::tempdir().unwrap();
        let machine = planted(directory.path(), target(1) + (1 << 20));
        let sized = size(&machine, directory.path(), 1).unwrap();
        let load = Load::hold(sized.clone(), machine.clone()).unwrap();
        let held = load.release();
        assert_eq!(
            (held.released, held.released_after_ns),
            (Released::End, None)
        );
        let load = Load::hold(sized, machine).unwrap();
        planted(directory.path(), RESERVE - 1);
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while load
            .watch
            .as_ref()
            .is_some_and(|watch| !watch.is_finished())
        {
            assert!(
                std::time::Instant::now() < deadline,
                "the load wasn't given back"
            );
            std::thread::yield_now();
        }
        let held = load.release();
        assert_eq!(held.released, Released::UnderReserve);
        assert!(held.released_after_ns.is_some());
    }
}
