# nix-unit tests of what the Rust builder's identity follows, run by the gate's `rust-builder-lock`
# check: libc's entry in the lock and nothing else in it. each case edits the parsed lock and
# compares the builder's derivation with the one the tracked lock gives.
{
  nixpkgs,
  system,
  # the tracked Cargo.lock, and the builder crate's manifest and `src`.
  lock,
  manifest,
  source,
  # the root Cargo.toml, and a tree holding the workspace crates the builder takes.
  workspace,
  root,
}:
let
  pkgs = import nixpkgs {
    localSystem.system = system;
    config = { };
  };
  inherit (pkgs) lib;

  tracked = builtins.fromTOML (builtins.readFile lock);

  builderOf =
    parsed:
    (import ./. {
      inherit
        pkgs
        manifest
        source
        root
        ;
      lock = parsed;
      workspace = builtins.fromTOML (builtins.readFile workspace);
    }).drvPath;

  # the tracked lock with `edit` applied to every package `select` picks.
  editing =
    select: edit:
    tracked
    // {
      package = map (package: if select package then edit package else package) tracked.package;
    };
  isLibc = package: package.name == "libc";

  moved = parsed: builderOf parsed != builderOf tracked;
in
{
  testEveryOtherCratesEntryLeavesTheBuilder = {
    expr = moved (
      editing (package: !isLibc package) (
        package:
        package
        // {
          version = "${package.version}-moved";
          dependencies = package.dependencies or [ ] ++ [ "moved" ];
        }
      )
    );
    expected = false;
  };

  testAnAddedCrateLeavesTheBuilder = {
    expr = moved (
      tracked
      // {
        package = tracked.package ++ [
          {
            name = "added";
            version = "1.0.0";
            source = "registry+https://github.com/rust-lang/crates.io-index";
            checksum = lib.fixedWidthString 64 "0" "";
          }
        ];
      }
    );
    expected = false;
  };

  testLibcsChecksumMovesTheBuilder = {
    expr = moved (editing isLibc (package: package // { checksum = lib.fixedWidthString 64 "0" ""; }));
    expected = true;
  };

  testLibcsVersionMovesTheBuilder = {
    expr = moved (editing isLibc (package: package // { version = "${package.version}-moved"; }));
    expected = true;
  };

  testALibcFromAnotherSourceIsRefused = {
    expr = builderOf (
      editing isLibc (package: package // { source = "git+https://example.org/libc"; })
    );
    expectedError.type = "ThrownError";
  };
}
