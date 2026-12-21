//! reads a machine's [`Facts`] inside it.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use shikumi_transport::{LOCAL_SOCKET, MAGIC_CLIENT, MAGIC_DAEMON};

use crate::report::{
    Answer, Daemon, DaemonMode, Facts, Filesystem, Mount, Observed, SecurityModule,
};

/// the root the machine's files are read under: `/` on a machine, and a directory a test plants
/// them in.
#[derive(Debug, Clone)]
pub(crate) struct Root(PathBuf);

impl Root {
    pub(crate) fn new(root: PathBuf) -> Self {
        Self(root)
    }

    /// `path`, an absolute path on the machine, under this root.
    fn at(&self, path: &str) -> PathBuf {
        self.0.join(path.trim_start_matches('/'))
    }

    fn read(&self, path: &str) -> Option<String> {
        std::fs::read_to_string(self.at(path)).ok()
    }
}

/// what the machine is, as the user who runs the checks sees it.
pub(crate) fn read(root: &Root, work: &Path) -> Facts {
    let release = os_release(root);
    Facts {
        distribution: release.get("PRETTY_NAME").cloned().unwrap_or_default(),
        version: release.get("VERSION_ID").cloned(),
        kernel: trimmed(root, "/proc/sys/kernel/osrelease"),
        // Lix prints its configuration's paths after the version's line, and only that line is
        // the version.
        nix: match output("nix", &["--version"]) {
            Ok(text) => Answer::Version(text.lines().next().unwrap_or_default().to_owned()),
            Err(error) => Answer::Error(error),
        },
        daemon: daemon(root, Path::new(LOCAL_SOCKET)),
        user_namespaces: user_namespaces(),
        security: security(root),
        sandbox: sandbox(work),
        systemd: output("systemctl", &["--version"])
            .map(|text| text.lines().next().unwrap_or_default().to_owned())
            .unwrap_or_else(|error| error),
        daemon_unit: output(
            "systemctl",
            &[
                "show",
                "--property=FragmentPath",
                "--value",
                "nix-daemon.service",
            ],
        )
        .ok()
        .filter(|path| !path.is_empty()),
        filesystems: ["/", "/nix", &std::env::var("HOME").unwrap_or_default()]
            .iter()
            .map(|path| filesystem(root, path))
            .collect(),
        cores: std::thread::available_parallelism()
            .map_or(1, |cores| u32::try_from(cores.get()).unwrap_or(u32::MAX)),
    }
}

fn os_release(root: &Root) -> BTreeMap<String, String> {
    let text = root.read("/etc/os-release").unwrap_or_default();
    text.lines()
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.to_owned(), value.trim_matches('"').to_owned()))
        .collect()
}

fn trimmed(root: &Root, path: &str) -> String {
    root.read(path)
        .map(|text| text.trim().to_owned())
        .unwrap_or_default()
}

fn output(program: &str, args: &[&str]) -> Result<String, String> {
    crate::process::output(
        shikumi_descriptors::command(program).args(args),
        &format!("{program} {}", args.join(" ")),
    )
    .map(|text| text.trim().to_owned())
}

/// a process a daemon might be: its parent, its command line with NULs as spaces, and where its
/// code and stack start, which a fork keeps from its parent and an exec moves.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Process {
    ppid: u32,
    cmdline: String,
    layout: (u64, u64),
}

fn daemon_processes(root: &Root) -> BTreeMap<u32, Process> {
    let Ok(entries) = std::fs::read_dir(root.at("/proc")) else {
        return BTreeMap::new();
    };
    entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let pid: u32 = entry.file_name().to_str()?.parse().ok()?;
            let raw = std::fs::read(entry.path().join("cmdline")).ok()?;
            let program = raw.split(|byte| *byte == 0).next()?;
            let name = program.rsplit(|byte| *byte == b'/').next()?;
            if !(name.starts_with(b"nix-daemon") || name.starts_with(b"determinate-nixd")) {
                return None;
            }
            let stat = std::fs::read_to_string(entry.path().join("stat")).ok()?;
            // after the command's closing parenthesis, the parent is the second field, and
            // startcode and startstack the 24th and 26th (proc_pid_stat(5) fields 4, 26 and 28).
            // procfs shows the addresses only to a reader that may trace the process, so this
            // runs as root.
            let fields: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
            let ppid = fields.get(1)?.parse().ok()?;
            let layout = (fields.get(23)?.parse().ok()?, fields.get(25)?.parse().ok()?);
            let cmdline = String::from_utf8_lossy(&raw)
                .trim_end_matches('\0')
                .replace('\0', " ");
            Some((
                pid,
                Process {
                    ppid,
                    cmdline,
                    layout,
                },
            ))
        })
        .collect()
}

