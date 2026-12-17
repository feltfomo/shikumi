# Shikumi's Rust builder, the program every Rust unit runs. it's an input of every such unit, so
# it's built from its own files, libc and the workspace crates its manifest names, never from the
# rest of the workspace. a change anywhere else in Shikumi leaves its store path, and every unit's
# identity, as they were. that includes the lock, which only libc's own entry in it reaches.
{
  pkgs,
  # Cargo.lock, parsed.
  lock,
  # the builder crate's manifest and its `src`.
  manifest,
  source,
  # the workspace's root manifest, parsed, and the root its members' paths start from.
  workspace,
  root,
}:
let
  inherit (pkgs) lib;

  crateName = lib.replaceStrings [ "-" ] [ "_" ];
  inherit (workspace.workspace.package) edition;

  # a dependency other than libc is a workspace crate that takes no crate itself, so this build
  # gives it its one file. anything else is refused here, at evaluation, rather than building a
  # builder Cargo's build and this one disagree on.
  members = lib.mapAttrsToList (
    name: _:
    let
      entry = workspace.workspace.dependencies.${name} or { };
      path = entry.path or (throw "${toString manifest} names ${name}, which isn't a workspace crate");
      own = builtins.fromTOML (builtins.readFile (root + "/${path}/Cargo.toml"));
    in
    if own.dependencies or { } == { } then
      {
        name = crateName name;
        directory = root + "/${path}";
        # only its `src` is the build's input, so an edit to its manifest leaves the builder.
        source = root + "/${path}/src";
      }
    else
      throw "${name} takes crates of its own; the flake builds the Rust builder with libc and crates that take none"
  ) (removeAttrs (builtins.fromTOML (builtins.readFile manifest)).dependencies [ "libc" ]);

  # rustc finds a crate's own dependencies by file name, `lib<name>.rlib`, so each is written
  # under that name.
  externs = lib.concatMapStringsSep " " (name: "--extern ${name}=lib${name}.rlib") (
    [ "libc" ] ++ map (member: member.name) members
  );

  entry = lib.findFirst (
    package: package.name == "libc"
  ) (throw "Cargo.lock has no libc") lock.package;
  # the crate as `importCargoLock` fetches it in nixpkgs f9a75f41,
  # pkgs/build-support/rust/import-cargo-lock.nix. the same name, address and hash give the same
  # fixed-output path, so the vendored workspace and the builder share one download. a nixpkgs that
  # names it otherwise costs a second download, never a different libc.
  libc =
    if entry.source or null == "registry+https://github.com/rust-lang/crates.io-index" then
      pkgs.fetchurl {
        name = "crate-libc-${entry.version}.tar.gz";
        url = "https://static.crates.io/crates/libc/${entry.version}/download";
        sha256 = entry.checksum;
      }
    else
      throw "Cargo.lock pins libc from ${
        builtins.toJSON (entry.source or null)
      }; the Rust builder fetches it from crates.io alone";
in
pkgs.runCommandCC "shikumi-rust-builder"
  {
    nativeBuildInputs = [ pkgs.rustc ];
    # the workspace crates it builds from, each a directory under `root`.
    passthru.crates = map (member: member.directory) members;
  }
  ''
    mkdir libc
    tar xf ${libc} -C libc --strip-components=1
    flags="-Copt-level=2 -Cdebuginfo=0 --cap-lints=allow"
    # libc's build script, `build.rs` in the crate the lock pins, only adds cfgs for other systems
    # and old compilers, so it isn't run.
    rustc $flags --edition=2021 --crate-type=rlib --crate-name=libc libc/src/lib.rs -o liblibc.rlib
    ${lib.concatMapStrings (member: ''
      rustc $flags --edition=${edition} --crate-type=rlib --crate-name=${member.name} \
        ${member.source}/lib.rs -o lib${member.name}.rlib
    '') members}
    rustc $flags --edition=${edition} --crate-type=rlib --crate-name=shikumi_rust_builder \
      ${source}/lib.rs ${externs} -L dependency=. -o libshikumi_rust_builder.rlib
    mkdir -p $out/bin
    rustc $flags --edition=${edition} --crate-name=shikumi_rust_builder ${source}/main.rs \
      ${externs} --extern shikumi_rust_builder=libshikumi_rust_builder.rlib \
      -L dependency=. -o $out/bin/shikumi-rust-builder
  ''
