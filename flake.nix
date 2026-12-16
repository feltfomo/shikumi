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
          # the bench's tests hold each report's named sections to these pages' headings.
          ./docs/bench/readings.md
          ./docs/bench/bar.md
          # the bench's tests hold the versions these pages name to the contracts' schemas.
          ./docs/bench/README.md
          ./docs/bench/fixtures.md
          ./docs/bench/measurements.md
          ./nix/declarations/tests/fixtures
          ./.config/nextest.toml
          ./.cargo/config.toml
          ./Cargo.toml
          ./Cargo.lock
          ./crates
          ./bench
          ./tools
        ];
      };

      # the gate's entry builds from its own crate, the log reader it shares with the benchmark
      # harness and the crate every thread is started through, with every workspace crate those
      # depend on, so an edit to any other crate leaves it built.
      gateEntry = import ./nix/stubbed.nix {
        inherit lib;
        root = ./.;
        own = [
          "crates/parallel"
          "tools/nixlog"
          "tools/gate"
        ];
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

          # every Rust release Shikumi builds with, the default first, which `shikumi build` builds
          # with unless it's given another: the pinned nixpkgs' own, and each later one from
          # rust-lang's release, which that nixpkgs doesn't carry.
          rustReleases = [
            {
              version = "1.99";
              release = {
                rustc = pkgs.rustc.unwrapped;
                inherit (pkgs) cargo;
                inherit (pkgs.rustPlatform) rustLibSrc;
              };
            }
            {
              version = "1.100";
              release = import ./nix/rust-release.nix {
                inherit pkgs;
                version = "1.100.0";
                targets = {
                  x86_64-unknown-linux-gnu = "5fb0a7fff979867975f375e23687d265254ffc4129325351bb611c209519cd0b";
                  aarch64-unknown-linux-gnu = "95dabd6b3a6c7114646e067a36f512cbbf03eb09bec8b0dbef454aa2c721c364";
                  aarch64-apple-darwin = "bff12b7c3f257e2b0ed6f3f22b6345ef8462762680b26b5ae0cd8e1ed4c1c135";
                };
                source = "f37ba90547b1075da3a0953742cab9f9e33b5c08bce747bb0ff8382537b2fa8c";
              };
            }
          ];

          # a toolchain directory for each release, by its version.
          rustToolchains = lib.listToAttrs (
            map (
              { version, release }:
              lib.nameValuePair version (toolchainWith {
                name = "shikumi-rust-toolchain-${version}";
                inherit release;
              })
            ) rustReleases
          );

          # each release's toolchain as a package, `rust-toolchain-<version>` with every `.` as `_`,
          # beside `rust-toolchain`, the default's: the bench measures with any of them.
          rustToolchainPackages = lib.mapAttrs' (
            version: lib.nameValuePair "rust-toolchain-${lib.replaceStrings [ "." ] [ "_" ] version}"
          ) rustToolchains;

          rustDefault = (lib.head rustReleases).version;
          rustToolchain = rustToolchains.${rustDefault};

          # every toolchain, in the releases' order: the conformance checks build with each.
          supportedToolchains = map ({ version, ... }: rustToolchains.${version}) rustReleases;

          # the toolchain the bench's per-unit comparison gives both tools: the one above with its
          # rustc's `bin/rustc` the bench's timer, copied, since it runs the `rustc.real` beside
          # where it runs from, and everything else the real rustc's own.
          comparisonToolchain =
            let
              real = (lib.head rustReleases).release;
            in
            toolchainWith {
              name = "shikumi-comparison-toolchain";
              release = real // {
                rustc = pkgs.runCommand "rustc-timed" { } ''
                  set -euo pipefail
                  shopt -s inherit_errexit
                  mkdir -p $out/bin
                  for entry in ${real.rustc}/*; do
                    if [ "$(basename "$entry")" != bin ]; then
                      ln -s "$entry" "$out/"
                    fi
                  done
                  for program in ${real.rustc}/bin/*; do
                    ln -s "$program" "$out/bin/"
                  done
                  rm "$out/bin/rustc"
                  ln -s ${real.rustc}/bin/rustc "$out/bin/rustc.real"
                  cp ${bench}/bin/rustc-timer "$out/bin/rustc"
                '';
              };
            };

          # a toolchain around a release's `rustc`, `cargo` and `rustLibSrc`: each tool linked by
          # the name `TOOLCHAIN_LINKS` and `LLD_LINK` in crates/rust give it, and the references of
          # everything they reach, which a test's store held in memory has to know to bind a unit's
          # closure into the owned sandbox.
          toolchainWith =
            { name, release }:
            let
              tools =
                (with pkgs; {
                  inherit (release) rustc cargo;
                  inherit (stdenv) cc;
                  bintools = stdenv.cc.bintools;
                  builder = rustBuilder;
                  curl = curl.bin;
                  tar = gnutar;
                  rust-src = release.rustLibSrc;
                  inherit cacert gzip;
                })
                # LLVM's bintools wrapper, whose `ld.lld` sets the dynamic linker as the wrapped `ld`
                # does, so a binary it links runs on the store's glibc. it's the linker on Linux.
                // lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
                  lld = pkgs.llvmPackages.bintools;
                };
            in
            pkgs.runCommand name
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
                    $out/link-rpath $out/link-args
                ''}
              '';

          testEnv = lib.optionalAttrs (lib.hasSuffix "-linux" system) {
            SHIKUMI_TEST_BUSYBOX = "${testBusybox}/bin/busybox";
            SHIKUMI_RUST_TOOLCHAIN = "${rustToolchain}";
          };

          # the binaries, clippy and nextest, each started from a build of its dependencies alone.
          inherit
            (import ./nix/dependency-builds.nix {
              inherit pkgs lib testEnv;
              besideToolchains = lib.tail supportedToolchains;
              stubbed = ./nix/stubbed.nix;
              root = ./.;
              source = rustSource;
            })
            cargoDeps
            named
            startedFromDependencies
            ;

          # the gate's entry, built apart from the binaries above: `nix run .#gate` builds it at the
          # host's own budget, before the gate states its own, so it's its own crate, the log reader
          # and shikumi-parallel with what they depend on, and the binaries' compile happens inside
          # the gate at the gate's budget.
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
            comparison-toolchain = comparisonToolchain;
            inherit conformance shikumi;
          }
          // rustToolchainPackages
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
                rust-analyzer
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
                  supportedToolchains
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
              inherit (startedFromDependencies) clippy nextest;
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
              lint-test-modules = repoCheckRun {
                name = "lint-test-modules";
                subcommand = "test-modules";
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
              lint-sleeps = repoCheckRun {
                name = "lint-sleeps";
                subcommand = "sleeps";
              };
              lint-threads = repoCheckRun {
                name = "lint-threads";
                subcommand = "threads";
              };
              lint-machine = repoCheckRun {
                name = "lint-machine";
                subcommand = "machine";
              };
              lint-manifests = repoCheckRun {
                name = "lint-manifests";
                subcommand = "manifests";
              };
              # the toolchain as the bench builds it: the builder is compiled here by rustc alone,
              # not by Cargo, so a builder Cargo builds can still fail here.
              rust-toolchain = rustToolchain;
              # the dependency builds' source is the manifests and the lock alone, and nothing their
              # consumers are given that's built from the workspace reaches them. its cases copy
              # fixture workspaces into a store, so nix-unit gets one of its own.
              dependency-source =
                pkgs.runCommand "dependency-source" { nativeBuildInputs = [ nix-unit.packages.${system}.default ]; }
                  ''
                    export XDG_CACHE_HOME="$TMPDIR/cache"
                    nix-unit --eval-store "$TMPDIR/store" --option store "$TMPDIR/store" \
                      ${sourceOf ./nix/stubbed-tests}/tests.nix --argstr nixpkgs ${nixpkgs} \
                      --argstr system ${system} --argstr stubbed ${./nix/stubbed.nix} \
                      --argstr builds ${./nix/dependency-builds.nix}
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

          # what the gate keeps after a green run, as `.#gate-dependencies` names it.
          legacyPackages.gate-dependencies = lib.mapAttrs (
            _: started: started.dependencies
          ) startedFromDependencies;

          formatter = pkgs.nixfmt;
        };

      bySystem = lib.genAttrs systems perSystem;
      outputOf = name: lib.mapAttrs (_: outputs: outputs.${name}) bySystem;
    in
    {
      packages = outputOf "packages";
      devShells = outputOf "devShells";
      checks = outputOf "checks";
      legacyPackages = outputOf "legacyPackages";
      apps = outputOf "apps";
      formatter = outputOf "formatter";
    };
}
