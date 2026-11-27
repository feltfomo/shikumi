//! why the owned sandbox can't start, in terms a user can act on: which restriction stopped it,
//! and what would lift it. the known restrictions are read from the kernel's own settings once a
//! setup step has failed, so the diagnosis names the setting that's in force, not a guess. each
//! [`Setting`] says what it does and where that was read.

use std::fmt;

/// declares [`Setup`] once: the enum, the code a sandbox's process reports a step by, and what
/// each step is called for a user all come from the one list below.
macro_rules! setup {
    ($($(#[doc = $doc:literal])* $step:ident => $describe:literal,)*) => {
        /// a step of a sandbox's setup, in the order a run takes them.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        #[repr(u8)]
        pub enum Setup {
            $($(#[doc = $doc])* $step,)*
        }

        impl Setup {
            pub(crate) const ALL: &'static [Setup] = &[$(Setup::$step,)*];

            /// the code a sandbox's process reports the step by. it's the discriminant, so a process
            /// that may only make system calls reports it without a lookup that could fail.
            pub(crate) const fn code(self) -> u8 {
                self as u8
            }

            /// the step a reported code names.
            pub(crate) fn from_code(code: u8) -> Option<Self> {
                Self::ALL.get(usize::from(code)).copied()
            }

            fn describe(self) -> &'static str {
                match self {
                    $(Self::$step => $describe,)*
                }
            }
        }
    };
}

setup! {
    /// creating the slot's user, PID, network and mount namespaces.
    Unshare => "creating its namespaces",
    /// creating a run's own user, PID, IPC and UTS namespaces, nested in the slot's.
    RunNamespaces => "creating a run's namespaces",
    /// moving between the slot's control and run mount namespaces.
    Switch => "switching between its mount namespaces",
    /// denying `setgroups`, which an unprivileged group map requires first.
    Groups => "denying setgroups in its user namespace",
    UserMap => "mapping its user",
    GroupMap => "mapping its group",
    Hostname => "setting its host name",
    /// giving a run a session keyring of its own.
    Keyring => "giving a run its own keyring",
    /// making every mount private, so nothing the run mounts reaches the host.
    PrivateMounts => "making its mounts private",
    /// mounting the private root.
    Root => "mounting its root",
    /// mounting the slot's view, a tmpfs of its own, and handing Shikumi a descriptor of it.
    View => "mounting its view in memory",
    Directory => "making a directory in its root",
    File => "writing a file in its root",
    Bind => "binding an input into its root",
    /// making a bind read-only.
    Remount => "making an input read-only",
    /// taking down a bind the slot's previous run had and this one doesn't.
    Unmount => "taking down an input the run no longer has",
    /// making the link an input is when it's a link itself.
    Link => "making an input that's a link",
    /// mounting a run's own empty directory, such as `/build`, and taking it down after.
    Scratch => "mounting a run's scratch directory",
    /// making the root read-only, so a run can't leave anything in it for the next.
    ReadOnlyRoot => "making its root read-only",
    /// starting the run's first process in its PID namespace.
    FirstProcess => "starting its first process",
    /// tying the slot's process's life to Shikumi's.
    DeathSignal => "tying its process to Shikumi's",
    /// switching to the private root and detaching the host's.
    Pivot => "switching to its root",
    WorkingDirectory => "entering its working directory",
    NoNewPrivileges => "dropping the right to gain privileges",
    /// keeping every descriptor the program would inherit from reaching it.
    Descriptors => "keeping inherited descriptors from the program",
    /// giving the program the limit on open descriptors Shikumi was started with.
    DescriptorLimit => "giving the program the descriptor limit Shikumi was started with",
}

/// a kernel setting that restricts user namespaces, by its sysctl name. each one's effect is as
/// read at the versions named.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Setting {
    /// Ubuntu 24.04 and later set `kernel.apparmor_restrict_unprivileged_userns = 1`, in the
    /// apparmor package's `/usr/lib/sysctl.d/10-apparmor.conf` (4.0.0-beta3-0ubuntu3 in 24.04;
    /// 23.10's 4.0.0~alpha2-0ubuntu5 sets 0). creating a user namespace, by `clone` or `unshare`,
    /// still succeeds, but the process lands in AppArmor's `unprivileged_userns` profile, which
    /// denies capabilities, so the identity maps and mounts that follow fail.
    AppArmor,
    /// Debian's `kernel.unprivileged_userns_clone = 0` makes creating a user namespace itself fail
    /// with EPERM (`add-sysctl-to-disallow-unprivileged-CLONE_NEWUSER-by-default.patch` at Debian
    /// kernel 6.12.96-1, which defaults it to 1; Debian 10's 4.19 defaulted it to 0).
    /// linux-hardened 6.12.99-hardened1 carries the same check with `CONFIG_USER_NS_UNPRIVILEGED`
    /// off by default, so the setting starts at 0 there.
    UnprivilegedClone,
    /// `user.max_user_namespaces = 0`, or a limit already reached at any ancestor namespace, makes
    /// creating a user namespace fail with ENOSPC (`kernel/ucount.c` and `kernel/user_namespace.c`
    /// at Linux 6.12).
    MaxUserNamespaces,
}

impl Setting {
    pub fn name(self) -> &'static str {
        match self {
            Self::AppArmor => "kernel.apparmor_restrict_unprivileged_userns",
            Self::UnprivilegedClone => "kernel.unprivileged_userns_clone",
            Self::MaxUserNamespaces => "user.max_user_namespaces",
        }
    }

    /// the setting's value from `/proc/sys`, where a sysctl's dots are directories; `None` where
    /// this kernel has no such setting.
    fn read(self) -> Option<u64> {
        let path = format!("/proc/sys/{}", self.name().replace('.', "/"));
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| text.trim().parse().ok())
    }
}