/// how the daemon at `socket` serves a connection: the processes before and after one is opened
/// and greeted, and whether the one that appeared kept its parent's layout, as a fork without an
/// exec does, whatever it set its command line to.
pub(crate) fn daemon(root: &Root, socket: &Path) -> Daemon {
    if !socket.exists() {
        return Daemon {
            mode: DaemonMode::None,
            evidence: Vec::new(),
        };
    }
    let before = daemon_processes(root);
    let greeted = UnixStream::connect(socket).and_then(|mut stream| {
        stream.write_all(&MAGIC_CLIENT.to_le_bytes())?;
        let mut magic = [0u8; 8];
        stream.read_exact(&mut magic)?;
        Ok(u64::from_le_bytes(magic))
    });
    let after = daemon_processes(root);
    classify(&before, &after, greeted.map_err(|error| error.to_string()))
}

/// the daemon's mode from its processes `before` a connection was opened and `after` it was
/// greeted, with the greeting it gave or why there was none.
fn classify(
    before: &BTreeMap<u32, Process>,
    after: &BTreeMap<u32, Process>,
    greeted: Result<u64, String>,
) -> Daemon {
    let line = |pid: &u32, process: &Process| format!("{pid} {} {}", process.ppid, process.cmdline);
    let mut evidence: Vec<String> = before.iter().map(|(pid, p)| line(pid, p)).collect();
    let served: Vec<(&u32, &Process)> = after
        .iter()
        .filter(|(pid, _)| !before.contains_key(pid))
        .collect();
    evidence.extend(served.iter().map(|(pid, p)| line(pid, p)));
    let mode = match greeted {
        Err(error) => {
            evidence.push(format!("the connection failed: {error}"));
            DaemonMode::Other
        }
        Ok(magic) if magic != MAGIC_DAEMON => {
            evidence.push(format!("the daemon greeted with {magic:#x}"));
            DaemonMode::Other
        }
        Ok(_) => match served.first() {
            Some((_, process)) => match after.get(&process.ppid) {
                Some(parent) if parent.layout == process.layout && parent.layout != (0, 0) => {
                    DaemonMode::Fork
                }
                _ => DaemonMode::Process,
            },
            None => DaemonMode::Other,
        },
    };
    Daemon { mode, evidence }
}

fn user_namespaces() -> Observed {
    match output("unshare", &["--user", "--map-root-user", "true"]) {
        Ok(_) => Observed {
            works: true,
            detail: "unshare --user --map-root-user ran".to_owned(),
        },
        Err(detail) => Observed {
            works: false,
            detail,
        },
    }
}

/// every security module the kernel runs, in its order, each with its mode as the kernel gives
/// it. AppArmor's profiles are readable by root alone, so the guest reads these as root.
pub(crate) fn security(root: &Root) -> Vec<SecurityModule> {
    let read = |path: &str| root.read(path);
    trimmed(root, "/sys/kernel/security/lsm")
        .split(',')
        .filter(|name| !name.is_empty())
        .map(|name| SecurityModule {
            name: name.to_owned(),
            mode: mode_of(name, &read),
        })
        .collect()
}

