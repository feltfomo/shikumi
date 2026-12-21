//! `shikumi-platform vm`: one machine's boots, inside the Nix build that runs it. [the platform
//! matrix](../../../docs/architecture/harnesses.md#the-platform-matrix) says what they are.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::guest::STARTING;
use crate::process;
use crate::report::{
    Boot, Check, Cost, FaultRun, GuestReport, Kind, MachineResult, Outcome, ResultName,
    ResultVersion,
};

/// how an image takes its first boot's configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Bootstrap {
    /// a NoCloud seed for cloud-init, which installs and enables the job unit.
    CloudInit,
    /// nothing, for an image built with the job unit enabled.
    Built,
}

#[derive(Debug, clap::Args)]
pub(crate) struct VmArgs {
    #[arg(long)]
    pub(crate) machine: String,
    #[arg(long)]
    pub(crate) distribution: String,
    #[arg(long)]
    pub(crate) route: String,
    /// the distribution's image, as qcow2.
    #[arg(long)]
    pub(crate) image: PathBuf,
    #[arg(long, value_enum)]
    pub(crate) bootstrap: Bootstrap,
    /// the payload's files, and its binary cache, each an ext4 image.
    #[arg(long)]
    pub(crate) files: PathBuf,
    #[arg(long)]
    pub(crate) cache: PathBuf,
    /// the most the root disk may hold, in GiB.
    #[arg(long)]
    pub(crate) disk_gib: u64,
    /// the size, in GiB, of each of the two disks the `separate` layout gives /nix and /home.
    /// none for a machine with the image's own layout.
    #[arg(long)]
    pub(crate) separate_gib: Option<u64>,
    #[arg(long)]
    pub(crate) memory_mib: u64,
    #[arg(long)]
    pub(crate) cores: u32,
    /// every check, in the run boot.
    #[arg(long, conflicts_with = "checks")]
    pub(crate) every_check: bool,
    /// a check the run boot runs, again for more, in place of every check. none runs no check.
    #[arg(long = "check", value_parser = shikumi_closed::named::<Check>)]
    pub(crate) checks: Vec<Check>,
    /// a fault in every check, each in a boot of its own.
    #[arg(long, conflicts_with = "faults")]
    pub(crate) every_fault: bool,
    /// a check to plant a fault in, again for more, in place of every check.
    #[arg(long = "fault", value_parser = shikumi_closed::named::<Check>)]
    pub(crate) faults: Vec<Check>,
    /// the job unit's text, which every image runs at each boot.
    #[arg(long)]
    pub(crate) unit: PathBuf,
    #[arg(long)]
    pub(crate) out: PathBuf,
}

/// what a boot may take beyond its checks: the boot itself, and the payload's import at install.
const BOOT: Duration = Duration::from_secs(5 * 60);
const INSTALL: Duration = Duration::from_secs(30 * 60);

/// the longest a check may run in a boot, about twice what it's taken, so an idle guest fails the
/// run naming the check rather than waiting out a whole run's stop. `fault` is its run with a fault
/// planted, which the conformance checks cut short after their derivation cases.
fn bound(check: Check, fault: bool) -> Duration {
    let minutes = match check.kind() {
        Kind::Conformance(_) => {
            if fault {
                10
            } else {
                40
            }
        }
        Kind::Escape => 5,
        Kind::Registry => 15,
        // the fallback is judged from the no-op's first build, which a fault in it runs too.
        Kind::NoOp | Kind::Fallback => 20,
    };
    Duration::from_secs(minutes * 60)
}

/// runs a boot's QEMU, its console passed through, and kills it past `limit`. a boot killed so
/// fails, naming the step the guest last said it started.
fn watched(
    command: &mut std::process::Command,
    phase: &str,
    limit: Duration,
) -> Result<process::Ran, String> {
    let last = Arc::new(Mutex::new(String::from(
        "the boot, before the job's first step",
    )));
    let seen = last.clone();
    let ran = process::run_reading(command, Some(limit), move |line| {
        if let Some(at) = line.find(STARTING) {
            *seen.lock().expect("no panic holds the step's lock") =
                line[at + STARTING.len()..].trim().to_owned();
        }
    })
    .map_err(|error| format!("starting QEMU: {error}"))?;
    if ran.timed_out {
        let step = last.lock().expect("no panic holds the step's lock").clone();
        return Err(format!(
            "the {phase} boot ran past its bound of {} s and was stopped, last in {step}",
            limit.as_secs()
        ));
    }
    Ok(ran)
}

