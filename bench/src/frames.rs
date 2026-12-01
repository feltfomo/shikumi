//! `shikumi-bench store frames`: how long the worker store's add of one source takes at a frame
//! size, for NARs of each size, against the daemon: the wall, this process's CPU and the daemon's,
//! each add of a NAR no store holds yet, and `store frames-read`, the medians of what it wrote.
//! one invocation measures one frame size, so a job frees what each added before the next; what
//! the figures settled is in docs/records/frame-size.md.

use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::time::Instant;

use shikumi_derivation::{NarNode, References, StoreDir, StoreName};
use shikumi_transport::{Endpoint, SourceNar, StoreTransport, WorkerStore};

/// what a frame-size measurement runs.
#[derive(Debug, Clone)]
pub struct Frames {
    pub socket: PathBuf,
    /// the bytes of a NAR in each frame.
    pub frame: NonZeroUsize,
    /// each NAR's size, its one file's bytes.
    pub sizes: Vec<u64>,
    pub rounds: u32,
    /// the daemon's cgroup, whose `cpu.stat` counts every connection's work; none to leave the
    /// daemon's CPU unread.
    pub daemon_cgroup: Option<PathBuf>,
    /// in every NAR's name and bytes, so no add finds its path already valid.
    pub salt: String,
    /// the file the machine's load averages are read from, `/proc/loadavg` on Linux.
    pub loadavg: PathBuf,
}

/// where Linux gives the machine's load averages.
pub const LOADAVG: &str = "/proc/loadavg";

/// the three load averages in `loadavg`, as each sample, and every other timing beside its
/// figures, records them.
pub fn load(loadavg: &Path) -> Result<String, String> {
    let text = std::fs::read_to_string(loadavg)
        .map_err(|e| format!("reading the load from {}: {e}", loadavg.display()))?;
    Ok(text
        .split_whitespace()
        .take(3)
        .collect::<Vec<_>>()
        .join(" "))
}

/// one add as it was timed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sample {
    pub frame: usize,
    pub size: u64,
    pub round: u32,
    pub wall_ns: u64,
    /// this process's user and system CPU over the add.
    pub client_cpu_ns: u64,
    /// the daemon cgroup's CPU over the add, every connection's; none where it isn't read.
    pub daemon_cpu_ns: Option<u64>,
    /// the machine's load averages as the add started.
    pub load: String,
    /// the store path the add made, for the job that frees it.
    pub path: String,
}

impl Sample {
    /// the sample as a tab-separated line, in the order [`HEADER`] names.
    pub fn line(&self) -> String {
        format!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            self.frame,
            self.size,
            self.round,
            self.wall_ns,
            self.client_cpu_ns,
            self.daemon_cpu_ns
                .map_or("-".to_owned(), |ns| ns.to_string()),
            self.load,
            self.path
        )
    }
}

/// the columns of [`Sample::line`].
pub const HEADER: &str = "frame\tsize\tround\twall_ns\tclient_cpu_ns\tdaemon_cpu_ns\tload\tpath";

/// adds a fresh NAR of each size, `rounds` times, through a store at `frames.frame`, and hands
/// each add's sample to `each` as it lands.
pub async fn measure(
    frames: &Frames,
    each: &mut dyn FnMut(&Sample) -> Result<(), String>,
) -> Result<(), String> {
    let dir = StoreDir::default();
    let store = WorkerStore::connect(
        Endpoint::Socket(frames.socket.clone()),
        dir.clone(),
        NonZeroUsize::MIN,
    )
    .await
    .map_err(|e| format!("connecting to {}: {e}", frames.socket.display()))?
    .with_frame(frames.frame);
    for round in 0..frames.rounds {
        for &size in &frames.sizes {
            let name = format!("frames-{}-{size}-{round}-{}", frames.frame, frames.salt);
            let bytes = contents(&name, size);
            let nar = NarNode::regular(false, bytes)
                .to_nar()
                .map_err(|e| format!("making the NAR of {name}: {e}"))?;
            let store_name = StoreName::new(&name).map_err(|e| format!("{name}: {e}"))?;
            let address = dir
                .source_address(&store_name, nar.hash, References::default())
                .map_err(|e| format!("{name}'s address: {e}"))?;
            let nar_size = nar.bytes.len() as u64;
            let bytes = nar.bytes;
            let path = dir.display(address.path());
            let source = SourceNar {
                address,
                nar_size,
                nar: shikumi_transport::produced(move |out| out.write_all(&bytes)),
            };
            let load = load(&frames.loadavg)?;
            let daemon_before = frames.daemon_cgroup.as_deref().and_then(daemon_usec);
            let client_before = client_cpu()?;
            let started = Instant::now();
            store
                .add_sources(vec![source])
                .await
                .map_err(|e| format!("adding {name}: {e}"))?;
            let wall_ns = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
            let client_cpu_ns = client_cpu()?.saturating_sub(client_before);
            let daemon_cpu_ns = match (
                daemon_before,
                frames.daemon_cgroup.as_deref().and_then(daemon_usec),
            ) {
                (Some(before), Some(after)) => Some(after.saturating_sub(before) * 1000),
                _ => None,
            };
            each(&Sample {
                frame: frames.frame.get(),
                size,
                round,
                wall_ns,
                client_cpu_ns,
                daemon_cpu_ns,
                load,
                path,
            })?;
        }
    }
    Ok(())
}