/// a module's mode, from what `read` gives for the kernel's files, or why it can't be read. none
/// for a module that has no mode.
fn mode_of(name: &str, read: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let value = |path: &str| read(path).map(|text| text.trim().to_owned());
    Some(match name {
        "selinux" => match value("/sys/fs/selinux/enforce").as_deref() {
            Some("1") => "enforcing".to_owned(),
            Some("0") => "permissive".to_owned(),
            _ => "enabled, but /sys/fs/selinux/enforce couldn't be read".to_owned(),
        },
        "apparmor" => {
            // each line of profiles is `<name> (<mode>)`.
            let profiles = read("/sys/kernel/security/apparmor/profiles").unwrap_or_default();
            let count = |mode: &str| {
                profiles
                    .lines()
                    .filter(|line| line.ends_with(&format!("({mode})")))
                    .count()
            };
            // Ubuntu's kernels carry this sysctl, and upstream's don't.
            let userns =
                match value("/proc/sys/kernel/apparmor_restrict_unprivileged_userns").as_deref() {
                    Some("1") => "restricts unprivileged user namespaces",
                    Some("0") => "allows unprivileged user namespaces",
                    _ => "has no restriction on unprivileged user namespaces",
                };
            format!(
                "{} profiles enforcing, {} complaining; {userns}",
                count("enforce"),
                count("complain")
            )
        }
        // the selected one is in brackets, as `[none] integrity confidentiality`.
        "lockdown" => value("/sys/kernel/security/lockdown")
            .and_then(|text| {
                let start = text.find('[')?;
                let end = text[start..].find(']')? + start;
                Some(text[start + 1..end].to_owned())
            })
            .unwrap_or_else(|| "enabled, but its level couldn't be read".to_owned()),
        "yama" => value("/proc/sys/kernel/yama/ptrace_scope")
            .map(|scope| format!("ptrace_scope {scope}"))
            .unwrap_or_else(|| "enabled, but its ptrace_scope couldn't be read".to_owned()),
        _ => return None,
    })
}

/// the mount `path` is on, from /proc/self/mounts: the one whose mount point is the longest that
/// contains it, the last of them where one is mounted over another.
fn filesystem(root: &Root, path: &str) -> Filesystem {
    let mounts = root.read("/proc/self/mounts").unwrap_or_default();
    let within =
        |point: &str| point == "/" || path == point || path.starts_with(&format!("{point}/"));
    let found = mounts
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            (fields.len() >= 4 && within(fields[1])).then_some(fields)
        })
        .max_by_key(|fields| fields[1].len());
    Filesystem {
        path: path.to_owned(),
        mount: found.map(|fields| Mount {
            point: fields[1].to_owned(),
            device: fields[0].to_owned(),
            kind: fields[2].to_owned(),
            read_only: fields[3].split(',').any(|option| option == "ro"),
        }),
    }
}

