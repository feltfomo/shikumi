# the program every derivation Shikumi builds starts with. it's an input of every such derivation,
# so it's built from its own files and the one crate it takes, by the pinned nixpkgs' rustc, never
# from the rest of the workspace or its lock. a change anywhere else in Shikumi leaves its store
# path, and every unit's identity, as they were. the gate's `witness-files` check holds that.
{
  pkgs,
  # the repository's root, or a copy of it.
  root,
}:
let
  inherit (pkgs) lib;

  # a crate's `src` alone, so an edit to its manifest or its tests leaves the program.
  sourceOf =
    crate:
    builtins.path {
      name = "${crate}-src";
      path = root + "/crates/${crate}/src";
    };
  manifest = builtins.fromTOML (builtins.readFile (root + "/crates/witness/Cargo.toml"));
  taken = lib.attrNames manifest.dependencies;
  inherit ((builtins.fromTOML (builtins.readFile (root + "/Cargo.toml"))).workspace.package) edition;
in
# Cargo's build and this one have to agree on what the program is made of.
lib.throwIfNot (taken == [ "shikumi-closed" ])
  "crates/witness takes ${lib.concatStringsSep ", " taken}; the flake builds it with shikumi-closed alone"
  (
    pkgs.runCommandCC "shikumi-witness" { nativeBuildInputs = [ pkgs.rustc ]; } ''
      flags="-Copt-level=2 -Cdebuginfo=0 -Cpanic=abort --cap-lints=allow --edition=${edition}"
      rustc $flags --crate-type=rlib --crate-name=shikumi_closed ${sourceOf "closed"}/lib.rs \
        -o libshikumi_closed.rlib
      rustc $flags --crate-type=rlib --crate-name=shikumi_witness ${sourceOf "witness"}/lib.rs \
        --extern shikumi_closed=libshikumi_closed.rlib -o libshikumi_witness.rlib
      mkdir -p $out/bin
      rustc $flags --crate-name=shikumi_witness ${sourceOf "witness"}/main.rs \
        --extern shikumi_witness=libshikumi_witness.rlib -L dependency=. -o $out/bin/shikumi-witness
    ''
  )
