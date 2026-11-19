# Shikumi's Rust builder, the program every Rust unit runs. it's an input of every such unit, so
# it's built from its own two files and libc alone, never from the workspace: a change anywhere
# else in Shikumi leaves its store path, and every unit's identity, as they were. that includes
# the lock, which only libc's own entry in it reaches. libc's build script, `build.rs` in the
# crate the lock pins, only adds cfgs for other systems and old compilers, so it isn't run here.
{
  pkgs,
  # Cargo.lock, parsed.
  lock,
  # the builder crate's manifest and its `src`.
  manifest,
  source,
}:
let
  inherit (pkgs) lib;

  # the crates the builder's manifest names, which this build has to give both of its files. it
  # builds libc alone, so a manifest naming any other is refused here, at evaluation, rather than
  # building a builder Cargo's build and this one disagree on.
  dependencies = builtins.attrNames (builtins.fromTOML (builtins.readFile manifest)).dependencies;
  checkedDependencies =
    if dependencies == [ "libc" ] then
      dependencies
    else
      throw "${toString manifest} names ${builtins.toJSON dependencies}; the flake builds the Rust builder with libc alone";
  # rustc finds a crate's own dependencies by file name, `lib<name>.rlib`, so each is written
  # under that name.
  externs = lib.concatMapStringsSep " " (
    name: "--extern ${name}=lib${name}.rlib"
  ) checkedDependencies;

  entry = lib.findFirst (
    package: package.name == "libc"
  ) (throw "Cargo.lock has no libc") lock.package;
  # the crate as `importCargoLock` fetches it in nixpkgs f9a75f41,
  # pkgs/build-support/rust/import-cargo-lock.nix: the same name, address and hash give the same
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
pkgs.runCommandCC "shikumi-rust-builder" { nativeBuildInputs = [ pkgs.rustc ]; } ''
  mkdir libc
  tar xf ${libc} -C libc --strip-components=1
  flags="-Copt-level=2 -Cdebuginfo=0 --cap-lints=allow"
  rustc $flags --edition=2021 --crate-type=rlib --crate-name=libc libc/src/lib.rs -o liblibc.rlib
  rustc $flags --edition=2024 --crate-type=rlib --crate-name=shikumi_rust_builder \
    ${source}/lib.rs ${externs} -o libshikumi_rust_builder.rlib
  mkdir -p $out/bin
  rustc $flags --edition=2024 --crate-name=shikumi_rust_builder ${source}/main.rs \
    ${externs} --extern shikumi_rust_builder=libshikumi_rust_builder.rlib \
    -L dependency=. -o $out/bin/shikumi-rust-builder
''
