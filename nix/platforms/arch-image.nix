# the Arch machine's disk, built from the Arch Linux Archive's bootstrap tarball of 2026-12-01 and
# that day's packages, since the Archive keeps no cloud image, and the configuration its pacman
# reads them by.
{
  pkgs,
  unit,
  diskGib,
}:
let
  inherit (pkgs) lib fetchurl vmTools;

  snapshot = "https://archive.archlinux.org/repos/2026/12/01";
  bootstrap = fetchurl {
    url = "https://archive.archlinux.org/iso/2026.12.01/archlinux-bootstrap-2026.12.01-x86_64.tar.zst";
    sha256 = "9aae9261f3cbbbec396f73ca0173834f0f451e33679ad753f1a80a0dec7eeb0c";
  };
  packages = import ./arch-packages.nix;
  fetchPackage =
    {
      repo,
      file,
      sha256,
    }:
    fetchurl {
      url = "${snapshot}/${repo}/os/x86_64/${file}";
      inherit sha256;
    };
  databases = {
    core = fetchurl {
      url = "${snapshot}/core/os/x86_64/core.db";
      sha256 = "30044192a40e5a3151d280cd51ead1a1f861f7a4d8a0f332bd32f85db73da4f5";
    };
    extra = fetchurl {
      url = "${snapshot}/extra/os/x86_64/extra.db";
      sha256 = "9a2dd08eb66aac05916cc3ec54ababbfe445d01be31436d058ebe0b119075c91";
    };
  };

  # a package and its database, laid out as pacman's file server expects: `<repo>/<file>`.
  repositoryOf =
    entries:
    pkgs.linkFarm "arch-2026-12-01" (
      lib.mapAttrsToList (repo: db: {
        name = "${repo}/${repo}.db";
        path = db;
      }) databases
      ++ map (entry: {
        name = "${entry.repo}/${entry.file}";
        path = fetchPackage entry;
      }) entries
    );

  system = repositoryOf packages.system;

  # pacman's configuration for the snapshot's repositories, served from `repository`.
  pacmanConf =
    repository:
    pkgs.replaceVars ./pacman.conf {
      inherit repository;
    };
in
{
  inherit pacmanConf;

  # the route's `pacman -S nix` reads the same day's repositories.
  nixRepository = repositoryOf packages.nix;

  image = vmTools.runInLinuxVM (
    pkgs.runCommand "arch-2026-12-01-disk"
      {
        memSize = 2048;
        # as large as a machine's disk may grow, since nothing grows the filesystem at boot as a
        # cloud image's does. the image is sparse, so the store keeps only what's written.
        preVM = vmTools.createEmptyImage {
          size = diskGib * 1024;
          fullName = "Arch Linux, 2026-12-01";
        };
        nativeBuildInputs = with pkgs; [
          util-linux
          e2fsprogs
          parted
          gnutar
          zstd
        ];
      }
      ''
        set -euo pipefail
        shopt -s inherit_errexit
        # a VM of nixpkgs' own unpacks the bootstrap onto the disk, and the bootstrap's pacman
        # installs the system from the snapshot's packages, offline.
        parted --script /dev/vda mklabel msdos mkpart primary ext4 1MiB 100% set 1 boot on
        mkfs.ext4 -q -L arch /dev/vda1
        mkdir -p /target
        mount /dev/vda1 /target
        # the bootstrap's own programs, on its own PATH, not the builder's.
        inside() {
          chroot /target /usr/bin/env -i PATH=/usr/bin HOME=/root TERM=dumb "$@"
        }
        tar --zstd -xpf ${bootstrap} -C /target --strip-components 1
        for fs in dev proc sys; do
          mount --rbind /$fs /target/$fs
        done
        # the repository's links name the store, which the bootstrap's root doesn't have, so its
        # files are copied in, and removed once pacman is done with them.
        cp -rL ${system} /target/repository
        cp ${pacmanConf "/repository"} /target/etc/pacman.conf
        inside pacman --noconfirm -Sy base linux mkinitcpio grub openssh sudo
        echo 'LABEL=arch / ext4 rw,relatime 0 1' > /target/etc/fstab
        # what systemd-firstboot would otherwise ask at the console on the first boot, where nobody
        # answers.
        inside systemd-firstboot --force --locale=C.UTF-8 --keymap=us --timezone=UTC \
          --hostname=arch --root-shell=/bin/bash --root-password-hashed='!'
        # the console the host reads is the first serial port, and nobody waits at a menu.
        sed -i -e 's/^GRUB_TIMEOUT=.*/GRUB_TIMEOUT=0/' \
          -e 's/^GRUB_CMDLINE_LINUX_DEFAULT=.*/GRUB_CMDLINE_LINUX_DEFAULT="console=ttyS0"/' \
          /target/etc/default/grub
        inside grub-install --target=i386-pc /dev/vda
        inside grub-mkconfig -o /boot/grub/grub.cfg
        # the job unit, enabled, so the image boots straight into the matrix's job.
        cp ${unit} /target/etc/systemd/system/shikumi-job.service
        inside systemctl enable sshd.service shikumi-job.service
        rm -r /target/repository
        umount -R /target/dev /target/proc /target/sys
        umount /target
      ''
  );
}
