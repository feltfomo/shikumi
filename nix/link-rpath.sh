# `LINK_RPATH` and `LINK_ARGS` in crates/rust, as each toolchain the flake's `toolchainWith` makes
# writes them. the probes are written to the working directory.
#
# `LINK_RPATH` is the rpath lld's wrapper gives a link that names no library of its own. it's read
# from a probe of each shape Shikumi links, with the arguments its plan gives them. it also holds
# the variable that turns the wrapper's own search off, read from the wrapper. `LINK_ARGS` is the
# arguments every link with this toolchain takes beside those, which the probes link with too.
#
# usage: link-rpath.sh RUSTC CC LLD BINTOOLS OUT ARGS
#
# RUSTC, CC, LLD and BINTOOLS are the toolchain's store paths for rustc, the C compiler, LLVM's
# bintools wrapper and the bintools. OUT gets the variable's name, then the rpath's directories, one
# per line. ARGS gets the further link arguments, one per line, and is empty when there are none.
set -euo pipefail
shopt -s inherit_errexit

if [ "$#" -ne 6 ]; then
  echo "usage: link-rpath.sh RUSTC CC LLD BINTOOLS OUT ARGS" >&2
  exit 2
fi
rustc=$1
cc=$2
lld=$3
bintools=$4
out=$5
args=$6

# rust-lang's release for x86_64 Linux links through its own rust-lld by default, ahead of the `-B`
# below, and that lld sets neither the store's dynamic linker nor an rpath
# (`default_linux_linker_overrides`, `src/bootstrap/src/core/config/toml/target.rs`, at 1.99.0 and
# 1.100.0). `-Clink-self-contained=-linker` turns it off, and it's stable on that target alone
# (`check_unstable_variants`, `rustc_session/src/config.rs`). nixpkgs' rustc has it off already,
# since it's built with `--disable-lld` (pkgs/development/compilers/rust/rustc.nix).
extra=()
host=$("$rustc/bin/rustc" -vV | sed -n 's/^host: //p')
if [ "$host" = x86_64-unknown-linux-gnu ]; then
  extra+=(-Clink-self-contained=-linker)
fi
link=(-Clinker="$cc/bin/cc" -Clink-arg=-fuse-ld=lld -Clink-arg=-B"$lld/bin" "${extra[@]}")
printf 'fn main() {}\n' > main.rs
printf 'extern crate proc_macro;\n#[proc_macro]\npub fn m(t: proc_macro::TokenStream) -> proc_macro::TokenStream { t }\n' > m.rs
"$rustc/bin/rustc" --edition=2024 "${link[@]}" main.rs -o main
"$rustc/bin/rustc" --edition=2024 --crate-type=proc-macro "${link[@]}" m.rs -o m.so
runpath() {
  "$bintools/bin/readelf" -d "$1" | sed -n 's/.*Library runpath: \[\(.*\)\]/\1/p'
}
binary=$(runpath main)
macro=$(runpath m.so)
if [ -z "$binary" ] || [ "$binary" != "$macro" ]; then
  echo "a binary's rpath '$binary' and a proc-macro's '$macro' differ" >&2
  exit 1
fi
switch=$(grep -m 1 -o 'NIX_DONT_SET_RPATH_[A-Za-z0-9_]*' "$lld/bin/ld.lld")
{ echo "$switch"; tr ':' '\n' <<< "$binary"; } > "$out"
if [ "${#extra[@]}" -eq 0 ]; then
  : > "$args"
else
  printf '%s\n' "${extra[@]}" > "$args"
fi
