# nix-unit tests of the stubbed workspace a build's dependencies build from, run by the gate's
# `dependency-source` check: it reads the manifests and the lock alone, so an edit to a member's
# source leaves it as it was and an edit to the lock moves it. each fixture beside this file is a
# one-member workspace, the same but for the file its name says was edited.
{
  nixpkgs,
  system,
  # the stubbed workspace's definition, nix/stubbed.nix.
  stubbed,
}:
let
  inherit
    (import nixpkgs {
      localSystem.system = system;
      config = { };
    })
    lib
    ;

  of = root: import stubbed { inherit lib root; };
  sourceOf = root: (of root).source.outPath;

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