fn tool(program: &str, args: &[&str], what: &str) -> Result<(), String> {
    process::output(shikumi_descriptors::command(program).args(args), what).map(drop)
}

fn text(path: &Path) -> String {
    path.display().to_string()
}

/// a disk a boot writes, by the serial the guest finds it under, at
/// /dev/disk/by-id/virtio-<serial>.
struct Disk {
    serial: &'static str,
    path: PathBuf,
    gib: u64,
}

impl Disk {
    /// an overlay of this disk for one boot, of the same fixed size.
    fn overlay(&self, work: &Path, boot: &str) -> Result<Self, String> {
        let path = work.join(format!("{boot}-{}.qcow2", self.serial));
        let size = format!("{}G", self.gib);
        tool(
            "qemu-img",
            &[
                "create",
                "-q",
                "-f",
                "qcow2",
                "-F",
                "qcow2",
                "-b",
                &text(&self.path),
                &text(&path),
                &size,
            ],
            &format!("making the {boot} boot's {} disk", self.serial),
        )?;
        Ok(Self {
            serial: self.serial,
            path,
            gib: self.gib,
        })
    }
}

pub(crate) fn run(args: &VmArgs) -> Result<MachineResult, String> {
    let work = std::env::current_dir().map_err(|error| error.to_string())?;
    std::fs::create_dir_all(&args.out).map_err(|error| error.to_string())?;
    let unit = std::fs::read_to_string(&args.unit)
        .map_err(|error| format!("{}: {error}", args.unit.display()))?;
    let first_boot = first_boot(args, &work, &unit)?;
    let image = Disk {
        serial: "shikumi-root",
        path: args.image.clone(),
        gib: args.disk_gib,
    };
    let mut installed = vec![image.overlay(&work, "install")?];
    if let Some(gib) = args.separate_gib {
        for serial in ["shikumi-nix", "shikumi-home"] {
            let path = work.join(format!("install-{serial}.qcow2"));
            tool(
                "qemu-img",
                &[
                    "create",
                    "-q",
                    "-f",
                    "qcow2",
                    &text(&path),
                    &format!("{gib}G"),
                ],
                &format!("making the install's {serial} disk"),
            )?;
            installed.push(Disk { serial, path, gib });
        }
    }
    let install_out = args.out.join("install");
    let install = boot(
        args,
        &work,
        &installed,
        &first_boot,
        &Phase::Install,
        &install_out,
    )?;
    let mut cost = install.cost;
    let mut result = MachineResult {
        schema: ResultName,
        version: ResultVersion,
        machine: args.machine.clone(),
        distribution: args.distribution.clone(),
        route: args.route.clone(),
        install,
        run: Boot {
            job_exit: None,
            cost: Cost::default(),
        },
        report: None,
        faults: Vec::new(),
        cost,
    };
    if install.job_exit != Some(0) {
        return Ok(result);
    }
    let from_installed = |name: &str| -> Result<Vec<Disk>, String> {
        installed
            .iter()
            .map(|disk| disk.overlay(&work, name))
            .collect()
    };
    let run_out = args.out.join("run");
    let checks = chosen(args.every_check, &args.checks);
    let run = boot(
        args,
        &work,
        &from_installed("run")?,
        &first_boot,
        &Phase::Run(checks),
        &run_out,
    )?;
    cost = cost.add(run.cost);
    result.run = run;
    result.report = report(&run_out);
    for check in chosen(args.every_fault, &args.faults) {
        // a check the run skipped doesn't apply here, so a fault in it has nothing to show.
        let skipped = result.report.as_ref().is_some_and(|report| {
            report
                .steps
                .iter()
                .any(|step| step.check == check && step.outcome == Outcome::Skipped)
        });
        if skipped {
            result.faults.push(FaultRun {
                check,
                boot: None,
                step: None,
            });
            continue;
        }
        let out = args.out.join("faults").join(check.as_str());
        let disks = from_installed(&format!("fault-{}", check.as_str()))?;
        let fault = boot(args, &work, &disks, &first_boot, &Phase::Fault(check), &out)?;
        // a fault boot's disks are read only by its own boot, so they go before the next is made.
        for disk in disks {
            let _ = std::fs::remove_file(&disk.path);
        }
        cost = cost.add(fault.cost);
        let step = report(&out)
            .and_then(|report| report.steps.into_iter().find(|step| step.check == check));
        result.faults.push(FaultRun {
            check,
            boot: Some(fault),
            step,
        });
    }
    result.cost = cost;
    Ok(result)
}

