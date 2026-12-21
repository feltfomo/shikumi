# the platform matrix's machines: each distribution once, each install route at least once. a
# machine is a distribution's published disk image and the route its users install Nix by, every
# download pinned by hash, so the VM installs offline through the route's own steps.
{ pkgs, unit }:
let
  inherit (pkgs) fetchurl;

  # the most any boot's disk may hold, which its overlay can't grow past.
  diskGib = 40;

  # the Arch disk and the same day's repositories its route installs Nix from.
  arch = import ./arch-image.nix { inherit pkgs unit diskGib; };

  # each distribution's own cloud image, at a dated release, but Arch's, which is built. `bootstrap`
  # is how the image takes its first-boot configuration, as `shikumi-platform vm --bootstrap` takes
  # it. docs/capabilities/where-it-runs.md#fedora-coreos says why Fedora CoreOS isn't here.
  distributions = {
    ubuntu = {
      name = "Ubuntu 26.04 LTS";
      # a dated release build. cloud-images.ubuntu.com keeps each LTS's release builds from its
      # release on: noble's run from release-20240423.
      image = fetchurl {
        url = "https://cloud-images.ubuntu.com/releases/resolute/release-20261212/ubuntu-26.04-server-cloudimg-amd64.img";
        sha256 = "3deac6366b7ab3a2f0c60e96292362ec707ea245c8a5d3cbdff02f5afaa6f1c0";
      };
      bootstrap = "cloud-init";
    };
    debian = {
      name = "Debian 13";
      # a dated release build. cloud.debian.org keeps a release's builds from its release on:
      # bookworm's run from 20230531-1397.
      image = fetchurl {
        url = "https://cloud.debian.org/images/cloud/trixie/20261217-2695/debian-13-genericcloud-amd64-20261217-2695.qcow2";
        sha512 = "95353a3ba8480eb3560ccbb6cff82738d9d0fb066cc30fff9ce8d6978468f8cb82d5b935b8f150d3f481f33dba62be6b2236e7a79111e33569762269867a2e42";
      };
      bootstrap = "cloud-init";
    };
    fedora = {
      name = "Fedora 45";
      # the release's own image, which dl.fedoraproject.org serves until the release's end of life.
      # then it moves to archives.fedoraproject.org/pub/archive, which keeps every release: 39's is
      # there.
      image = fetchurl {
        url = "https://dl.fedoraproject.org/pub/fedora/linux/releases/45/Cloud/x86_64/images/Fedora-Cloud-Base-Generic-45-1.4.x86_64.qcow2";
        sha256 = "50bdc5e70f6a24f540932d15411c1c6ae9fcfa40fb990d876d83c5cc823b2ad0";
      };
      bootstrap = "cloud-init";
    };
    arch = {
      name = "Arch Linux, the 2026-12-01 snapshot";
      image = "${arch.image}/disk-image.qcow2";
      bootstrap = "built";
    };
  };

  lixTarball = fetchurl {
    url = "https://releases.lix.systems/lix/lix-2.95.1/lix-2.95.1-x86_64-linux.tar.xz";
    sha256 = "fd3bd869addb25143530730ebe1240f27df746f47f3ea57ddc93da6b69409f15";
  };
  nixTarball = fetchurl {
    url = "https://releases.nixos.org/nix/nix-2.36.1/nix-2.36.1-x86_64-linux.tar.xz";
    sha256 = "f2e2db957cdd61d1553e1080e984044413cf46c714ce06ba2e2cc9b84297e678";
  };
  nixInstall = fetchurl {
    url = "https://releases.nixos.org/nix/nix-2.36.1/install";
    hash = "sha256-cHR8/t6nqpMG4K7XNEc22VYCx8hVeKLUtfI+mj8bzTY=";
  };

  # how each route installs Nix: its `files`, by where they sit in the payload, the `install`
  # commands guest.sh runs as root with the payload at $payload, and `expect`, the implementation
  # and version the route installs, as `shikumi-conformance --expect` takes it.
  routes = {
    lix-installer = {
      expect = "Lix 2.95.1";
      files = {
        # install.lix.systems serves only its newest installer, at one name.
        "lix-installer" = fetchurl {
          url = "https://install.lix.systems/lix/lix-installer-x86_64-linux";
          hash = "sha256-V1ZOeKbVcSZmH+Xnk95wpyus+YNd23xcDL+t89shVF4=";
        };
        "lix.tar.xz" = lixTarball;
      };
      install = ''
        "$payload/lix-installer" install linux --no-confirm --nix-package-url "$payload/lix.tar.xz"
      '';
    };
    nix-single-user = {
      expect = "CppNix 2.36.1";
      files = {
        "install" = nixInstall;
        # where the install script's `--tarball-url-prefix` finds it: the prefix, then the path the
        # script names.
        "tarballs/kvawj1m5k2i6vzyccypvvlbphqyrvx99/nix-2.36.1-x86_64-linux.tar.xz" = nixTarball;
      };
      # the single-user install takes a /nix its user owns, which the Nix manual has root make
      # when the user can't sudo.
      install = ''
        install -d -o alice -g alice /nix
        as alice "sh $payload/install --tarball-url-prefix file://$payload/tarballs --no-daemon"
      '';
    };
    nix-multi-user = {
      inherit (routes.nix-single-user) expect files;
      # the multi-user installer wants a user who can sudo.
      install = ''
        as installer "sh $payload/install --tarball-url-prefix file://$payload/tarballs --daemon --yes"
      '';
    };
    determinate-installer = {
      expect = "Determinate Nix 3.25.0";
      files."nix-installer" = fetchurl {
        url = "https://github.com/DeterminateSystems/nix-installer/releases/download/v3.25.0/nix-installer-x86_64-linux";
        hash = "sha256-P+/zfaHdwrCMgUcGt+WVrKZhY5pCuWZDxwEaCPs8N2w=";
      };
      install = ''
        "$payload/nix-installer" install linux --no-confirm --diagnostic-endpoint ""
      '';
    };
    pacman = {
      expect = "CppNix 2.36.0";
      files = {
        arch = arch.nixRepository;
        "pacman.conf" = arch.pacmanConf "/run/shikumi/payload/arch";
      };
      # a package whose daemon serves only the nix-users group has its users join it. pacman's nix
      # 2.36.0 makes no such group.
      install = ''
        pacman --noconfirm --config "$payload/pacman.conf" -Sy nix
        if getent group nix-users > /dev/null; then
          usermod --append --groups nix-users alice
        fi
        systemctl enable --now nix-daemon.socket
      '';
    };
  };

  # `layout` is `plain`, the image's own, or `separate`: /nix and /home each on a disk of their
  # own, and the root read-only after the install.
  machine = distribution: route: {
    layout = "plain";
    budget = { inherit diskGib; };
    distribution = distributions.${distribution};
    route = routes.${route} // {
      name = route;
    };
  };
in
# what each machine is there to settle. docs/capabilities/where-it-runs.md records what each showed.
{
  # Ubuntu restricts unprivileged user namespaces through AppArmor by default, which the owned
  # sandbox needs.
  ubuntu-lix = machine "ubuntu" "lix-installer";
  # no daemon at all: Shikumi with no socket to talk to.
  ubuntu-nix-single = machine "ubuntu" "nix-single-user";
  # the upstream daemon as its own installer sets it up, with /nix on a filesystem of its own, apart
  # from the user's home and cache, and the root read-only once Nix is installed.
  debian-nix-multi = machine "debian" "nix-multi-user" // {
    layout = "separate";
  };
  # SELinux enforcing, and Determinate's own daemon in front of the socket.
  fedora-determinate = machine "fedora" "determinate-installer";
  # Nix as a distribution packages it, with the distribution's units, on the newest kernel and
  # systemd.
  arch-pacman = machine "arch" "pacman";
}
