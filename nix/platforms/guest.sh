# the platform matrix's job in a machine, run as root by the `shikumi-job` unit on every boot, for
# the phase the job disk names. every phase ends by writing its results to the results disk and
# powering the machine off.
#
# usage: guest.sh, with the payload's files mounted at /run/shikumi/payload and its binary cache's
#        disk at /dev/disk/by-id/virtio-shikumi-cache.
set -euo pipefail
shopt -s inherit_errexit

payload=/run/shikumi/payload
cache=/run/shikumi/cache
results=/run/shikumi/results
mkdir -p "$cache" "$results" /run/shikumi/cache-disk /run/shikumi/cache-writes
mount -o ro /dev/disk/by-id/virtio-shikumi-cache /run/shikumi/cache-disk
# a binary cache Nix reads is one it may write to as well, as CppNix 2.36.1's `nix copy --from`
# makes its build-trace-v2 directory, so the read-only disk is seen through a writable overlay.
mount -t tmpfs tmpfs /run/shikumi/cache-writes
mkdir -p /run/shikumi/cache-writes/upper /run/shikumi/cache-writes/work
mount -t overlay overlay -o lowerdir=/run/shikumi/cache-disk,upperdir=/run/shikumi/cache-writes/upper,workdir=/run/shikumi/cache-writes/work "$cache"
# ROUTE, LAYOUT, TOOL, ROOTS and the settings the checks expect, from nix/platforms/default.nix.
# shellcheck source=/dev/null
source "$payload/machine.env"
# the phase, then the checks a run runs or the one a fault is planted in.
read -r phase checks < <(tar -xOf /dev/disk/by-id/virtio-shikumi-job job)

finish() {
  status=$?
  echo "$status" > "$results/$phase.exit"
  journalctl -b --no-pager > "$results/$phase.journal" 2>&1 || true
  tar -cf /dev/disk/by-id/virtio-shikumi-results -C "$results" .
  sync
  systemctl poweroff --force
}
trap finish EXIT

# alice runs every check, as a user the daemon doesn't trust. installer installs where a route's
# installer wants a user who can sudo, as the multi-user installer does.
users() {
  useradd --create-home --shell /bin/bash alice
  useradd --create-home --shell /bin/bash installer
  echo 'installer ALL=(ALL) NOPASSWD: ALL' > /etc/sudoers.d/installer
  chmod 0440 /etc/sudoers.d/installer
}

as() {
  local user=$1
  shift
  runuser --login "$user" --command "$*"
}

# the route's own install, from its entry in nix/platforms/machines.nix.
install_route() {
  # shellcheck source=/dev/null
  source "$payload/route.sh"
}

# what the checks need set apart from each route's defaults, written where that route reads its
# settings. the machine has no network, so it has no substituters, and the daemon's `cores` is
# the value `shikumi-conformance --expect-daemon-cores` is given, as the gate's VMs set it.
configure() {
  local daemon=/etc/nix/nix.conf
  # Determinate's installer owns nix.conf and includes nix.custom.conf for the user's own lines.
  [ -e /etc/nix/nix.custom.conf ] && daemon=/etc/nix/nix.custom.conf
  if [ "$ROUTE" = nix-single-user ]; then
    daemon=/home/alice/.config/nix/nix.conf
  fi
  install -d -o alice -g alice /home/alice/.config /home/alice/.config/nix
  printf '%s\n' 'substituters =' "cores = $DAEMON_CORES" >> "$daemon"
  # the options a derivation build tells the daemon, from the client's configuration, as
  # `--expect-options` names them.
  printf '%s\n' "max-silent-time = $MAX_SILENT_TIME" "substitute = $SUBSTITUTE" \
    >> /home/alice/.config/nix/nix.conf
  chown alice:alice /home/alice/.config/nix/nix.conf
  if [ "$ROUTE" != nix-single-user ]; then
    systemctl restart nix-daemon.service || systemctl restart determinate-nixd.service
  fi
}

