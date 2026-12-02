//! the machine's memory as the gate admits checks against it: what's available now and what the
//! machine has at all, each bounded by the gate's own cgroup where that sets a limit, as cores
//! are by `available_parallelism`. Linux's files are read; a machine without them gives none,
//! and the gate then runs the checks that declare memory one at a time.

use std::fs;
use std::io;
#[cfg(test)]
use std::path::Path;

/// the machine's memory, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Machine {
    /// available as the gate starts: the room its declared checks are admitted into.
    pub(crate) memory: u64,
    /// all the gate may ever use, above which a check can never run.
    pub(crate) total: u64,
}

/// the files the memory is read from, one place a test plants its own.
#[derive(Debug, Clone)]
pub(crate) struct Sources {
    pub(crate) meminfo: std::path::PathBuf,
    /// `/proc/self/cgroup`, whose unified line names the gate's cgroup.
    pub(crate) cgroup: std::path::PathBuf,
    /// where cgroup v2 is mounted.
    pub(crate) cgroups: std::path::PathBuf,
}

impl Sources {
    pub(crate) fn host() -> Sources {
        Sources {
            meminfo: "/proc/meminfo".into(),
            cgroup: "/proc/self/cgroup".into(),
            cgroups: "/sys/fs/cgroup".into(),
        }
    }

    /// the machine as the gate starts.
    pub(crate) fn machine(&self) -> io::Result<Machine> {
        let meminfo = fs::read_to_string(&self.meminfo)?;
        let limit = self.limit();
        let total = kib(&meminfo, "MemTotal")?;
        Ok(Machine {
            memory: self.bounded(kib(&meminfo, "MemAvailable")?, limit),
            total: limit.map_or(total, |(max, _)| total.min(max)),
        })
    }

    /// what's available now, bounded as [`Sources::machine`]'s `memory` is.
    pub(crate) fn available(&self) -> io::Result<u64> {
        let meminfo = fs::read_to_string(&self.meminfo)?;
        Ok(self.bounded(kib(&meminfo, "MemAvailable")?, self.limit()))
    }

    fn bounded(&self, available: u64, limit: Option<(u64, u64)>) -> u64 {
        limit.map_or(available, |(max, current)| {
            available.min(max.saturating_sub(current))
        })
    }

    /// the gate's cgroup's `memory.max` and `memory.current`, where it sets a limit. a cgroup
    /// file that can't be read sets none: the machine's own figures still bound the gate.
    fn limit(&self) -> Option<(u64, u64)> {
        let listed = fs::read_to_string(&self.cgroup).ok()?;
        let path = listed.lines().find_map(|line| line.strip_prefix("0::"))?;
        let dir = self.cgroups.join(path.trim_start_matches('/'));
        let read = |name: &str| fs::read_to_string(dir.join(name)).ok();
        let max = read("memory.max")?.trim().parse().ok()?;
        let current = read("memory.current")?.trim().parse().ok()?;
        Some((max, current))
    }
}

/// a `/proc/meminfo` line's value, which the kernel gives in KiB, in bytes.
fn kib(meminfo: &str, key: &str) -> io::Result<u64> {
    meminfo
        .lines()
        .find_map(|line| {
            let rest = line.strip_prefix(key)?.strip_prefix(':')?;
            rest.trim().strip_suffix("kB")?.trim().parse::<u64>().ok()
        })
        .map(|kib| kib * 1024)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("no `{key}` line in kB in the machine's meminfo"),
            )
        })
}

/// bytes as whole MiB, as the checks declare them.
pub(crate) fn mib(bytes: u64) -> u64 {
    bytes / (1024 * 1024)
}

#[cfg(test)]
pub(crate) fn planted(
    dir: &Path,
    available_kib: u64,
    total_kib: u64,
    limit: Option<(u64, u64)>,
) -> Sources {
    fs::write(
        dir.join("meminfo"),
        format!("MemTotal:       {total_kib} kB\nMemFree:        1 kB\nMemAvailable:   {available_kib} kB\n"),
    )
    .unwrap();
    fs::write(dir.join("cgroup"), "0::/gate.scope\n").unwrap();
    let scope = dir.join("cgroups/gate.scope");
    fs::create_dir_all(&scope).unwrap();
    match limit {
        Some((max, current)) => {
            fs::write(scope.join("memory.max"), format!("{max}\n")).unwrap();
            fs::write(scope.join("memory.current"), format!("{current}\n")).unwrap();
        }
        None => fs::write(scope.join("memory.max"), "max\n").unwrap(),
    }
    Sources {
        meminfo: dir.join("meminfo"),
        cgroup: dir.join("cgroup"),
        cgroups: dir.join("cgroups"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // a cgroup with no limit writes `max`, which bounds nothing; one with a limit bounds both
    // figures, the room by what it has left.
    #[test]
    fn the_cgroup_s_limit_bounds_the_machine_s_figures() {
        let dir = tempfile::tempdir().unwrap();
        let free = planted(dir.path(), 24_000_000, 32_000_000, None);
        assert_eq!(
            free.machine().unwrap(),
            Machine {
                memory: 24_000_000 * 1024,
                total: 32_000_000 * 1024,
            }
        );
        let limited = planted(
            dir.path(),
            24_000_000,
            32_000_000,
            Some((16 << 30, 4 << 30)),
        );
        assert_eq!(
            limited.machine().unwrap(),
            Machine {
                memory: 12 << 30,
                total: 16 << 30,
            }
        );
        assert_eq!(limited.available().unwrap(), 12 << 30);
    }

    #[test]
    fn a_meminfo_without_the_line_is_an_error_naming_it() {
        let dir = tempfile::tempdir().unwrap();
        let sources = planted(dir.path(), 1, 1, None);
        fs::write(&sources.meminfo, "MemTotal: 1 kB\n").unwrap();
        let error = sources.machine().unwrap_err().to_string();
        assert!(error.contains("MemAvailable"), "{error}");
    }
}