/// `size` bytes no other add gives: the name, then a counter, over and over.
fn contents(name: &str, size: u64) -> Vec<u8> {
    let size = usize::try_from(size).unwrap_or(usize::MAX);
    let mut bytes = Vec::with_capacity(size);
    let mut count = 0u64;
    while bytes.len() < size {
        bytes.extend_from_slice(name.as_bytes());
        bytes.extend_from_slice(&count.to_le_bytes());
        count += 1;
    }
    bytes.truncate(size);
    bytes
}

fn client_cpu() -> Result<u64, String> {
    let usage = crate::measure::rusage(libc::RUSAGE_SELF)
        .map_err(|e| format!("reading this process's CPU: {e}"))?;
    Ok(usage.user_ns + usage.system_ns)
}

/// the `usage_usec` of the cgroup at `cgroup`, from its `cpu.stat`.
fn daemon_usec(cgroup: &Path) -> Option<u64> {
    usage_usec(&std::fs::read_to_string(cgroup.join("cpu.stat")).ok()?)
}

fn usage_usec(stat: &str) -> Option<u64> {
    stat.lines()
        .find_map(|line| line.strip_prefix("usage_usec "))
        .and_then(|value| value.trim().parse().ok())
}

/// the samples in the lines [`Sample::line`] wrote, [`HEADER`] lines passed over.
pub fn read(text: &str) -> Result<Vec<Sample>, String> {
    text.lines()
        .enumerate()
        .filter(|(_, line)| !line.is_empty() && *line != HEADER)
        .map(|(at, line)| {
            let fields: Vec<&str> = line.split('\t').collect();
            let [frame, size, round, wall, client, daemon, load, path] = fields.as_slice() else {
                return Err(format!("line {}: not a sample: {line}", at + 1));
            };
            let number = |text: &str| -> Result<u64, String> {
                text.parse()
                    .map_err(|e| format!("line {}: {text}: {e}", at + 1))
            };
            Ok(Sample {
                frame: usize::try_from(number(frame)?).map_err(|e| e.to_string())?,
                size: number(size)?,
                round: u32::try_from(number(round)?).map_err(|e| e.to_string())?,
                wall_ns: number(wall)?,
                client_cpu_ns: number(client)?,
                daemon_cpu_ns: match *daemon {
                    "-" => None,
                    text => Some(number(text)?),
                },
                load: (*load).to_owned(),
                path: (*path).to_owned(),
            })
        })
        .collect()
}

/// one NAR size at one frame size, over its rounds: each figure the median.
#[derive(Debug, Clone, PartialEq)]
pub struct Summary {
    pub size: u64,
    pub frame: usize,
    pub rounds: usize,
    pub wall_ns: u64,
    pub client_cpu_ns: u64,
    /// none where no round read the daemon's CPU.
    pub daemon_cpu_ns: Option<u64>,
}

impl Summary {
    /// the throughput the median wall gives, in MiB a second.
    pub fn mib_per_second(&self) -> f64 {
        self.size as f64 / f64::from(1 << 20) / (self.wall_ns.max(1) as f64 / 1e9)
    }
}

/// the samples' medians by NAR size, then frame size, each in ascending order.
pub fn summarize(samples: &[Sample]) -> Vec<Summary> {
    let mut groups: std::collections::BTreeMap<(u64, usize), Vec<&Sample>> =
        std::collections::BTreeMap::new();
    for sample in samples {
        groups
            .entry((sample.size, sample.frame))
            .or_default()
            .push(sample);
    }
    groups
        .into_iter()
        .map(|((size, frame), group)| {
            let daemon: Vec<u64> = group.iter().filter_map(|s| s.daemon_cpu_ns).collect();
            Summary {
                size,
                frame,
                rounds: group.len(),
                wall_ns: median(group.iter().map(|s| s.wall_ns).collect()),
                client_cpu_ns: median(group.iter().map(|s| s.client_cpu_ns).collect()),
                daemon_cpu_ns: (!daemon.is_empty()).then(|| median(daemon)),
            }
        })
        .collect()
}

