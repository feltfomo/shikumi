# nix-unit tests of the dependency builds, run by the gate's `dependency-source` check: the
# stubbed workspace they build from reads the manifests and the lock alone, and each dependency
# build stays as it was across an edit to a member's source, whatever its own build is given
# that's built from the workspace. each fixture beside this file is a one-member workspace, the
# same but for the file its name says was edited.
{
  nixpkgs,
  system,
  # the stubbed workspace's definition, nix/stubbed.nix.
  stubbed,
  # the dependency builds' definition, nix/dependency-builds.nix.
  builds,
}:
let
  pkgs = import nixpkgs {
    localSystem.system = system;
    config = { };
  };
  inherit (pkgs) lib;

  of = root: import stubbed { inherit lib root; };
  sourceOf = root: (of root).source.outPath;

  # the dependency build of each build that starts from one, over `fixture`. the tests'
  # environment names a program built from the fixture's own source, as the real one names the
  # toolchain; nextest's tools take repo-check from the fixture's binaries, as the real one does.
  dependenciesOver =
    fixture:
    lib.mapAttrs (_: started: started.dependencies.drvPath)
      (import builds {
        inherit pkgs lib stubbed;
        root = fixture;
        source = fixture;
        testEnv.SHIKUMI_RUST_TOOLCHAIN = "${pkgs.runCommand "toolchain" {
          src = fixture;
        } "cp -r $src $out"}";
      }).startedFromDependencies;
  base = dependenciesOver ./base;
  sourceEdited = dependenciesOver ./source-edited;

  # every file under `dir`, by its path from it.
  files =
    dir:
    lib.concatLists (
      lib.mapAttrsToList (
        name: type:
        if type == "directory" then map (file: "${name}/${file}") (files "${dir}/${name}") else [ name ]
      ) (builtins.readDir dir)
    );
in
{
  testAnEditToAMembersSourceLeavesTheSource = {
    expr = sourceOf ./source-edited;
    expected = sourceOf ./base;
  };

  testAnEditToTheLockMovesTheSource = {
    expr = sourceOf ./lock-edited == sourceOf ./base;
    expected = false;
  };

  testTheSourceHoldsTheManifestsAndTheLockAlone = {
    expr = lib.sort lib.lessThan (files (sourceOf ./base));
    expected = [
      "Cargo.lock"
      "Cargo.toml"
      "a/Cargo.toml"
    ];
  };

  testTheBinariesDependenciesLeaveTheMembersSource = {
    expr = sourceEdited.shikumi-binaries;
    expected = base.shikumi-binaries;
  };

  testClippysDependenciesLeaveTheMembersSource = {
    expr = sourceEdited.clippy;
    expected = base.clippy;
  };

  testNextestsDependenciesLeaveRepoCheckAndTheTestsEnvironment = {
    expr = sourceEdited.nextest;
    expected = base.nextest;
  };

  testAMembersTargetsAreStubbedAsCargoFindsThem = {
    expr = {
      inherit (of ./base) empty mains;
    };
    # a named test is a target Cargo refuses the manifest without, libtest's main or its own.
    expected = {
      empty = [
        "a/src/lib.rs"
        "a/tests/counted.rs"
      ];
      mains = [
        "a/tests/bare.rs"
        "a/src/main.rs"
      ];
    };
  };
}
