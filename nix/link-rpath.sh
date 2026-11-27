# `LINK_RPATH` in crates/rust, written by the flake's `rust-toolchain` on Linux: the rpath lld's
# wrapper gives a link that names no library of its own, read from a probe of each shape Shikumi
# links with the arguments its plan gives them, and the variable that turns the wrapper's own search
# off, read from the wrapper. the probes are written to the working directory.
#
# usage: link-rpath.sh RUSTC CC LLD BINTOOLS OUT
#
# RUSTC, CC, LLD and BINTOOLS are the toolchain's store paths for rustc, the C compiler, LLVM's
# bintools wrapper and the bintools. OUT gets the variable's name, then the rpath's directories, one
# per line.
set -euo pipefail
shopt -s inherit_errexit

if [ "$#" -ne 5 ]; then
  echo "usage: link-rpath.sh RUSTC CC LLD BINTOOLS OUT" >&2
  exit 2
fi
rustc=$1
cc=$2
lld=$3
bintools=$4
out=$5

link=(-Clinker="$cc/bin/cc" -Clink-arg=-fuse-ld=lld -Clink-arg=-B"$lld/bin")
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
