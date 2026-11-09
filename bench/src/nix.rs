//! the Nix a store measurement ran against, as a record names it: which implementation and
//! version, and the settings that change what an operation costs, each read from the
//! implementation rather than assumed.

use std::process::Command;

use serde_json::Value;
use shikumi_transport::{Family, Implementation, Trust};

use crate::contract::Text;
use crate::record::{
    ClientTrust, NixEnvironment, NixFlavor, NixImplementation, NixSettings, SandboxMode, Setting,
};

/// reads the daemon-wide settings through `nix config show`, with the user's own configuration
/// left out, since a record describes the machine's Nix and not one user's overrides.
pub fn settings() -> Result<NixSettings, String> {
    let json: Value = serde_json::from_str(&config_show(&["--json"])?)
        .map_err(|e| format!("reading nix config show: {e}"))?;
    let value = |name: &str| json.get(name).and_then(|s| s.get("value"));
    let number = |name: &str| match value(name) {
        Some(Value::Number(n)) => n
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .map(Setting::Set)
            .ok_or_else(|| format!("{name} isn't a count: {n}")),
        Some(Value::String(s)) if s == "auto" => Ok(Setting::Set(0)),
        Some(other) => Err(format!("{name} reads as {other}")),
        None => Ok(Setting::Unsupported),
    };
    let sandbox = match value("sandbox") {
        Some(Value::Bool(true)) => Setting::Set(SandboxMode::Enabled),
        Some(Value::Bool(false)) => Setting::Set(SandboxMode::Disabled),
        Some(Value::String(s)) if s == "relaxed" => Setting::Set(SandboxMode::Relaxed),
        Some(other) => return Err(format!("sandbox reads as {other}")),
        None => Setting::Unsupported,
    };
    // CppNix 2.35.3 and Lix ignore or refuse `use-cgroups` without the experimental `cgroups`
    // feature, so it counts as on only with the feature.
    let features = config_show(&["experimental-features"])?;
    let cgroups = features.split_ascii_whitespace().any(|f| f == "cgroups");
    let use_cgroups = match value("use-cgroups") {
        Some(Value::Bool(on)) => Setting::Set(*on && cgroups),
        Some(other) => return Err(format!("use-cgroups reads as {other}")),
        None => Setting::Unsupported,
    };
    Ok(NixSettings {
        sandbox,
        use_cgroups,
        max_jobs: number("max-jobs")?,
        cores: number("cores")?,
    })
}

fn config_show(args: &[&str]) -> Result<String, String> {
    let output = Command::new("nix")
        .args([
            "--extra-experimental-features",
            "nix-command",
            "config",
            "show",
        ])
        .args(args)
        .env("NIX_USER_CONF_FILES", "/dev/null")
        .env_remove("NIX_CONFIG")
        .output()
        .map_err(|e| format!("running nix config show: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "nix config show failed: {}",
            String::from_utf8_lossy(&output.stderr).trim_end()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

pub fn implementation(
    found: &Implementation,
    environment: NixEnvironment,
    settings: NixSettings,
    trust: Trust,
) -> Result<NixImplementation, String> {
    Ok(NixImplementation {
        implementation: match found.family {
            Family::CppNix => NixFlavor::Cppnix,
            Family::Determinate => NixFlavor::Determinate,
            Family::Lix => NixFlavor::Lix,
        },
        version: Text::new(found.version.clone()).map_err(|e| e.to_string())?,
        environment,
        settings,
        client_trust: match trust {
            Trust::Trusted => ClientTrust::Trusted,
            Trust::Untrusted => ClientTrust::Untrusted,
            Trust::Unknown => ClientTrust::Unknown,
        },
    })
}