/// whether the owned sandbox starts here, by the probe the engine makes before it picks an
/// executor.
fn sandbox(work: &Path) -> Observed {
    let root = work.join("sandbox-root");
    if let Err(error) = std::fs::create_dir_all(&root) {
        return Observed {
            works: false,
            detail: format!("making {}: {error}", root.display()),
        };
    }
    let cores = std::num::NonZeroUsize::MIN;
    let probed = shikumi_parallel::runtime(cores, |builder| builder)
        .map(|runtime| runtime.block_on(shikumi_sandbox::Sandbox::new(root).probe()));
    match probed {
        Ok(shikumi_sandbox::Availability::Available) => Observed {
            works: true,
            detail: "the probe set a slot and a run up".to_owned(),
        },
        Ok(shikumi_sandbox::Availability::Unavailable(cause)) => Observed {
            works: false,
            detail: cause.to_string(),
        },
        Err(error) => Observed {
            works: false,
            detail: format!("starting the probe's runtime: {error}"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
            .collect();
        move |path| {
            pairs
                .iter()
                .find(|(at, _)| at == path)
                .map(|(_, text)| text.clone())
        }
    }

    /// a root with the files `files` names planted under it, by their machine paths.
    fn planted(files: &[(&str, &str)]) -> (tempfile::TempDir, Root) {
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path().to_owned());
        for (path, text) in files {
            let at = root.at(path);
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::fs::write(at, text).unwrap();
        }
        (dir, root)
    }

    /// a daemon process's `stat`, with its parent and where its code and stack start.
    fn stat(pid: u32, ppid: u32, layout: (u64, u64)) -> String {
        let mut fields = vec!["0".to_owned(); 30];
        fields[0] = "S".to_owned();
        fields[1] = ppid.to_string();
        fields[23] = layout.0.to_string();
        fields[25] = layout.1.to_string();
        format!("{pid} (nix-daemon) {}", fields.join(" "))
    }

    fn processes(root: &Root, listed: &[(u32, u32, (u64, u64), &str)]) -> BTreeMap<u32, Process> {
        for (pid, ppid, layout, program) in listed {
            let dir = root.at(&format!("/proc/{pid}"));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("cmdline"), format!("{program}\0--daemon\0")).unwrap();
            std::fs::write(dir.join("stat"), stat(*pid, *ppid, *layout)).unwrap();
        }
        daemon_processes(root)
    }

    #[test]
    fn a_connection_served_by_a_fork_or_a_new_process_is_told_apart() {
        let (_dir, root) = planted(&[]);
        let listener = [(10, 1, (4096, 8192), "/nix/store/x-nix/bin/nix-daemon")];
        let before = processes(&root, &listener);
        let forked = processes(&root, &[(11, 10, (4096, 8192), "nix-daemon")]);
        assert_eq!(
            classify(&before, &forked, Ok(MAGIC_DAEMON)).mode,
            DaemonMode::Fork
        );
        let (_dir, root) = planted(&[]);
        let before = processes(&root, &listener);
        let started = processes(
            &root,
            &[(
                12,
                10,
                (65536, 131072),
                "/nix/store/x-nix/bin/nix-daemon.worker-12",
            )],
        );
        assert_eq!(
            classify(&before, &started, Ok(MAGIC_DAEMON)).mode,
            DaemonMode::Process
        );
        assert_eq!(
            classify(&before, &before, Ok(MAGIC_DAEMON)).mode,
            DaemonMode::Other
        );
        assert_eq!(
            classify(&before, &started, Err("refused".to_owned())).mode,
            DaemonMode::Other
        );
        assert_eq!(
            daemon(&root, &root.at("/nix/var/nix/daemon-socket/socket")).mode,
            DaemonMode::None
        );
    }

    // Debian's layout: /nix and /home each on a disk of its own, and the root read-only.
    #[test]
    fn each_path_is_on_the_longest_mount_that_holds_it() {
        let (_dir, root) = planted(&[(
            "/proc/self/mounts",
            "/dev/vda1 / ext4 ro,relatime 0 0\n/dev/vdb /nix ext4 rw 0 0\n/dev/vdc /home ext4 rw 0 0\n",
        )]);
        let mount = |path: &str| filesystem(&root, path).mount.unwrap();
        assert_eq!(mount("/nix/store").point, "/nix");
        assert_eq!(mount("/home/alice").device, "/dev/vdc");
        let top = mount("/etc");
        assert_eq!((top.point.as_str(), top.read_only), ("/", true));
        assert_eq!(mount("/nixos").point, "/", "/nixos isn't under /nix");
        let (_dir, empty) = planted(&[]);
        assert!(filesystem(&empty, "/").mount.is_none());
    }

    // Debian's AppArmor has profiles but no userns sysctl, and its mode read as empty.
    #[test]
    fn apparmor_s_mode_counts_its_profiles_without_ubuntu_s_sysctl() {
        let read = files(&[(
            "/sys/kernel/security/apparmor/profiles",
            "/usr/bin/man (enforce)\nlsb_release (enforce)\nnvidia_modprobe (complain)\n",
        )]);
        assert_eq!(
            mode_of("apparmor", &read).as_deref(),
            Some(
                "2 profiles enforcing, 1 complaining; has no restriction on unprivileged user namespaces"
            )
        );
    }

    #[test]
    fn every_module_has_a_mode_or_says_it_has_none() {
        let read = files(&[
            ("/sys/fs/selinux/enforce", "1\n"),
            (
                "/sys/kernel/security/lockdown",
                "[none] integrity confidentiality\n",
            ),
            ("/proc/sys/kernel/yama/ptrace_scope", "1\n"),
            (
                "/proc/sys/kernel/apparmor_restrict_unprivileged_userns",
                "1\n",
            ),
        ]);
        assert_eq!(mode_of("selinux", &read).as_deref(), Some("enforcing"));
        assert_eq!(mode_of("lockdown", &read).as_deref(), Some("none"));
        assert_eq!(mode_of("yama", &read).as_deref(), Some("ptrace_scope 1"));
        assert!(
            mode_of("apparmor", &read)
                .is_some_and(|mode| mode.ends_with("restricts unprivileged user namespaces"))
        );
        assert_eq!(mode_of("landlock", &read), None);
        assert_eq!(mode_of("bpf", &files(&[])), None);
        for name in ["selinux", "apparmor", "lockdown", "yama"] {
            assert!(
                mode_of(name, &files(&[])).is_some_and(|mode| !mode.is_empty()),
                "{name}, unreadable, gave no reason"
            );
        }
    }
}
