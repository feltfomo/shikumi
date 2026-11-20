# the conformance checks: one NixOS VM per Nix implementation, where an untrusted user runs
# `shikumi-conformance` against that VM's daemon three times, once through each transport: the
# CLI, the daemon's socket, and `ssh-ng`. the checks themselves live in the Rust harness; this file
# only starts each machine with the right Nix and runs the binary.
#
# the `ssh-ng` run reaches the same machine, as the same untrusted user, through sshd. that proves
# the client speaks to `nix-daemon --stdio` and that trust follows the user the far side logs in
# as; it doesn't prove anything about a second store or a network between two machines.
{
  pkgs,
  conformance,
  # the static busybox the engine's cases run in both executors.
  testBusybox,
  # the toolchain `shikumi build` builds with, which the Rust backend's case builds a workspace
  # with in both executors.
  rustToolchain,
  # extra harness arguments for every run, such as `[ "--perturb" "no-inputs" ]` or
  # `[ "--remove" "readdressing" ]`, to show the checks fail when a computation drifts or a step
  # is left out.
  extraArgs ? [ ],
}:
let
  inherit (pkgs) lib;

  implementations = import ./implementations.nix { inherit pkgs; };

  # the compiler the engine's opt-level 0 case runs, unwrapped, so its closure is the compiler's
  # own and not a wrapper's.
  rustc = pkgs.rustc.unwrapped;

  transports = [
    "cli"
    "socket"
    "ssh"
  ];

  # settings a derivation build tells the daemon, away from Nix's defaults, so the harness shows
  # each implementation's `nix config show` read gives the configuration's values.
  clientOptions = {
    max-silent-time = 4321;
    substitute = false;
  };

  # the daemon's own `cores`, which a derivation told nothing sees. it's set apart from the one
  # core the engine tells each of its four slots on the VM's one core, so the harness can show
  # which of the two a builder saw.
  daemonCores = 3;

  vmTest =
    name:
    { package, family }:
    let
      # a script, so the harness's arguments never pass through `su -c` quoting. each run ends
      # with a collection over the whole store, which is why it runs only in a throwaway VM.
      run = pkgs.writeShellScript "run-conformance" ''
        transport=$1
        exec ${lib.getExe conformance} --work-dir "$HOME" \
          --transport "$transport" --ssh alice@localhost --collect-garbage \
          --busybox ${lib.getExe' testBusybox "busybox"} --rustc ${rustc} \
          --rust-toolchain ${rustToolchain} \
          --expect ${lib.escapeShellArg "${family} ${package.version}"} \
          --expect-options ${lib.escapeShellArg "max-silent-time=${toString clientOptions.max-silent-time} substitute=${lib.boolToString clientOptions.substitute}"} \
          --expect-daemon-cores ${toString daemonCores} \
          ${lib.escapeShellArgs extraArgs} \
          > "$HOME/report-$transport.txt" 2> "$HOME/stderr-$transport.txt"
      '';
      # alice logs in to this machine as herself, so the far side of `ssh-ng` is the same
      # untrusted user.
      sshSetup = pkgs.writeShellScript "ssh-setup" ''
        set -euo pipefail
        shopt -s inherit_errexit
        mkdir -p -m 700 "$HOME/.ssh"
        ssh-keygen -q -t ed25519 -N "" -f "$HOME/.ssh/id_ed25519"
        cp "$HOME/.ssh/id_ed25519.pub" "$HOME/.ssh/authorized_keys"
        ssh-keyscan -t ed25519 localhost > "$HOME/.ssh/known_hosts"
      '';
    in
    pkgs.testers.runNixOSTest {
      name = "conformance-${name}";
      nodes.machine = {
        nix = {
          inherit package;
          settings = clientOptions // {
            cores = daemonCores;
            # the VM has no network, and a substituter it can't reach turns every build into a
            # wait for a timeout.
            substituters = lib.mkForce [ ];
            # stated rather than inherited, since the harness's claims rest on its user being
            # untrusted. the harness also asks the daemon and fails if it says otherwise.
            trusted-users = lib.mkForce [ "root" ];
          };
        };
        services.openssh.enable = true;
        users.users.alice.isNormalUser = true;
        # the memory root's case puts a build in memory only while the machine has 2 GiB
        # available, the reserve, which a smaller VM never has. the case mounts a memory
        # filesystem of its own, so the VM's /dev/shm doesn't matter to it.
        virtualisation.memorySize = 4096;
        # the harness works and writes its reports on this disk. the size holds the largest a run
        # writes at once, with the cores below kept off it, and room to spare; the default is
        # smaller than that.
        virtualisation.diskSize = 1536;
        # the wrong-address case has the CLI add a path these implementations' `nix` aborts on, so
        # a core is dumped by design, and as large as that process's memory. no case reads it and
        # the VM is thrown away, so the crash is only logged. Storage alone still writes the core
        # to disk while it's handled; with ProcessSizeMax 0 nothing is, as coredump.conf(5) says.
        systemd.coredump.settings.Coredump = {
          Storage = "none";
          ProcessSizeMax = 0;
        };
        # each run ends by collecting garbage, and the test script's own programs are rooted only
        # by this.
        system.extraDependencies = [
          testBusybox
          rustToolchain
          sshSetup
          rustc
          run
        ];
      };
      testScript = ''
        transports = ${builtins.toJSON transports}
        machine.wait_for_unit("multi-user.target")
        machine.wait_for_unit("nix-daemon.socket")
        machine.wait_for_unit("sshd.service")
        machine.succeed("su - alice -c ${sshSetup}")
        statuses = {}
        for transport in transports:
            statuses[transport], _ = machine.execute(f"su - alice -c '${run} {transport}'")
            for kind in ["report", "stderr"]:
                machine.copy_from_machine(f"/home/alice/{kind}-{transport}.txt")
            print(machine.succeed(f"cat /home/alice/report-{transport}.txt /home/alice/stderr-{transport}.txt"))
        # one derivation every run builds alike: its output path and NAR hash have to be the same
        # whichever transport built it.
        shared = {
            transport: [
                line
                for line in machine.succeed(f"cat /home/alice/report-{transport}.txt").splitlines()
                if "\tshared-derivation\t" in line
            ]
            for transport in transports
        }
        assert shared["cli"] and all(lines == shared["cli"] for lines in shared.values()), shared
        assert all(status == 0 for status in statuses.values()), f"shikumi-conformance exited {statuses}"
      '';
    };
in
lib.mapAttrs' (
  name: value: lib.nameValuePair "conformance-${name}" (vmTest name value)
) implementations
