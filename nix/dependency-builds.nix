# the builds that start from a dependency build: the binaries, clippy and nextest, each beside the
# build of its dependencies alone over the stubbed workspace, built once for each lockfile and not
# once for each tree. `root` is the workspace, read for its manifests and its lock, and `source` is
# what its own builds compile. the `dependency-source` check calls this with fixture workspaces.
{
  pkgs,
  lib,
  # nix/stubbed.nix.
  stubbed,
  root,
  source,
  # the tests' environment, which names programs built from the workspace.
  testEnv,
  # the toolchains beside the one the tests' environment names: the tests of the Rust backend and
  # of every crate that depends on it run again with each.
  besideToolchains ? [ ],
}:
let
  cargoDeps = pkgs.rustPlatform.importCargoLock { lockFile = root + "/Cargo.lock"; };

  # the workspace's dependencies alone, so they build once for each lockfile and not once for
  # each tree: every member is stubbed, and only the manifests and the lock are read.
  dependencySource = import stubbed { inherit lib root; };

  # a build's dependencies, built by `derivation` over the stubbed workspace with the build's own
  # command, flags and environment. its target directory is the output, which Cargo reuses when a
  # build over the real workspace starts from it. the dependency-info files name the build's
  # directory, so the output skips fixup and its audit.
  dependenciesOf =
    derivation:
    derivation.overrideAttrs (
      previous:
      # a package Nix names by `pname` and `version`, as buildRustPackage's are, is renamed
      # through its `pname`.
      (
        if previous ? pname then
          { pname = "${previous.pname}-dependencies"; }
        else
          { name = "${previous.name}-dependencies"; }
      )
      // {
        src = dependencySource.source;
        inherit (dependencySource) postPatch;
        dontFixup = true;
        installPhase = ''
          mkdir $out
          cp -r target $out/target
        '';
      }
    );

  # a build that starts from `dependencies`' target directory, and fails if it compiled any of
  # them again. Cargo 1.99.0 and 1.100.0 take an output as current while nothing it was built from
  # is newer than it, so the times are set in three bands.
  # - the vendored sources, copied in as the build unpacks, carry that moment.
  # - every output of the copy then gets one time, a whole second after it. the store gives an
  #   output's files the same old time, older than those sources. `cp`'s own times, in whatever
  #   order it takes the files, make a unit look older than its build script.
  # - every file of the real workspace gets a second later still, or Cargo would take the stubs'
  #   outputs for the members'.
  # a unit Cargo builds rewrites its fingerprint's files, so after the build a fingerprint file
  # newer than the copy's time whose package isn't a member's is a dependency built again. the
  # dependency build rides along as `dependencies`, which the gate keeps.
  fromDependencies = dependencies: previous: {
    passthru = (previous.passthru or { }) // {
      inherit dependencies;
    };
    preBuild = ''
      cp -r --preserve=mode ${dependencies}/target target
      chmod -R u+w target
      copied=$(( $(date +%s) + 1 ))
      find target -exec touch -h -d "@$copied" {} +
      find . -path ./target -prune -o -type f -exec touch -d "@$(( copied + 1 ))" {} +
    '';
    postBuild = ''
      rebuilt=$(find target -maxdepth 5 -path '*/.fingerprint/*' -type f -newermt "@$copied" \
        -printf '%h\n' | sed 's|.*/||; s/-[0-9a-f]*$//' | sort -u \
        | grep -vxF ${
          lib.concatMapStringsSep " " (name: "-e ${lib.escapeShellArg name}") dependencySource.packages
        } || true)
      if [ -n "$rebuilt" ]; then
        echo "built again from its dependency build:" $rebuilt >&2
        exit 1
      fi
    '';
  };

  # runs Cargo over the workspace with the vendored dependencies and records success. `env`
  # becomes the build's environment, for what the command's tests read. `dependencies` is the
  # command that builds its dependencies alone, the same build with no member's code, with
  # `dependencyTools` and no `env`. a tool or a variable built from the workspace, such as
  # repo-check or the toolchain, would move the dependency build with every edit.
  cargoCheck =
    {
      name,
      tools,
      command,
      dependencies ? null,
      dependencyTools ? [ ],
      env ? { },
      # shell both builds run before Cargo, so the dependency build compiles under the flags the
      # check's own build does, or the check builds every dependency again.
      setup ? "",
      # another check's dependency build to start from, in place of one of its own from
      # `dependencies`, when the two compile the dependencies alike.
      from ? null,
      # what the build keeps.
      install ? "touch $out",
    }:
    let
      check =
        {
          command,
          tools,
          env,
        }:
        pkgs.stdenv.mkDerivation {
          inherit name cargoDeps env;
          src = source;
          nativeBuildInputs =
            (with pkgs; [
              rustPlatform.cargoSetupHook
              cargo
              rustc
            ])
            ++ tools;
          buildPhase = ''
            ${setup}
            runHook preBuild
            ${command}
            runHook postBuild
          '';
          installPhase = install;
        };
    in
    (check { inherit command tools env; }).overrideAttrs (
      fromDependencies (
        if from != null then
          from
        else
          dependenciesOf (check {
            command = dependencies;
            tools = dependencyTools;
            env = { };
          })
      )
    );

  # nixpkgs' cargo setup hook (f9a75f41, pkgs/build-support/rust/hooks/cargo-setup-hook.sh
  # and default.nix) appends to $NIX_BUILD_TOP/.cargo/config.toml, above every test's
  # temporary workspace, its vendoring `[source]` tables and a `[target."<host>"]` table
  # naming a linker and rustflags. Shikumi refuses rustflags from a config outside a
  # workspace's repository, so the tests run without the target tables, as on a machine
  # without that config, and keep the vendoring.
  withoutTargetTables = ''
    config="$NIX_BUILD_TOP/.cargo/config.toml"
    awk '/^[[:space:]]*\[/ { skip = /^[[:space:]]*\[target[.]/ } !skip' "$config" > "$config.kept"
    mv "$config.kept" "$config"
    if grep -F rustflags "$config"; then
      echo "the cargo setup hook's rustflags are still in $config" >&2
      exit 1
    fi
  '';

  # every binary in the workspace, from one build: separate packages over the same source and
  # dependencies would each compile the shared dependency graph again.
  binariesBuild = pkgs.rustPlatform.buildRustPackage {
    pname = "shikumi-binaries";
    version = "0.1.0";
    src = source;
    inherit cargoDeps;
    cargoBuildFlags = [
      "--package"
      "repo-check"
      "--package"
      "shikumi-conformance"
      "--package"
      "shikumi-bench"
      "--package"
      "shikumi"
      "--package"
      "shikumi-platforms"
    ];
    # nextest owns the workspace tests. building them again here would only add time.
    doCheck = false;
  };
  binaries = binariesBuild.overrideAttrs (fromDependencies (dependenciesOf binariesBuild));

  # the same derivation under each binary's name, so `lib.getExe` finds the right one. meta is set
  # by update rather than `overrideAttrs`, which would make a second derivation.
  named =
    mainProgram:
    binaries
    // {
      meta = binaries.meta // {
        inherit mainProgram;
      };
    };