/// what stopped the sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cause {
    /// the platform has no owned sandbox.
    Platform,
    /// AppArmor confines processes that create user namespaces without a profile allowing it.
    AppArmor { step: Setup, errno: i32 },
    /// `kernel.unprivileged_userns_clone` is 0.
    UnprivilegedClone,
    /// `user.max_user_namespaces` is 0.
    NamespacesDisabled,
    /// the user namespace limit is reached, by the setting or by nesting depth.
    NamespaceLimit,
    /// the kernel was built without user namespaces, `CONFIG_USER_NS`, so creating one fails with
    /// EINVAL.
    NoUserNamespaces,
    /// a step failed for a reason none of the known restrictions explains.
    Refused { step: Setup, errno: i32 },
    /// the sandbox's process couldn't be prepared or started, so no setup step ran: no namespace
    /// was tried. what failed is in the message.
    Failed(String),
}

/// the kernel settings that restrict user namespaces, as read; `None` where the setting doesn't
/// exist on this kernel.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Restrictions {
    pub(crate) apparmor: Option<u64>,
    pub(crate) unprivileged_clone: Option<u64>,
    pub(crate) max_user_namespaces: Option<u64>,
}

impl Restrictions {
    pub(crate) fn read() -> Self {
        Self {
            apparmor: Setting::AppArmor.read(),
            unprivileged_clone: Setting::UnprivilegedClone.read(),
            max_user_namespaces: Setting::MaxUserNamespaces.read(),
        }
    }
}

impl Cause {
    /// the restriction that explains `step` failing with `errno`, given the kernel's settings.
    pub(crate) fn diagnose(step: Setup, errno: i32, restrictions: Restrictions) -> Self {
        let denied = errno == libc::EPERM || errno == libc::EACCES;
        // a step that makes a user namespace fails in its own ways, which the settings below
        // explain; every other step fails only as any step can.
        let making = matches!(step, Setup::Unshare | Setup::RunNamespaces).then_some(errno);
        match making {
            Some(libc::EINVAL) => Self::NoUserNamespaces,
            Some(libc::ENOSPC | libc::EUSERS) if restrictions.max_user_namespaces == Some(0) => {
                Self::NamespacesDisabled
            }
            Some(libc::ENOSPC | libc::EUSERS) => Self::NamespaceLimit,
            Some(_) if denied && restrictions.unprivileged_clone == Some(0) => {
                Self::UnprivilegedClone
            }
            _ if denied && restrictions.apparmor == Some(1) => Self::AppArmor { step, errno },
            _ => Self::Refused { step, errno },
        }
    }

    /// what would let the sandbox start, for the user to act on.
    pub fn remedy(&self) -> String {
        let apparmor = Setting::AppArmor.name();
        let clone = Setting::UnprivilegedClone.name();
        let max = Setting::MaxUserNamespaces.name();
        match self {
            Self::Platform => {
                "nothing on this platform: every unit is built as its own derivation instead"
                    .to_owned()
            }
            Self::AppArmor { .. } => format!(
                "an administrator can let it start by setting {apparmor}=0, or, keeping the restriction, by loading an AppArmor profile for the shikumi binary that allows `userns,`"
            ),
            Self::UnprivilegedClone => {
                format!("an administrator can let it start by setting {clone}=1")
            }
            Self::NamespacesDisabled => {
                format!("an administrator can let it start by setting {max} to a positive limit")
            }
            Self::NamespaceLimit => format!(
                "it can start once this user runs fewer user namespaces, or with a higher {max}; running Shikumi outside a deeply nested container also helps"
            ),
            Self::NoUserNamespaces => {
                "it needs a kernel built with CONFIG_USER_NS, which every distribution's default kernel has"
                    .to_owned()
            }
            Self::Refused { .. } => {
                "check for a seccomp filter, a container runtime or a security module that denies unprivileged namespaces and mounts to this process"
                    .to_owned()
            }
            Self::Failed(_) => {
                "no namespace was tried, so no kernel setting is to blame; the error says what to fix"
                    .to_owned()
            }
        }
    }
}

