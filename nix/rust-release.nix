# a Rust release as rust-lang publishes it, for a version the pinned nixpkgs doesn't carry: rustc
# with its standard library and Cargo from the release's tarball for the host, and the standard
# library's sources from its `rust-src` component. each is a fixed-output fetch. nixpkgs'
# `binary.nix` unpacks the release's tarball.
{
  pkgs,
  version,
  # the sha256 of `rust-<version>-<target>.tar.gz` for each Rust target the flake builds on, by
  # target, and of `rust-src-<version>.tar.gz`, each as static.rust-lang.org's `.sha256` gives it.
  targets,
  source,
}:
let
  platform = pkgs.stdenv.hostPlatform.rust.rustcTarget;
  dist =
    file: sha256:
    pkgs.fetchurl {
      url = "https://static.rust-lang.org/dist/${file}.tar.gz";
      inherit sha256;
    };
  release = pkgs.callPackage "${pkgs.path}/pkgs/development/compilers/rust/binary.nix" {
    inherit version platform;
    src = dist "rust-${version}-${platform}" targets.${platform};
    # anything but "bootstrap" installs rustc and the standard library alone. Cargo comes from
    # the same tarball as `cargo` below.
    versionType = "release";
  };
in
{
  rustc = release.rustc-unwrapped;
  inherit (release) cargo;
  # what nixpkgs' `rustPlatform.rustLibSrc` is for its own release: the `library` directory.
  rustLibSrc = pkgs.runCommand "rust-lib-src-${version}" { } ''
    tar --strip-components=1 -xzf ${dist "rust-src-${version}" source} rust-src-${version}/rust-src/lib/rustlib/src/rust/library
    mv rust-src/lib/rustlib/src/rust/library $out
  '';
}
