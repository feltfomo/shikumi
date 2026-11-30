{
  description = "Shikumi, a build system and project registry that caches in the Nix store";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    # the runner for the gate's Nix evaluation tests: the `declarations` check runs the declaration
    # layer's tests with it.
    nix-unit = {
      url = "github:nix-community/nix-unit";
      inputs = {
        nixpkgs.follows = "nixpkgs";
        # nix-unit's own formatter and CI matrix inputs; its package uses neither, and an empty
        # follows keeps them out of the lock so the Nix side stays nixpkgs and nix-unit.
        treefmt-nix.follows = "";
        nix-github-actions.follows = "";
      };
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      nix-unit,
    }:
    let
      inherit (nixpkgs) lib;

      # every Linux, and macOS on Apple silicon. the pinned nixpkgs doesn't build for Intel macOS,
      # and Shikumi's Nix side depends on that nixpkgs alone.
      systems = [
        "aarch64-darwin"
        "aarch64-linux"
        "x86_64-linux"
      ];

      # only what Cargo and nextest read, so editing Markdown or Nix doesn't rebuild the Rust
      # checks. the fixture repositories are among it, since the registry crate's tests render
      # findings against their files.
      rustSource = lib.fileset.toSource {
        root = ./.;
        fileset = lib.fileset.unions [
          # the registry's tests hold the page's bounds to the constants.
          ./docs/architecture/context-cache.md
          ./nix/declarations/tests/fixtures
          ./.config/nextest.toml
          ./Cargo.toml
          ./Cargo.lock
          ./crates
          ./bench
          ./tools
        ];
      };

      # the gate's entry builds from its own crate and the log reader it shares with the benchmark
      # harness, so an edit to any other crate leaves it built.
      gateEntry = import ./nix/stubbed.nix {
        inherit lib;
        root = ./.;
        own = [
          "tools/nixlog"
          "tools/gate"
        ];
      };

      # the workspace's dependencies alone, so they build once for each lockfile and not once for
      # each tree: every member is stubbed, and only the manifests and the lock are read.
      dependencySource = import ./nix/stubbed.nix {
        inherit lib;
        root = ./.;
      };

      nixSource = lib.fileset.toSource {
        root = ./.;
        fileset = lib.fileset.fileFilter (file: file.hasExt "nix") ./.;
      };

      # one directory of the tree on its own, so a check rebuilds only when what it reads changes.
      sourceOf =
        directory:
        lib.fileset.toSource {
          root = directory;
          fileset = directory;
        };

      # the declaration layer as `shikumi` ships it, without its tests, so editing a test or a
      # fixture doesn't rebuild the package.
      declarationLayer = lib.fileset.toSource {
        root = ./nix/declarations;
        fileset = lib.fileset.difference ./nix/declarations ./nix/declarations/tests;
      };

      perSystem =
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};

          cargoDeps = pkgs.rustPlatform.importCargoLock { lockFile = ./Cargo.lock; };

          # a static busybox, whose closure is its own store path, for tests that run a program in
          # Shikumi's own sandbox and have to bind everything it needs. tests find it through
          # SHIKUMI_TEST_BUSYBOX, which the shell, the nextest check and the conformance VMs set. the
          # sandbox exists on Linux only, and so does the variable.
          testBusybox = pkgs.pkgsStatic.busybox;
          rustBuilder = import ./nix/rust-builder {
            inherit pkgs;
            lock = builtins.fromTOML (builtins.readFile ./Cargo.lock);
            manifest = ./crates/rust-builder/Cargo.toml;
            source = ./crates/rust-builder/src;
          };

          # what `shikumi build` and the Rust backend's tests build with: each tool linked by the
          # name `TOOLCHAIN_LINKS` and `LLD_LINK` in crates/rust give it, and the references of
          # everything they reach, which a test's store held in memory has to know to bind a
          # unit's closure into the owned sandbox.
          rustToolchain =
            let
              tools =
                (with pkgs; {
                  rustc = rustc.unwrapped;
                  inherit (stdenv) cc;
                  bintools = stdenv.cc.bintools;
                  builder = rustBuilder;
                  curl = curl.bin;
                  tar = gnutar;
                  rust-src = rustPlatform.rustLibSrc;
                  inherit cacert gzip cargo;
                })
                # LLVM's bintools wrapper, whose `ld.lld` sets the dynamic linker as the wrapped `ld`
                # does, so a binary it links runs on the store's glibc. it's the linker on Linux.
                // lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
                  lld = pkgs.llvmPackages.bintools;
                };
            in
            pkgs.runCommand "shikumi-rust-toolchain"
              {
                exportReferencesGraph = [
                  "closure"
                  (pkgs.linkFarm "shikumi-rust-tools" tools)
                ];
              }
              ''
                set -euo pipefail
                shopt -s inherit_errexit
                mkdir $out
                ${lib.concatStrings (lib.mapAttrsToList (name: tool: "ln -s ${tool} $out/${name}\n") tools)}
                cp closure $out/closure
                ${lib.optionalString (tools ? lld) ''
                  bash ${./nix/link-rpath.sh} ${tools.rustc} ${tools.cc} ${tools.lld} ${tools.bintools} \
                    $out/link-rpath
                ''}
              '';

          testEnv = lib.optionalAttrs (lib.hasSuffix "-linux" system) {
            SHIKUMI_TEST_BUSYBOX = "${testBusybox}/bin/busybox";
            SHIKUMI_RUST_TOOLCHAIN = "${rustToolchain}";
          };

          # a build's dependencies, built by `derivation` over the stubbed workspace with the
          # build's own command, flags and environment, its target directory the output: what Cargo
          # reuses when a build over the real workspace starts from it. the dependency-info files
          # name the build's directory, so the output skips fixup and its audit.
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

          # a build that starts from `dependencies`' target directory, and fails if it compiled any
          # of them again. Cargo takes an output as current while nothing it was built from is
          # newer than it, so the times are set in three bands:
          # - the vendored sources, copied in as the build unpacks, carry that moment;
          # - every output of the copy then gets one time, a whole second after it. the store gives
          #   an output's files the same old time, older than those sources, and `cp`'s own times,
          #   in whatever order it takes the files, make a unit look older than its build script;
          # - every file of the real workspace a second later still, or Cargo would take the
          #   stubs' outputs for the members'.
          # a unit Cargo builds rewrites its fingerprint's files, so after the build a fingerprint
          # file newer than the copy's time whose package isn't a member's is a dependency built
          # again.
          fromDependencies = dependencies: {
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
          # becomes the build's environment, for what the command's tests read. `dependencies` is
          # the command that builds its dependencies alone, the same build with no member's code.
          cargoCheck =
            {
              name,
              tools,
              command,
              dependencies,
              env ? { },
            }:
            let
              check =
                command:
                pkgs.stdenv.mkDerivation {
                  inherit name cargoDeps env;
                  src = rustSource;
                  nativeBuildInputs =
                    (with pkgs; [
                      rustPlatform.cargoSetupHook
                      cargo
                      rustc
                    ])
                    ++ tools;
                  buildPhase = ''
                    runHook preBuild
                    ${command}
                    runHook postBuild
                  '';
                  installPhase = "touch $out";
                };
            in
            (check command).overrideAttrs (fromDependencies (dependenciesOf (check dependencies)));

          # every binary in the workspace, from one build: separate packages over the same source
          # and dependencies would each compile the shared dependency graph again.
          binariesBuild = pkgs.rustPlatform.buildRustPackage {
            pname = "shikumi-binaries";
            version = "0.1.0";
            src = rustSource;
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
            ];
            # nextest owns the workspace tests; building them again here would only add time.
            doCheck = false;
          };
          binaries = binariesBuild.overrideAttrs (fromDependencies (dependenciesOf binariesBuild));

          # the same derivation under each binary's name, so `lib.getExe` finds the right one. meta
          # is set by update rather than `overrideAttrs`, which would make a second derivation.
          named =
            mainProgram:
            binaries
            // {
              meta = binaries.meta // {
                inherit mainProgram;
              };
            };
          # the gate's entry, built apart from the binaries above: `nix run .#gate` builds it at the
          # host's own budget, before the gate states its own, so it's two small crates with no
          # crate from outside the repository, and the binaries' compile happens inside the gate at
          # the gate's budget.
          gate = pkgs.rustPlatform.buildRustPackage {
            pname = "gate";
            version = "0.1.0";
            src = gateEntry.source;
            inherit cargoDeps;
            inherit (gateEntry) postPatch;
            cargoBuildFlags = [
              "--package"
              "gate"
            ];
            doCheck = false;
            meta.mainProgram = "gate";
          };
          repoCheck = named "repo-check";
          conformance = named "shikumi-conformance";
          bench = named "shikumi-bench";

          # the CLI with the declaration layer it ships, and the toolchain `shikumi build` builds
          # with unless it's given another. the nixpkgs that layer runs on is the repository's own,
          # pinned in its lock. the wrapper is compiled, so a command doesn't start a shell first.
          shikumi =
            pkgs.runCommand "shikumi"
              {
                nativeBuildInputs = with pkgs; [ makeBinaryWrapper ];
                meta.mainProgram = "shikumi";
                # the program it wraps, for a check that runs it with a layer of its own.
                passthru.unwrapped = named "shikumi";
              }
              ''
                makeWrapper ${lib.getExe (named "shikumi")} $out/bin/shikumi \
                  --set SHIKUMI_NIX ${declarationLayer} \
                  --set-default SHIKUMI_RUST_TOOLCHAIN ${rustToolchain}
              '';

          # the tracked file set is exactly the flake source, so the checks list it from there.
          repoCheckRun =
            { name, subcommand }:
            pkgs.runCommand name { nativeBuildInputs = [ repoCheck ]; } ''
              cd ${self}
              find . -type f -printf '%P\0' | repo-check ${subcommand}
              touch $out
            '';
        in
        {
          # the GC measurement VMs are packages, never checks: each fills a store to millions of
          # paths. like the conformance VMs they need a Linux host with KVM.
          packages = {
            repo-check = repoCheck;
            rust-builder = rustBuilder;
            rust-toolchain = rustToolchain;
            inherit conformance shikumi;
          }
          // lib.optionalAttrs (lib.hasSuffix "-linux" system) (
            import ./nix/measure.nix {
              inherit
                rustToolchain
                testBusybox
                shikumi
                bench
                pkgs
                ;
            }
          );

          devShells.default = pkgs.mkShell {
            env = testEnv;
            packages =
              with pkgs;
              [
                cargo-nextest
                deadnix
                rustfmt
                clippy
                nixfmt
                statix
                cargo
                rustc
                git
              ]
              # perf reads Linux's performance events, which no other kernel has.
              ++ lib.optionals (lib.hasSuffix "-linux" system) [ perf ];
          };

          # the conformance VMs need a Linux host with KVM; darwin evaluates the other checks alone.
          # the system string decides, not `pkgs.stdenv`, so listing the checks forces no package set.
          checks =
            lib.optionalAttrs (lib.hasSuffix "-linux" system) (
              import ./nix/conformance.nix {
                inherit
                  pkgs
                  conformance
                  testBusybox
                  rustToolchain
                  ;
              }
            )
            // import ./nix/declarations-checks.nix {
              inherit pkgs shikumi nixpkgs;
              nixpkgsHash = nixpkgs.narHash;
              nix-unit = nix-unit.packages.${system}.default;
              layer = declarationLayer;
              tests = sourceOf ./nix/declarations;
              fixtures = sourceOf ./nix/declarations/tests/fixtures;
              planted = sourceOf ./nix/declarations/tests/planted;
              worktreeLeak = sourceOf ./nix/declarations/tests/worktree-leak;
              references = sourceOf ./crates/registry/fixtures;
              vocabulary = ./crates/registry/fixtures/vocabulary.json;
              referencePage = ./docs/capabilities/declarations-reference.md;
            }
            // {
              # rustfmt reads sources only, so this check leaves out the vendored dependencies and
              # doesn't rebuild when they change.
              format =
                pkgs.runCommand "format"
                  {
                    nativeBuildInputs = with pkgs; [
                      rustfmt
                      nixfmt
                      cargo
                    ];
                  }
                  ''
                    cd ${rustSource}
                    cargo fmt --all --check
                    find ${nixSource} -name '*.nix' -exec nixfmt --check {} +
                    touch $out
                  '';
              nix-lint =
                pkgs.runCommand "nix-lint"
                  {
                    nativeBuildInputs = with pkgs; [
                      deadnix
                      statix
                    ];
                  }
                  ''
                    statix check ${nixSource}
                    deadnix --fail ${nixSource}
                    touch $out
                  '';
              clippy = cargoCheck {
                name = "clippy";
                tools = [ pkgs.clippy ];
                command = "cargo clippy --offline --workspace --all-targets -- --deny warnings";
                dependencies = "cargo clippy --offline --workspace --all-targets";
              };
              nextest = cargoCheck {
                name = "nextest";
                # the Rust backend's sources are what Git tracks, which its tests make repositories
                # to show.
                tools = [
                  pkgs.cargo-nextest
                  pkgs.git
                  repoCheck
                ];
                # the tests get cache, state and config directories of their own, and fail the
                # check, named, by writing in the source tree or the memory filesystem: what's
                # writable here that isn't theirs. watching the run the check already makes costs
                # the walks, where a check of its own would build every test again.
                command = ''
                  repo-check writes --scratch "$NIX_BUILD_TOP/scratch-home" \
                    --watch "$PWD" --watch /dev/shm --skip "$PWD/target" \
                    -- cargo nextest run --offline --workspace --no-tests fail
                '';
                # the build nextest runs before its tests, with no tests to run over the stubs.
                dependencies = "cargo test --offline --workspace --no-run";
                env = testEnv;
              };
              links = repoCheckRun {
                name = "links";
                subcommand = "links";
              };
              private-names = repoCheckRun {
                name = "private-names";
                subcommand = "names";
              };
              docs-history = repoCheckRun {
                name = "docs-history";
                subcommand = "history";
              };
              docs-length = repoCheckRun {
                name = "docs-length";
                subcommand = "length";
              };
              lint-attributes = repoCheckRun {
                name = "lint-attributes";
                subcommand = "attributes";
              };
              lint-pipes = repoCheckRun {
                name = "lint-pipes";
                subcommand = "pipes";
              };
              lint-errexit = repoCheckRun {
                name = "lint-errexit";
                subcommand = "errexit";
              };
              lint-removal = repoCheckRun {
                name = "lint-removal";
                subcommand = "removal";
              };
              lint-spawns = repoCheckRun {
                name = "lint-spawns";
                subcommand = "spawns";
              };
              lint-blocking = repoCheckRun {
                name = "lint-blocking";
                subcommand = "blocking";
              };
              lint-manifests = repoCheckRun {
                name = "lint-manifests";
                subcommand = "manifests";
              };
              # the toolchain as the bench builds it: the builder is compiled here by rustc alone,
              # not by Cargo, so a builder Cargo builds can still fail here.
              rust-toolchain = rustToolchain;
              # the dependency builds' source is the manifests and the lock alone. its cases copy
              # fixture workspaces into a store, so nix-unit gets one of its own.
              dependency-source =
                pkgs.runCommand "dependency-source" { nativeBuildInputs = [ nix-unit.packages.${system}.default ]; }
                  ''
                    export XDG_CACHE_HOME="$TMPDIR/cache"
                    nix-unit --eval-store "$TMPDIR/store" --option store "$TMPDIR/store" \
                      ${sourceOf ./nix/stubbed-tests}/tests.nix --argstr nixpkgs ${nixpkgs} \
                      --argstr system ${system} --argstr stubbed ${./nix/stubbed.nix}
                    touch $out
                  '';
              # the builder's identity follows libc's entry in the lock and nothing else in it. the
              # cases instantiate edited builders, so nix-unit gets a store of its own.
              rust-builder-lock =
                pkgs.runCommand "rust-builder-lock" { nativeBuildInputs = [ nix-unit.packages.${system}.default ]; }
                  ''
                    export XDG_CACHE_HOME="$TMPDIR/cache"
                    nix-unit --eval-store "$TMPDIR/store" --option store "$TMPDIR/store" \
                      ${sourceOf ./nix/rust-builder}/tests.nix --argstr nixpkgs ${nixpkgs} \
                      --argstr system ${system} --argstr lock ${./Cargo.lock} \
                      --argstr manifest ${./crates/rust-builder/Cargo.toml} \
                      --argstr source ${./crates/rust-builder/src}
                    touch $out
                  '';
            };

          apps.gate = {
            type = "app";
            program = lib.getExe gate;
            meta.description = "Every check in `checks`, with build slots and cores sized from the machine";
          };

          formatter = pkgs.nixfmt;
        };

      bySystem = lib.genAttrs systems perSystem;
      outputOf = name: lib.mapAttrs (_: outputs: outputs.${name}) bySystem;
    in
    {
      packages = outputOf "packages";
      devShells = outputOf "devShells";
      checks = outputOf "checks";
      apps = outputOf "apps";
      formatter = outputOf "formatter";
    };
}