/// every check where `every` says so, or else those `listed`.
fn chosen(every: bool, listed: &[Check]) -> Vec<Check> {
    if every {
        Check::ALL.to_vec()
    } else {
        listed.to_vec()
    }
}

fn report(out: &Path) -> Option<GuestReport> {
    let text = std::fs::read_to_string(out.join("report.json")).ok()?;
    serde_json::from_str(&text).ok()
}

/// what the image's first boot is given: a NoCloud seed for cloud-init, which installs and
/// enables the job unit, or nothing for an image built with it. the seed also masks the units that
/// wait for a network, which a machine without one waits for at every boot.
enum FirstBoot {
    Seed(PathBuf),
    Built,
}

fn first_boot(args: &VmArgs, work: &Path, unit: &str) -> Result<FirstBoot, String> {
    let write = |path: &Path, text: &str| {
        std::fs::write(path, text).map_err(|error| format!("{}: {error}", path.display()))
    };
    match args.bootstrap {
        Bootstrap::CloudInit => {
            let seed = work.join("seed");
            std::fs::create_dir_all(&seed).map_err(|error| error.to_string())?;
            let indented: String = unit.lines().map(|line| format!("      {line}\n")).collect();
            write(
                &seed.join("user-data"),
                &format!(
                    "#cloud-config\nwrite_files:\n  - path: /etc/systemd/system/shikumi-job.service\n    content: |\n{indented}runcmd:\n  - [systemctl, daemon-reload]\n  - [systemctl, mask, systemd-networkd-wait-online.service, NetworkManager-wait-online.service]\n  - [systemctl, enable, shikumi-job.service]\n  - [systemctl, start, --no-block, shikumi-job.service]\n"
                ),
            )?;
            write(
                &seed.join("meta-data"),
                "instance-id: shikumi-platform\nlocal-hostname: shikumi\n",
            )?;
            let iso = work.join("seed.iso");
            tool(
                "xorriso",
                &[
                    "-as",
                    "mkisofs",
                    "-quiet",
                    "-output",
                    &text(&iso),
                    "-volid",
                    "cidata",
                    "-joliet",
                    "-rock",
                    &text(&seed),
                ],
                "making the cloud-init seed",
            )?;
            Ok(FirstBoot::Seed(iso))
        }
        Bootstrap::Built => Ok(FirstBoot::Built),
    }
}

/// what one boot runs.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Phase {
    /// Nix by the machine's route, and Shikumi's payload into its store.
    Install,
    /// these checks, none of them planted with a fault.
    Run(Vec<Check>),
    /// this one check, with its fault planted.
    Fault(Check),
}

impl Phase {
    /// the name guest.sh knows the phase by, which its exit and log are written under.
    fn name(&self) -> &'static str {
        match self {
            Self::Install => "install",
            Self::Run(_) => "run",
            Self::Fault(_) => "fault",
        }
    }

    /// the job disk's line, which guest.sh reads as the phase's name and then its checks.
    fn line(&self) -> String {
        let checks: Vec<&str> = match self {
            Self::Install => Vec::new(),
            Self::Run(checks) => checks.iter().map(|check| check.as_str()).collect(),
            Self::Fault(check) => vec![check.as_str()],
        };
        format!("{} {}\n", self.name(), checks.join(" "))
    }

    /// how long the boot may take: the boot itself and each check's bound.
    fn limit(&self) -> Duration {
        match self {
            Self::Install => INSTALL,
            Self::Run(checks) => {
                BOOT + checks
                    .iter()
                    .map(|&check| bound(check, false))
                    .sum::<Duration>()
            }
            Self::Fault(check) => BOOT + bound(*check, true),
        }
    }
}

