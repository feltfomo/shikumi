# the conformance checks: one NixOS test per Nix implementation, with one VM for each transport
# (the CLI, the daemon's socket, and `ssh-ng`), where an untrusted user runs `shikumi-conformance`
# against that VM's own daemon. the checks themselves live in the Rust harness. this file starts
# each machine with the right Nix.
{
  pkgs,
  conformance,
  # the static busybox the engine's cases run in both executors.
  testBusybox,
  # every toolchain Shikumi builds with, the one `shikumi build` builds with unless told otherwise
  # first. the Rust backend's cases build with each, the rest with the first.
  supportedToolchains,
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

  # the warm-against-fresh case's workspace, its crates' files already on the VM.
  ripgrep = import ./ripgrep.nix { inherit pkgs; };

  # what each VM serves as crates.io's download host, which the sandbox's fetch case downloads: one
  # crate, named as crates/conformance/src/fetch.rs asks for it, and a certificate for the host that
  # vouches for itself, laid out as the CA bundle a toolchain names.
  downloadHost = "static.crates.io";
  served =
    pkgs.runCommand "served-crate"
      {
        nativeBuildInputs = [ pkgs.openssl ];
      }
      ''
        mkdir -p $out/www/crates/served/1.0.0 $out/etc/ssl/certs $out/tls
        echo "a crate the machine serves" > $out/www/crates/served/1.0.0/download
        openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 36500 \
          -subj "/CN=${downloadHost}" -addext "subjectAltName=DNS:${downloadHost}" \
          -keyout $out/tls/key.pem -out $out/etc/ssl/certs/ca-bundle.crt
      '';

  # what a run needs rooted in the store it collects, beyond its own script's closure: each
  # toolchain, the busybox and rustc its cases run, and ripgrep's crates, which the machine can't
  # download.
  rooted = supportedToolchains ++ [
    ripgrep.crates
    testBusybox
    rustc
  ];

  # each transport's run gets a machine, and so a store, of its own, so the three run side by side.
  # in one store they couldn't, since each run reads the whole store and collects it (the
  # harness's netzero and roots cases). one run's collection would take what another's CLI added
  # between two commands. the value is the machine's memory in MiB.
  transports = {
    cli = 2048;
    # the memory root's case runs only here. a build places a run in memory only while the machine
    # has the reserve, its margin and a run's room for each run in memory available, with rustc
    # running beside them, and the case's first step checks the machine against the engine's line
    # before it builds. the case mounts a memory filesystem of its own, so the VM's /dev/shm
    # doesn't matter to it.
    socket = 6144;
    ssh = 2048;
  };

  # how the `cli` machine's daemon is set for each run of the harness's daemon-setting cases, by the
  # name `--setting` takes, as lines of Nix configuration. the first is the machine's own setting.
  daemonSettings = [
    {
      name = "sandboxed";
      lines = "";
    }
    {
      name = "unsandboxed";
      lines = "sandbox = false";
    }
    {
      name = "relaxed";
      lines = "sandbox = relaxed";
    }
    {
      # a file under a directory every sandbox has, which the daemon mounts there. the path is
      # crates/conformance/src/settings.rs's.
      name = "added";
      lines = "extra-sandbox-paths = /etc/shikumi-added=/var/lib/shikumi-added";
    }
    {
      # a symlink, as NixOS's own files in /etc are, which the daemon copies there instead.
      name = "linked";
      lines = "extra-sandbox-paths = /etc/shikumi-linked=/etc/hostname";
    }
  ];

  # restarts the machine's daemon with `$1` added to its configuration, through the variable every
  # implementation reads after its files, and prints the sandbox settings as the restarted daemon
  # reads them, in that process's own environment.
  restartDaemon = pkgs.writeShellScript "restart-daemon" ''
    set -euo pipefail
    shopt -s inherit_errexit
    mkdir -p /run/systemd/system/nix-daemon.service.d
    printf '[Service]\nEnvironment="NIX_CONFIG=%s"\n' "$1" \
      > /run/systemd/system/nix-daemon.service.d/setting.conf
    systemctl daemon-reload
    systemctl restart nix-daemon.service
    systemctl is-active --quiet nix-daemon.service
    pid=$(systemctl show --property MainPID --value nix-daemon.service)
    config=$(tr '\0' '\n' < "/proc/$pid/environ" | sed -n 's/^NIX_CONFIG=//p')
    NIX_CONFIG="$config" nix --extra-experimental-features nix-command config show \
      | sed -n '/^sandbox = /p;/^sandbox-paths = /p'
  '';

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

  # the most memory the guest's processes held at once, sampled from inside it for its whole life,
  # so a machine's size rests on a reading.
  memoryPeak = pkgs.writeShellScript "memory-peak" ''
    set -euo pipefail
    shopt -s inherit_errexit
    peak=0
    while true; do
      while read -r key value _; do
        case $key in
          MemTotal:) total=$value ;;
          MemAvailable:) available=$value ;;
        esac
      done < /proc/meminfo
      used=$((total - available))
      if [ "$used" -gt "$peak" ]; then
        peak=$used
        printf '%s\n' "$peak" > /run/memory-peak-kib.new
        mv /run/memory-peak-kib.new /run/memory-peak-kib
      fi
      sleep 0.2
    done
  '';

  # the harness's run as an untrusted user on the machine it's on, given the transport and any
  # further arguments, for an implementation as `--expect` names it. it prints the report on stdout
  # and the run's steps on stderr, for its caller to keep where it wants. a script, so the
  # harness's arguments never pass through `su -c` quoting. each run ends with a collection over
  # the whole store, which is why it runs only in a throwaway VM.
  runFor =
    expect:
    pkgs.writeShellScript "run-conformance" ''
      transport=$1
      shift
      # a work directory of each transport's own, as one machine runs them one after another.
      mkdir -p "$HOME/$transport"
      exec ${lib.getExe conformance} --work-dir "$HOME/$transport" \
          --transport "$transport" --ssh alice@localhost --collect-garbage \
          --busybox ${lib.getExe' testBusybox "busybox"} --rustc ${rustc} \
          ${
            lib.concatMapStringsSep " " (toolchain: "--rust-toolchain ${toolchain}") supportedToolchains
          } \
          --ripgrep ${ripgrep.source} --ripgrep-vendor ${ripgrep.vendor} \
          --ripgrep-crates ${ripgrep.crates} \
          --expect ${lib.escapeShellArg expect} \
          --expect-options ${lib.escapeShellArg "max-silent-time=${toString clientOptions.max-silent-time} substitute=${lib.boolToString clientOptions.substitute}"} \
          --expect-daemon-cores ${toString daemonCores} \
          ${lib.escapeShellArgs extraArgs} "$@"
    '';

  vmTest =
    name:
    { package, family }:
    let
      run = runFor "${family} ${package.version}";
      # the `ssh-ng` run reaches its own machine through sshd. alice logs in to this machine as
      # herself, so the far side is the same untrusted user. that proves the client speaks to
      # `nix-daemon --stdio` and that trust follows the user the far side logs in as. it proves
      # nothing about a second store or a network between two machines.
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
      nodes = lib.mapAttrs (transport: memorySize: { config, ... }: {
        services = {
          openssh.enable = true;
          # the host the fetch case downloads from, found only through the machine's resolver. it
          # answers on the machine's own address, since a daemon may give a fetch a loopback apart
          # from the machine's.
          dnsmasq = {
            enable = true;
            settings = {
              no-resolv = true;
              address = "/${downloadHost}/${config.networking.primaryIPAddress}";
            };
          };
          nginx = {
            enable = true;
            virtualHosts.${downloadHost} = {
              onlySSL = true;
              root = "${served}/www";
              sslCertificate = "${served}/etc/ssl/certs/ca-bundle.crt";
              sslCertificateKey = "${served}/tls/key.pem";
            };
          };
        };
        networking.firewall.allowedTCPPorts = [ 443 ];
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
        users.users.alice.isNormalUser = true;
        virtualisation.memorySize = memorySize;
        # the harness works and writes its reports on this disk. the size holds the largest a run
        # writes at once, with the cores below kept off it, and room to spare. the default is
        # smaller than that. the socket's run builds ripgrep four times over, so its disk holds
        # that.
        virtualisation.diskSize = if transport == "socket" then 8192 else 1536;
        systemd = {
          # a proxy that answers nothing, so a fetch that read the user's own settings would fail.
          tmpfiles.rules = [
            "f /home/alice/.curlrc 0644 alice users - proxy=http://127.0.0.1:9"
            # what the `added` setting puts in the sandbox.
            "f /var/lib/shikumi-added 0644 root root - added"
          ];
          # the wrong-address case has the CLI add a path these implementations' `nix` aborts on,
          # so a core is dumped by design, and as large as that process's memory. no case reads it
          # and the VM is thrown away, so the crash is only logged. `Storage` alone still writes
          # the core to disk while it's handled. with `ProcessSizeMax` 0 nothing is, as
          # coredump.conf(5) says.
          coredump.settings.Coredump = {
            Storage = "none";
            ProcessSizeMax = 0;
          };
          services.memory-peak = {
            wantedBy = [ "multi-user.target" ];
            path = [ pkgs.coreutils ];
            serviceConfig.ExecStart = memoryPeak;
          };
        };
        # each run ends by collecting garbage, and the test script's own programs are rooted only
        # by this.
        system.extraDependencies = rooted ++ [
          sshSetup
          served
          run
          restartDaemon
        ];
      }) transports;
      # the three machines run their transports at once, each from a thread of its own: the
      # driver talks to each machine over that machine's own shell.
      testScript = ''
        import json
        import shlex
        import time
        from concurrent.futures import ThreadPoolExecutor

        nodes = {${
          lib.concatMapStringsSep ", " (transport: "\"${transport}\": ${transport}") (
            lib.attrNames transports
          )
        }}

        # the daemon-setting cases, once the machine's run and its collection are over, so nothing
        # else is asked of the daemon they restart.
        def settings(node):
            failed = 0
            for name, lines in [${
              lib.concatMapStringsSep ", " (
                { name, lines }: "(${builtins.toJSON name}, ${builtins.toJSON lines})"
              ) daemonSettings
            }]:
                began = time.monotonic()
                back, read = node.execute(f"${restartDaemon} {shlex.quote(lines)}")
                assert back == 0, f"the daemon didn't come back set as {name}: {read}"
                node.succeed(f"echo {shlex.quote(read)} > /tmp/setting-read; chmod 644 /tmp/setting-read")
                status, said = node.execute(
                    f"su - alice -c '${run} cli --setting {name} --setting-read \"$(cat /tmp/setting-read)\"' 2>&1",
                    timeout=None,
                )
                print(said)
                print(f"daemon set as {name}: exit {status}, {time.monotonic() - began:.1f} s")
                failed = failed or status
            return failed

        def run(transport):
            node = nodes[transport]
            node.wait_for_unit("multi-user.target")
            node.wait_for_unit("nix-daemon.socket")
            node.wait_for_unit("sshd.service")
            node.wait_for_unit("memory-peak.service")
            node.wait_for_unit("dnsmasq.service")
            node.wait_for_unit("nginx.service")
            if transport == "ssh":
                node.succeed("su - alice -c ${sshSetup}")
            # no timeout, since the harness fails an operation left unanswered past its own
            # deadline and names it. the driver's default of 15 minutes would cut a run that's
            # only slow, on a slower or busier machine, and leave its report without its rows.
            status, _ = node.execute(
                f"su - alice -c '${run} {transport} --fetch-served ${served} > report-{transport}.json 2> stderr-{transport}.txt'",
                timeout=None,
            )
            node.copy_from_machine(f"/home/alice/report-{transport}.json")
            node.copy_from_machine(f"/home/alice/stderr-{transport}.txt")
            # before the report, which a run that failed early hasn't written.
            print(node.succeed(f"cat /home/alice/stderr-{transport}.txt"))
            report = json.loads(node.succeed(f"cat /home/alice/report-{transport}.json"))
            print(json.dumps(report, indent=1))
            # after a red run too, since they rest on nothing it left but the store.
            if transport == "cli":
                status = settings(node) or status
            peak = int(node.succeed("cat /run/memory-peak-kib"))
            print(f"memory peak {transport}: {peak} KiB of {node.succeed('grep MemTotal /proc/meminfo').split()[1]} KiB")
            return status, report

        start_all()
        with ThreadPoolExecutor(max_workers=len(nodes)) as runs:
            done = dict(zip(nodes, runs.map(run, nodes)))
        statuses = {transport: status for transport, (status, _) in done.items()}
        # first, since a run that failed part way leaves its report short, and its rows can't be
        # compared.
        assert all(status == 0 for status in statuses.values()), f"shikumi-conformance exited {statuses}"
        # one derivation every run builds alike: its output path and NAR hash have to be the same
        # whichever transport's daemon built it.
        shared = {
            transport: [row for row in report["checks"] if row["case"] == "shared-derivation"]
            for transport, (_, report) in done.items()
        }
        assert shared["cli"] and all(lines == shared["cli"] for lines in shared.values()), shared
      '';
    };
in
{
  # the platform matrix runs the same harness on each distribution's own Nix, with the same paths
  # rooted and the same settings apart from each route's defaults.
  run = runFor;
  inherit rooted clientOptions daemonCores;
  # `memory`, in MiB, is what the gate admits each check by, since its VMs run at once. it's on
  # the check's attribute set, outside its derivation, so declaring it moves no build.
  checks = lib.mapAttrs' (
    name: value:
    lib.nameValuePair "conformance-${name}" (
      vmTest name value // { memory = lib.foldl' builtins.add 0 (lib.attrValues transports); }
    )
  ) implementations;
}
