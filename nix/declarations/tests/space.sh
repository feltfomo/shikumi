# runs a command with the build directory replaced by a tmpfs of its own, BYTES and INODES in size,
# for the checks that run the producer: each of their private stores holds a byte copy of nixpkgs,
# since the build directory and the store are different filesystems. on a tmpfs of its own a check
# can't fill the build space its neighbours share, nor be failed by them, and a check that outgrows
# its budget fails with ENOSPC every time, however busy the machine is.
#
# usage: space.sh BYTES INODES COMMAND...
#
# mounting takes a user namespace of its own with its user mapped to root, and the command runs in
# a second one nested in it with the build user mapped back, so it runs as the same user, with the
# same files, as it would without the mount. the tmpfs goes when the last process in its mount
# namespace exits.
set -euo pipefail

if [ "${1-}" != --mounted ]; then
  exec unshare --user --map-root-user --mount -- bash "$0" --mounted "$(id -u)" "$(id -g)" "$@"
fi
user=$2
group=$3
bytes=$4
inodes=$5
shift 5

mount -t tmpfs -o "size=$bytes,nr_inodes=$inodes,mode=0700" space "$TMPDIR"
cd "$TMPDIR"
status=0
unshare --user --map-user="$user" --map-group="$group" -- "$@" || status=$?
if [ "$status" -ne 0 ]; then
  # a write past either limit fails with ENOSPC, so a failure above that names it is the budget's.
  echo "the check failed using $(df -B1 --output=used "$TMPDIR" | sed -n 2p | tr -d ' ') of its" \
    "$bytes bytes and $(df --output=iused "$TMPDIR" | sed -n 2p | tr -d ' ') of its $inodes" \
    "inodes; ENOSPC above means it outgrew the budget set in nix/declarations-checks.nix" >&2
fi
exit "$status"