/// one boot of `disks` for `phase`, its results unpacked into `out`. a boot past the phase's
/// limit is killed, and fails the build naming the step the guest last started.
fn boot(
    args: &VmArgs,
    work: &Path,
    disks: &[Disk],
    first: &FirstBoot,
    phase: &Phase,
    out: &Path,
) -> Result<Boot, String> {
    std::fs::create_dir_all(out).map_err(|error| error.to_string())?;
    let jobs = work.join("job");
    std::fs::create_dir_all(&jobs).map_err(|error| error.to_string())?;
    let line = phase.line();
    std::fs::write(jobs.join("job"), &line).map_err(|error| error.to_string())?;
    let job = work.join("job.tar");
    tool(
        "tar",
        &["-cf", &text(&job), "-C", &text(&jobs), "job"],
        "making the job disk",
    )?;
    // the guest writes a tar of its results over this disk, which is larger than any boot's.
    let results = work.join("results.img");
    let file = std::fs::File::create(&results).map_err(|error| error.to_string())?;
    file.set_len(1 << 30).map_err(|error| error.to_string())?;
    drop(file);
    let mut attached: Vec<(&Path, &str, bool, &str)> = disks
        .iter()
        .map(|disk| (disk.path.as_path(), disk.serial, false, "qcow2"))
        .collect();
    attached.extend([
        (args.files.as_path(), "shikumi-files", true, "raw"),
        (args.cache.as_path(), "shikumi-cache", true, "raw"),
        (job.as_path(), "shikumi-job", true, "raw"),
        (results.as_path(), "shikumi-results", false, "raw"),
    ]);
    let mut command = shikumi_descriptors::command("qemu-system-x86_64");
    command.args([
        "-enable-kvm",
        "-cpu",
        "host",
        "-machine",
        "q35",
        "-smp",
        &args.cores.to_string(),
        "-m",
        &args.memory_mib.to_string(),
        "-nographic",
        "-nic",
        "none",
    ]);
    // a disk's serial is a property of its virtio device, which names it under
    // /dev/disk/by-id/virtio-<serial> in the guest.
    for (path, serial, readonly, format) in attached {
        command.args([
            "-drive".to_owned(),
            format!(
                "file={},if=none,id={serial},format={format}{}",
                path.display(),
                if readonly { ",readonly=on" } else { "" }
            ),
            "-device".to_owned(),
            format!("virtio-blk-pci,drive={serial},serial={serial}"),
        ]);
    }
    if let FirstBoot::Seed(iso) = first {
        command.args([
            "-drive",
            &format!("file={},media=cdrom,readonly=on", iso.display()),
        ]);
    }
    println!("platform {}: booting for {}", args.machine, line.trim_end());
    let ran = watched(&mut command, phase.name(), phase.limit())?;
    // a guest that died before writing leaves zeros, which tar reads as an empty archive.
    let _ = tool(
        "tar",
        &["-xf", &text(&results), "-C", &text(out)],
        "unpacking the results",
    );
    let job_exit = std::fs::read_to_string(out.join(format!("{}.exit", phase.name())))
        .ok()
        .and_then(|text| text.trim().parse().ok());
    // a boot whose job never finished is the VM's failure, not a check's, so the build fails with
    // what QEMU said rather than keep a result with nothing in it.
    if job_exit.is_none() && !ran.timed_out && !ran.status.success() {
        return Err(format!(
            "the {} boot's QEMU exited {} before the job wrote its exit",
            phase.name(),
            ran.status
        ));
    }
    let _ = std::fs::remove_file(&results);
    Ok(Boot {
        job_exit,
        cost: ran.cost,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // a guest that says which step it's in and then goes quiet, as a test that waits forever
    // leaves it, is stopped at its bound and named by that step, rather than left to the run's
    // whole stop.
    #[test]
    fn a_boot_quiet_past_its_bound_fails_naming_the_last_step() {
        let mut command = shikumi_descriptors::command("sh");
        command.args(["-c", &format!("echo '{STARTING}no-op'; exec sleep 60")]);
        let started = std::time::Instant::now();
        let ran = watched(&mut command, "fault", Duration::from_secs(1));
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the bound didn't stop the boot"
        );
        let error = ran.expect_err("a boot past its bound passed");
        assert!(error.contains("ran past its bound"), "{error}");
        assert!(error.ends_with("last in no-op"), "{error}");
    }

    // guest.sh reads the phase's name, then its checks, from the line's words.
    #[test]
    fn each_phase_s_line_names_it_and_its_checks() {
        assert_eq!(Phase::Install.line(), "install \n");
        assert_eq!(
            Phase::Run(vec![Check::ConformanceCli, Check::NoOp]).line(),
            "run conformance-cli no-op\n"
        );
        assert_eq!(Phase::Fault(Check::Registry).line(), "fault registry\n");
        assert!(Phase::Fault(Check::Registry).limit() < Phase::Run(Check::ALL.to_vec()).limit());
    }

    #[test]
    fn a_boot_that_ends_in_time_passes() {
        let mut command = shikumi_descriptors::command("sh");
        command.args(["-c", &format!("echo '{STARTING}registry'")]);
        let ran =
            watched(&mut command, "run", Duration::from_secs(30)).expect("a quick boot failed");
        assert!(ran.status.success());
    }
}