/// the median of `values`, the mean of the middle two for an even count; zero for none.
fn median(mut values: Vec<u64>) -> u64 {
    values.sort_unstable();
    match values.len() {
        0 => 0,
        count if count % 2 == 1 => values[count / 2],
        count => (values[count / 2 - 1] + values[count / 2]) / 2,
    }
}

/// the summaries as a table, a line each: milliseconds and MiB a second.
pub fn render(summaries: &[Summary]) -> String {
    let mut text =
        String::from("size\tframe\trounds\twall_ms\tMiB/s\tclient_cpu_ms\tdaemon_cpu_ms\n");
    for summary in summaries {
        let ms = |ns: u64| ns as f64 / 1e6;
        text.push_str(&format!(
            "{}\t{}\t{}\t{:.2}\t{:.1}\t{:.2}\t{}\n",
            summary.size,
            summary.frame,
            summary.rounds,
            ms(summary.wall_ns),
            summary.mib_per_second(),
            ms(summary.client_cpu_ns),
            summary
                .daemon_cpu_ns
                .map_or("-".to_owned(), |ns| format!("{:.2}", ms(ns)))
        ));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    // planted rounds come back as their medians, grouped by NAR size and frame size, an odd and an
    // even count of rounds, and a group with no daemon reading marked so.
    #[test]
    fn planted_rounds_come_back_as_their_medians() {
        let sample = |frame: usize, size: u64, round: u32, wall: u64, daemon: Option<u64>| Sample {
            frame,
            size,
            round,
            wall_ns: wall,
            client_cpu_ns: wall / 10,
            daemon_cpu_ns: daemon,
            load: "1.00 1.00 1.00".to_owned(),
            path: "/nix/store/x".to_owned(),
        };
        let samples = [
            sample(4096, 1 << 20, 0, 3_000_000, Some(2_000_000)),
            sample(4096, 1 << 20, 1, 1_000_000, Some(1_000_000)),
            sample(4096, 1 << 20, 2, 2_000_000, Some(3_000_000)),
            sample(65536, 1 << 20, 0, 4_000_000, None),
            sample(65536, 1 << 20, 1, 6_000_000, None),
        ];
        let text: String = std::iter::once(HEADER.to_owned())
            .chain(samples.iter().map(Sample::line))
            .map(|line| line + "\n")
            .collect();
        let summaries = summarize(&read(&text).unwrap());
        assert_eq!(summaries.len(), 2);
        assert_eq!(
            (
                summaries[0].frame,
                summaries[0].rounds,
                summaries[0].wall_ns
            ),
            (4096, 3, 2_000_000)
        );
        assert_eq!(summaries[0].daemon_cpu_ns, Some(2_000_000));
        assert_eq!(
            (
                summaries[1].frame,
                summaries[1].wall_ns,
                summaries[1].daemon_cpu_ns
            ),
            (65536, 5_000_000, None)
        );
        assert!((summaries[0].mib_per_second() - 500.0).abs() < 1e-9);
        assert!(render(&summaries).contains("1048576\t65536\t2\t5.00\t200.0\t0.50\t-"));
        assert!(read("not\ta sample").is_err());
    }

    // each add's bytes are its own, so no two adds of a run share a NAR, and the size is exact.
    #[test]
    fn every_add_gets_bytes_of_its_own_at_its_size() {
        let a = contents("frames-4096-1024-0-s", 1024);
        let b = contents("frames-4096-1024-1-s", 1024);
        assert_eq!((a.len(), b.len()), (1024, 1024));
        assert_ne!(a, b);
        assert_eq!(contents("x", 0), Vec::<u8>::new());
    }

    #[test]
    fn a_cgroup_s_usage_is_read_from_its_cpu_stat() {
        assert_eq!(usage_usec("usage_usec 1234\nuser_usec 1000\n"), Some(1234));
        assert_eq!(usage_usec("user_usec 1000\n"), None);
    }

    // a load that can't be read fails the run, naming the file, rather than leaving a sample
    // without the load its figures stand beside.
    #[test]
    fn a_load_that_cant_be_read_fails_naming_its_file() {
        let directory = tempfile::tempdir().unwrap();
        let planted = directory.path().join("loadavg");
        std::fs::write(&planted, "3.76 3.60 4.24 2/1960 44393\n").unwrap();
        assert_eq!(load(&planted).unwrap(), "3.76 3.60 4.24");
        let missing = directory.path().join("missing");
        let refused = load(&missing).unwrap_err();
        assert!(
            refused.contains(&missing.display().to_string()),
            "{refused}"
        );
    }
}
