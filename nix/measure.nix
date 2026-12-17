# the store measurement VMs, one per Nix implementation, from the same definitions the conformance
# checks use. each is a NixOS test driver run by hand, never a check. a VM's plan can do these.
#
# - fill its store to millions of paths and collect garbage in it.
# - build the overhead fixture through the engine with `shikumi-bench overhead`, whose units run
#   the busybox the flake defines for tests.
# - build a generated workspace with `shikumi build`, alone or against Cargo with
#   `shikumi-bench bar`. the bar keeps each workspace in a Git repository of its own and runs the
#   toolchain's own cargo.
#
# the VM has no network. so a plan that builds a checkout fixture with registry crates first adds
# each `.crate` from the fixture's Cargo home to the store by content, as the fixed-output download
# it stands for, which an untrusted user may do.
#
# the driver keeps its VM's state under `$XDG_RUNTIME_DIR` and shares `$XDG_RUNTIME_DIR/shared-xchg`
# with it, which the VM sees at /tmp/shared. it runs `plan.sh` from there as the untrusted user
# alice, and copies alice's `out` directory back there every half minute and at the end, so a run
# that stops keeps every record it wrote. QEMU's sockets live under that directory too, so its path
# has to stay short enough for a 108-byte socket path. /etc/shikumi/disposable-store declares the
# VM's store disposable, which `shikumi-bench store` refuses to run without.
{
  pkgs,
  bench,
  # the CLI, with the Rust toolchain it builds with by default.
  shikumi,
  # the static busybox the overhead fixture's units run, which `plan.sh` finds in
  # SHIKUMI_TEST_BUSYBOX.
  testBusybox,
  # the toolchain `shikumi build` builds with by default, which `plan.sh` finds in
  # SHIKUMI_RUST_TOOLCHAIN, so the bar's Cargo is the same toolchain's.
  rustToolchain,
}:
let
  inherit (pkgs) lib;

  implementations = import ./implementations.nix { inherit pkgs; };

  # two million small paths take a directory entry, an inode and a database row each.
  diskSize = 65536;

  # each variant separates what one store shape adds. `optimise-` turns on auto-optimise-store, so
  # every file is hard-linked through /nix/store/.links, which a targeted delete sweeps on every
  # call. `plain-` boots from a full system disk image instead, so the store is a plain directory on
  # the root ext4 filesystem, with no image and no overlay.
  variants = {
    "" = { };
    # builds in cgroups of their own, which every implementation takes only with the `cgroups`
    # experimental feature (CppNix 2.35.3 and Determinate Nix 3.24.2
    # src/libstore/linux/build/linux-derivation-builder.cc; Lix 2.95.4 and 2.96.0
    # lix/libstore/settings/use-cgroups.md).
    "cgroups-" = {
      nix.settings = {
        use-cgroups = true;
        extra-experimental-features = [ "cgroups" ];
      };
    };
    "optimise-" = {
      nix.settings.auto-optimise-store = true;
    };
    "plain-" = {
      virtualisation = {
        useBootLoader = true;
        useNixStoreImage = lib.mkForce false;
        writableStore = lib.mkForce false;
      };
      # the system image is only as large as the closure. the disk behind it is diskSize, so the
      # partition and the filesystem grow into it at boot. growpart runs before
      # systemd-growfs-root, which autoResize asks for. it's set through virtualisation.fileSystems
      # because the VM module overrides fileSystems with that, and drops a plain fileSystems."/".
      boot.growPartition = true;
      virtualisation.fileSystems."/".autoResize = true;
    };
  };

  driver =
    variant: name:
    { package, ... }:
    (pkgs.testers.runNixOSTest {
      name = "measure-${variant}${name}";
      globalTimeout = 12 * 3600;
      nodes.machine = {
        imports = [ variants.${variant} ];
        virtualisation = {
          cores = 16;
          memorySize = 16384;
          inherit diskSize;
          # an image of the VM's closure with a disk-backed writable layer, not the host's store
          # over 9p, so a collection walks a store of the VM's own size and a filled store grows
          # on disk as a real one does.
          useNixStoreImage = true;
          writableStore = true;
          writableStoreUseTmpfs = false;
        };
        nix = {
          inherit package;
          # `cores` stays NixOS's default of 0, which gives a build the whole machine unless its
          # client says otherwise.
          settings = {
            # the VM has no network, and a substituter it can't reach turns every build into a
            # wait for a timeout.
            substituters = lib.mkForce [ ];
            # stated rather than inherited: the measurement runs as an untrusted user, as the
            # conformance checks do.
            trusted-users = lib.mkForce [ "root" ];
          };
        };
        # the test instrumentation forces `clocksource=acpi_pm` (nixos/modules/testing/
        # test-instrumentation.nix in the pinned nixpkgs), where every clock read traps. the daemon
        # reads the clock all the time, so a collection measured there measures the trap. the
        # kernel takes the last `clocksource=` it's given.
        boot.kernelParams = lib.mkAfter [ "clocksource=kvm-clock" ];
        users.users.alice.isNormalUser = true;
        environment = {
          etc."shikumi/disposable-store".text = "this VM's store is collected and filled by measurements\n";
          systemPackages = [
            pkgs.git
            shikumi
            bench
          ];
          variables = {
            SHIKUMI_TEST_BUSYBOX = lib.getExe' testBusybox "busybox";
            SHIKUMI_RUST_TOOLCHAIN = "${rustToolchain}";
          };
        };
        systemd.services.shikumi-sync = {
          path = [ pkgs.coreutils ];
          script = ''
            mkdir -p /tmp/shared/out
            while true; do
              cp -r --no-preserve=all /home/alice/out/. /tmp/shared/out/ || true
              sleep 30
            done
          '';
        };
        # collections run inside, and the measurement's own tools are rooted only by this.
        system.extraDependencies = [
          rustToolchain
          testBusybox
          shikumi
          bench
        ];
      };
      testScript = ''
        machine.wait_for_unit("multi-user.target")
        machine.wait_for_unit("nix-daemon.socket")
        # a store on a filesystem smaller than the disk fills partway up the sizes, so a layout
        # that didn't grow into the disk fails here, before the plan.
        store_kib = int(machine.succeed("df --output=size -k /nix/store | tail -n 1"))
        assert store_kib >= ${toString diskSize} * 1024 * 9 // 10, (
            f"the store's filesystem holds {store_kib} KiB of a ${toString diskSize} MiB disk"
        )
        # virtiofsd runs unprivileged on the host, so only root here can write the shared
        # directory. alice writes into her home, and root copies it out.
        machine.succeed("su - alice -c 'mkdir -p out'")
        machine.succeed("systemctl start shikumi-sync.service")
        status, _ = machine.execute(
            "su - alice -c 'bash /tmp/shared/plan.sh' > /tmp/shared/plan.log 2>&1",
            timeout=None,
        )
        machine.succeed("systemctl stop shikumi-sync.service")
        machine.succeed("cp -r --no-preserve=all /home/alice/out/. /tmp/shared/out/")
        machine.succeed(f"echo {status} > /tmp/shared/plan.exit")
        assert status == 0, f"plan.sh exited {status}"
      '';
    }).driver;
in
lib.concatMapAttrs (
  variant: _:
  lib.mapAttrs' (
    name: value: lib.nameValuePair "measure-gc-${variant}${name}" (driver variant name value)
  ) implementations
) variants