in
{
  inherit cargoDeps named;

  # every build that starts from a dependency build, by name: the checks take theirs from here,
  # and the gate keeps each one's `dependencies` between runs.
  startedFromDependencies =
    let
      started = {
        shikumi-binaries = binaries;
        clippy = cargoCheck {
          name = "clippy";
          tools = [ pkgs.clippy ];
          command = "cargo clippy --offline --workspace --all-targets -- --deny warnings";
          dependencies = "cargo clippy --offline --workspace --all-targets";
          dependencyTools = [ pkgs.clippy ];
        };
        nextest = cargoCheck {
          name = "nextest";
          # the Rust backend's sources are what Git tracks, which its tests make repositories to
          # show.
          tools = [
            (named "repo-check")
            pkgs.cargo-nextest
            pkgs.git
          ];
          # the tests get cache, state and config directories of their own. a test fails the check,
          # named, by writing in the source tree or the memory filesystem, which are what's
          # writable here that isn't theirs. watching the run the check already makes costs the
          # walks, where a check of its own would build every test again.
          command = ''
            repo-check writes --scratch "$NIX_BUILD_TOP/scratch-home" \
              --watch "$PWD" --watch /dev/shm --skip "$PWD/target" \
              -- cargo nextest run --offline --workspace --no-tests fail
          ''
          + lib.concatMapStrings (toolchain: ''
            SHIKUMI_RUST_TOOLCHAIN=${toolchain} repo-check writes \
              --scratch "$NIX_BUILD_TOP/scratch-home-${toolchain.name}" \
              --watch "$PWD" --watch /dev/shm --skip "$PWD/target" \
              -- cargo nextest run --offline --workspace --no-tests fail -E 'rdeps(shikumi-rust)'
          '') besideToolchains;
          # the build nextest runs before its tests, with no tests to run over the stubs.
          dependencies = "cargo test --offline --workspace --no-run";
          setup = withoutTargetTables;
          env = testEnv;
        };
      };
    in
    started
    // {
      # the owned sandbox's test binaries, kept for the platform matrix to run in each VM's store.
      # they start from nextest's dependency build, which compiles the dependencies as this does,
      # so the gate keeps no build of its own for them.
      sandbox-tests = cargoCheck {
        name = "sandbox-tests";
        tools = [ pkgs.jq ];
        command = ''
          cargo test --offline --workspace --no-run --message-format json-render-diagnostics \
            > "$NIX_BUILD_TOP/tests.json"
        '';
        from = started.nextest.dependencies;
        setup = withoutTargetTables;
        install = ''
          mkdir -p $out/bin
          jq -r 'select(.reason == "compiler-artifact" and .profile.test
            and (.package_id | test("crates/sandbox#"))) | "\(.target.name) \(.executable)"' \
            "$NIX_BUILD_TOP/tests.json" > "$NIX_BUILD_TOP/sandbox-tests"
          # each by its target's name, which doesn't change with the build as the file's does.
          while read -r target executable; do
            cp "$executable" "$out/bin/$target"
          done < "$NIX_BUILD_TOP/sandbox-tests"
        '';
      };
    };
}
