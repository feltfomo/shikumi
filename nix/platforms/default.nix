# the platform matrix: each machine of ./machines.nix as a Nix build that boots its image in QEMU,
# installs Nix by its route, and runs Shikumi's checks inside it as a user the daemon doesn't trust.
# it's a flake output outside `checks`, and `shikumi-platform run` builds its machines one at a
# time.
{
  pkgs,
  # the `shikumi-platform` binary, which drives the VM, runs the checks and judges them.
  tool,
  shikumi,
  bench,
  # the cargo of the toolchain `shikumi` builds with, which writes the no-op fixture's lock.
  cargo,
  # nix/conformance.nix: the harness's `run` for an implementation, given what `--expect` takes,
  # what it needs `rooted` in the store it collects, and the `clientOptions` and `daemonCores` its
  # expectations rest on.
  conformance,
  busybox,
  # the no-build registry checks' inputs, as the `registry-no-builds-*` checks take them.
  registry,
  # the sandbox's escape test binaries, each with the filter that picks its escape tests, and
  # `fault = true` on those the planted fault runs.
  sandboxTests ? [ ],
  # the checks a machine's run runs, and those it plants a fault in, one boot each, by name. null
  # is every check, which `shikumi-platform` knows. fewer make a machine's run cheaper when a
  # question needs only some, and an empty list runs none, which leaves the facts alone.
  checks ? null,
  faults ? null,
}:
let
  inherit (pkgs) lib;

  machines = import ./machines.nix {
    inherit pkgs;
    unit = ./shikumi-job.service;
  };

  # what every check needs on PATH beside the route's own Nix, which a login gives the user.
  tools = pkgs.buildEnv {
    name = "shikumi-platform-tools";
    paths = with pkgs; [
      util-linux
      diffutils
      coreutils
      findutils
      gnugrep
      gnused
      git
      jq
    ];
  };

  registryRun = pkgs.writeShellScript "registry-run" ''
    set -euo pipefail
    shopt -s inherit_errexit
    TMPDIR=$(mktemp -d)
    export TMPDIR
    PATH=${shikumi}/bin:$PATH
    exec bash ${../declarations-no-builds.sh} ${registry.layer} ${registry.nixpkgs} \
      ${registry.fixtures} ${registry.planted} "''${2:-${registry.references}}" \
      ${registry.repository} ${registry.nixpkgsHash} ${registry.unwrapped} "$1"
  '';

  # every route's harness run, by what it expects.
  harnesses = lib.genAttrs (lib.unique (
    lib.mapAttrsToList (_: machine: machine.route.expect) machines
  )) conformance.run;

  # an ext4 image of the directory `dir`, which `prepare` may make first, with room for ext4's own
  # blocks: a quarter more than the files' bytes, and `slackMiB` for a block per small file.
  ext4Image =
    {
      name,
      label,
      slackMiB,
      dir,
      prepare ? "",
    }:
    pkgs.runCommand name { nativeBuildInputs = [ pkgs.e2fsprogs ]; } ''
      set -euo pipefail
      shopt -s inherit_errexit
      ${prepare}
      bytes=$(du -sb ${dir} | cut -f1)
      truncate -s $(( bytes + bytes / 4 + (${toString slackMiB} << 20) )) $out
      mke2fs -q -F -t ext4 -L ${label} -d ${dir} $out
    '';

  # what a machine's store has to hold, rooted, before its checks run.
  rootsOf =
    machine:
    [
      tool
      shikumi
      bench
      tools
      busybox
      registryRun
      registry.references
      harnesses.${machine.route.expect}
    ]
    ++ conformance.rooted
    # the store path each test binary is in.
    ++ map ({ binary, ... }: builtins.dirOf (builtins.dirOf binary)) sandboxTests;

  # every machine's paths as one binary cache, on an ext4 image a VM mounts read-only. it holds no
  # compression, since the VM reads it once and the host's disk holds it for the matrix's run.
  cache =
    let
      binaryCache = pkgs.mkBinaryCache {
        compression = "none";
        rootPaths = lib.unique (lib.concatMap rootsOf (lib.attrValues machines));
      };
    in
    ext4Image {
      name = "shikumi-platform-cache.img";
      label = "shikumi-cache";
      slackMiB = 64;
      dir = binaryCache;
    };

  filesOf =
    name: machine:
    let
      env = pkgs.writeText "machine.env" ''
        ROUTE=${machine.route.name}
        LAYOUT=${machine.layout}
        TOOL=${tool}/bin/shikumi-platform
        ROOTS=/run/shikumi/payload/roots
        DAEMON_CORES=${toString conformance.daemonCores}
        MAX_SILENT_TIME=${toString conformance.clientOptions.max-silent-time}
        SUBSTITUTE=${lib.boolToString conformance.clientOptions.substitute}
      '';
      roots = pkgs.writeText "roots" (lib.concatMapStrings (path: "${path}\n") (rootsOf machine));
      arguments = pkgs.writeText "guest-args" (
        lib.concatStringsSep "\n" (
          [
            "--tools=${tools}"
            "--conformance=${harnesses.${machine.route.expect}}"
            "--registry=${registryRun}"
            "--references=${registry.references}"
            "--busybox=${busybox}/bin/busybox"
            "--shikumi=${shikumi}/bin/shikumi"
            "--bench=${bench}/bin/shikumi-bench"
            "--cargo=${cargo}"
            "--tool=${tool}/bin/shikumi-platform"
          ]
          ++ map ({ binary, filter, ... }: "--sandbox-test=${binary}=${filter}") sandboxTests
          ++ map ({ binary, filter, ... }: "--sandbox-fault-test=${binary}=${filter}") (
            lib.filter (
              {
                fault ? false,
                ...
              }:
              fault
            ) sandboxTests
          )
        )
        + "\n"
      );
      # the route's files, copied rather than linked, since the image has to hold their bytes.
      copies = lib.concatStrings (
        lib.mapAttrsToList (at: file: ''
          mkdir -p "$(dirname "files/${at}")"
          cp -rL --no-preserve=mode ${file} "files/${at}"
        '') machine.route.files
      );
    in
    ext4Image {
      name = "shikumi-platform-${name}-files.img";
      label = "shikumi-files";
      slackMiB = 16;
      dir = "files";
      prepare = ''
        mkdir files
        cp ${./guest.sh} files/guest.sh
        cp ${env} files/machine.env
        cp ${roots} files/roots
        cp ${arguments} files/guest-args
        cp ${pkgs.writeText "route.sh" machine.route.install} files/route.sh
        ${copies}
        # the installers run from here, and everything is read by whoever runs.
        chmod -R a+rx files
      '';
    };

  # `--every-check` for null, or a `--check` for each one named, and likewise for faults.
  chosen =
    flag: names:
    if names == null then
      "--every-${flag}"
    else
      lib.concatMapStringsSep " " (name: "--${flag} ${name}") names;

  # a machine's whole run: its install, its run of every check and a boot per planted fault, each
  # from its own overlay of the installed disk. the result is the run's report and every boot's
  # output.
  runOf =
    name: machine:
    pkgs.runCommand "platform-${name}"
      {
        # QEMU runs each machine under KVM, so the host is Linux with KVM.
        requiredSystemFeatures = [ "kvm" ];
        nativeBuildInputs = with pkgs; [
          qemu_kvm
          xorriso
          gnutar
          tool
        ];
      }
      ''
        shikumi-platform vm --machine ${name} \
          --distribution ${lib.escapeShellArg machine.distribution.name} \
          --route ${machine.route.name} --image ${machine.distribution.image} \
          --bootstrap ${machine.distribution.bootstrap} \
          --files ${filesOf name machine} --cache ${cache} --unit ${./shikumi-job.service} \
          --disk-gib ${toString machine.budget.diskGib} --memory-mib 8192 \
          ${lib.optionalString (machine.layout == "separate") "--separate-gib 30"} \
          --cores "$NIX_BUILD_CORES" \
          ${chosen "check" checks} ${chosen "fault" faults} \
          --out $out
      '';
  # each machine's run, kept whatever it found, which `shikumi-platform run` builds and judges.
  results = lib.mapAttrs runOf machines;
in
{
  inherit results;
  # each machine's verdict on its run, so a build of one machine alone fails when the machine does,
  # while its run's result stays in the store as `results.<name>`.
  machines = lib.mapAttrs (
    name: result:
    pkgs.runCommand "platform-${name}-verdict" { nativeBuildInputs = [ tool ]; } ''
      shikumi-platform judge ${result}/result.json
      ln -s ${result} $out
    ''
  ) results;
  shared = cache;
}