impl fmt::Display for Cause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let why = |f: &mut fmt::Formatter<'_>, step: &Setup, errno: &i32| {
            write!(
                f,
                "{} failed: {}",
                step.describe(),
                std::io::Error::from_raw_os_error(*errno)
            )
        };
        match self {
            Self::Platform => f.write_str("this platform has no per-unit sandbox")?,
            Self::AppArmor { step, errno } => {
                f.write_str("AppArmor restricts unprivileged user namespaces here, so ")?;
                why(f, step, errno)?;
            }
            Self::UnprivilegedClone => write!(
                f,
                "the kernel refuses unprivileged user namespaces, since {} is 0",
                Setting::UnprivilegedClone.name()
            )?,
            Self::NamespacesDisabled => write!(
                f,
                "user namespaces are disabled, since {} is 0",
                Setting::MaxUserNamespaces.name()
            )?,
            Self::NamespaceLimit => f.write_str("the limit on user namespaces is reached")?,
            Self::NoUserNamespaces => f.write_str("the kernel has no user namespaces")?,
            Self::Refused { step, errno } => why(f, step, errno)?,
            Self::Failed(error) => write!(f, "its process couldn't be started: {error}")?,
        }
        write!(f, "; {}", self.remedy())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(apparmor: Option<u64>, clone: Option<u64>, max: Option<u64>) -> Restrictions {
        Restrictions {
            apparmor,
            unprivileged_clone: clone,
            max_user_namespaces: max,
        }
    }

    // each restriction fails a different step in a different way, and the diagnosis has to name
    // the one in force: AppArmor lets the namespace be made and stops what needs a capability.
    #[test]
    fn each_restriction_is_named_from_the_step_it_stops_and_the_setting_in_force() {
        let cases = [
            (
                Setup::UserMap,
                libc::EPERM,
                with(Some(1), None, Some(1000)),
                Cause::AppArmor {
                    step: Setup::UserMap,
                    errno: libc::EPERM,
                },
            ),
            (
                Setup::Root,
                libc::EACCES,
                with(Some(1), None, Some(1000)),
                Cause::AppArmor {
                    step: Setup::Root,
                    errno: libc::EACCES,
                },
            ),
            (
                Setup::Unshare,
                libc::EPERM,
                with(None, Some(0), Some(1000)),
                Cause::UnprivilegedClone,
            ),
            (
                Setup::Unshare,
                libc::ENOSPC,
                with(None, None, Some(0)),
                Cause::NamespacesDisabled,
            ),
            (
                Setup::Unshare,
                libc::ENOSPC,
                with(None, None, Some(5)),
                Cause::NamespaceLimit,
            ),
            (
                Setup::Unshare,
                libc::EINVAL,
                with(None, None, None),
                Cause::NoUserNamespaces,
            ),
            (
                Setup::Unshare,
                libc::EPERM,
                with(Some(0), Some(1), Some(1000)),
                Cause::Refused {
                    step: Setup::Unshare,
                    errno: libc::EPERM,
                },
            ),
            (
                Setup::Bind,
                libc::ENOENT,
                with(Some(1), None, Some(1000)),
                Cause::Refused {
                    step: Setup::Bind,
                    errno: libc::ENOENT,
                },
            ),
        ];
        for (step, errno, restrictions, expected) in cases {
            assert_eq!(
                Cause::diagnose(step, errno, restrictions),
                expected,
                "{step:?} {errno}"
            );
        }
    }

    #[test]
    fn a_cause_says_why_and_what_would_lift_it() {
        let message = Cause::AppArmor {
            step: Setup::UserMap,
            errno: libc::EPERM,
        }
        .to_string();
        assert!(message.contains("AppArmor"), "{message}");
        assert!(message.contains("mapping its user"), "{message}");
        assert!(
            message.contains("kernel.apparmor_restrict_unprivileged_userns=0"),
            "{message}"
        );
    }
}
