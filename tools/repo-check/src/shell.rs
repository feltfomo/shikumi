//! which tracked files hold shell, for the checks that read it. every shell fragment a Nix file
//! holds runs under `set -e` and pipefail: stdenv's setup turns both on for every builder phase,
//! and the NixOS test driver runs `set -euo pipefail` before each command a machine runs (nixpkgs
//! 26.11, `pkgs/stdenv/generic/setup.sh` lines 4-5 and
//! `nixos/lib/test-driver/src/test_driver/machine/__init__.py` line 1191). so a check reads a
//! `.nix` file's shell whatever it says, and a shell script only once it turns on the option the
//! check is about.

pub(crate) fn applies(path: &str) -> bool {
    path.ends_with(".nix") || path.ends_with(".sh") || path.ends_with(".bash")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nix_files_and_shell_scripts_hold_shell() {
        assert!(applies("nix/x.nix") && applies("a.sh") && applies("b.bash"));
        assert!(!applies("crates/a/src/lib.rs") && !applies("docs/a.md"));
    }
}