# the payload's paths, copied in by the machine's own Nix and rooted, since every conformance run
# ends with a collection over the whole store.
import_payload() {
  local who=root
  if [ "$ROUTE" = nix-single-user ]; then
    who=alice
    # the single user imports the cache itself, and Nix writes into a cache it reads.
    chown alice "$cache"
  fi
  as "$who" "nix --extra-experimental-features nix-command copy --no-check-sigs \
    --from file://$cache \$(cat $ROOTS)"
  as "$who" "mkdir -p /nix/var/nix/gcroots/shikumi && n=0 && for path in \$(cat $ROOTS); do \
    n=\$((n + 1)); ln -sfn \"\$path\" /nix/var/nix/gcroots/shikumi/\$n; done"
}

# the `separate` layout's /nix, made before the route installs into it.
separate_nix() {
  mkfs.ext4 -q -L shikumi-nix /dev/disk/by-id/virtio-shikumi-nix
  mkdir -p /nix
  echo 'LABEL=shikumi-nix /nix ext4 defaults 0 2' >> /etc/fstab
  mount /nix
}

# the rest of the `separate` layout, once Nix is installed: /home on a disk of its own, /var in
# memory, and the root read-only from the next boot on. cloud-init is turned off first, since it
# writes under the root at every boot.
read_only_root() {
  touch /etc/cloud/cloud-init.disabled
  # the installer links the daemon's units into /nix, which isn't mounted yet when systemd loads
  # its units at boot, so the daemon wouldn't start. copies of them are what Determinate's installer
  # makes for a /nix of its own.
  for unit in nix-daemon.service nix-daemon.socket; do
    cp --remove-destination "$(readlink -f "/etc/systemd/system/$unit")" "/etc/systemd/system/$unit"
  done
  mkfs.ext4 -q -L shikumi-home /dev/disk/by-id/virtio-shikumi-home
  mount /dev/disk/by-id/virtio-shikumi-home /mnt
  cp -a /home/. /mnt/
  umount /mnt
  echo 'LABEL=shikumi-home /home ext4 defaults 0 2' >> /etc/fstab
  echo 'tmpfs /var tmpfs mode=0755 0 0' >> /etc/fstab
  sed -i -E 's|^([^#[:space:]]+[[:space:]]+/[[:space:]]+[^[:space:]]+[[:space:]]+)([^[:space:]]+)|\1\2,ro|' /etc/fstab
}

# the `ssh-ng` transport reaches this machine as alice herself, as the conformance VMs' does.
ssh_key() {
  as alice 'mkdir -p -m 700 ~/.ssh && ssh-keygen -q -t ed25519 -N "" -f ~/.ssh/id_ed25519 \
    && cp ~/.ssh/id_ed25519.pub ~/.ssh/authorized_keys \
    && ssh-keyscan -t ed25519 localhost > ~/.ssh/known_hosts'
}

case $phase in
  # Nix by the machine's route, and Shikumi's payload into its store.
  install)
    {
      users
      if [ "$LAYOUT" = separate ]; then
        separate_nix
      fi
      install_route
      configure
      import_payload
      ssh_key
      if [ "$LAYOUT" = separate ]; then
        read_only_root
      fi
    } > "$results/install.log" 2>&1
    ;;
  # `run CHECK...`: the checks, by `shikumi-platform guest`.
  run)
    mapfile -t arguments < "$payload/guest-args"
    for check in $checks; do
      arguments+=(--only "$check")
    done
    "$TOOL" guest --out "$results" "${arguments[@]}"
    ;;
  # `fault CHECK`: the one check, with its fault planted.
  fault)
    mapfile -t arguments < "$payload/guest-args"
    "$TOOL" guest --out "$results" "${arguments[@]}" --fault "$checks"
    ;;
  *)
    echo "the job disk names no phase this script knows: $phase" >&2
    exit 1
    ;;
esac
