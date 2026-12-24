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
        # nix-unit's own formatter and CI matrix inputs. its package uses neither, and an empty
        # follows keeps them out of the lock, so the Nix side stays nixpkgs and nix-unit.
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

      systems = [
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
          # the state's tests hold the page's table of locks to `Name`.
          ./docs/architecture/contracts.md
          # the state's tests hold the page's table of origins to `Origin`.
          ./docs/architecture/provenance.md
          # the engine's tests hold the page's list of writes beside a compiler to `Excepted`.
          ./docs/architecture/execution.md
          # the Rust backend's tests hold the page's table of selections to `Selection`.
          ./docs/capabilities/rust-backend.md
          # the platform matrix's tests hold the page's tables of names to the result's sets.
          ./docs/capabilities/testing.md
          # the bench's tests hold each report's named sections to these pages' headings.
          ./docs/bench/readings.md
          ./docs/bench/bar.md
          # the bench's tests hold the versions these pages name to the contracts' schemas.
          ./docs/bench/README.md
          ./docs/bench/fixtures.md
          ./docs/bench/measurements.md
          ./nix/declarations/tests/fixtures
          # the registry's tests hold the requests this file answers to `Request`.
          ./nix/declarations/produce.nix
          ./.config/nextest.toml
          ./.cargo/config.toml
          ./Cargo.toml
          ./Cargo.lock
          ./crates
          ./bench
          ./tools
        ];
      };

      # the gate's entry builds from three crates and every workspace crate they depend on, so an
      # edit to any other crate leaves it built. they're its own crate, the log reader it shares
      # with the benchmark harness, and the crate every thread is started through.
      gateEntry = import ./nix/stubbed.nix {
        inherit lib;
        root = ./.;
        own = [
          "crates/parallel"
          "crates/nixlog"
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
          # SHIKUMI_TEST_BUSYBOX, which the shell, the nextest check and the conformance VMs set.
          testBusybox = pkgs.pkgsStatic.busybox;
          cargoWorkspace = builtins.fromTOML (builtins.readFile ./Cargo.toml);
          # the workspace crates the builder's manifest names, each whole, for the lock check to
          # build edited builders from.
          builderCrates = lib.fileset.toSource {
            root = ./.;
            fileset = lib.fileset.unions rustBuilder.crates;
          };
          rustBuilder = import ./nix/rust-builder {
            inherit pkgs;
            lock = builtins.fromTOML (builtins.readFile ./Cargo.lock);
            manifest = ./crates/rust-builder/Cargo.toml;
            source = ./crates/rust-builder/src;
            workspace = cargoWorkspace;
            root = ./.;
          };

          # the program every derivation starts with, whatever its backend.
          witness = import ./nix/witness {
            inherit pkgs;
            root = ./.;
          };

          # every Rust release Shikumi builds with. the first is the default, which `shikumi build`
          # builds with unless it's given another, and it's the pinned nixpkgs' own. each later one
          # is rust-lang's release, which that nixpkgs doesn't carry.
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

          # the toolchain the bench's per-unit comparison gives both tools. it's the default with
          # its rustc's `bin/rustc` replaced by the bench's timer, copied rather than linked, since
          # the timer runs the `rustc.real` beside where it runs from. everything else is the real
          # rustc's own.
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

          # a toolchain around a release's `rustc`, `cargo` and `rustLibSrc`. each tool is linked by
          # the name `TOOLCHAIN_LINKS` and `LLD_LINK` in crates/rust give it. `closure` holds the
          # references of everything they reach, which a test's store held in memory has to know to
          # bind a unit's closure into the owned sandbox.
          toolchainWith =
            { name, release }:
            let
              tools = with pkgs; {
                inherit (release) rustc cargo;
                inherit (stdenv) cc;
                bintools = stdenv.cc.bintools;
                builder = rustBuilder;
                inherit witness;
                curl = curl.bin;
                tar = gnutar;
                rust-src = release.rustLibSrc;
                inherit cacert gzip;
                # LLVM's bintools wrapper, whose `ld.lld` sets the dynamic linker as the wrapped
                # `ld` does, so a binary it links runs on the store's glibc.
                lld = llvmPackages.bintools;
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
                bash ${./nix/link-rpath.sh} ${tools.rustc} ${tools.cc} ${tools.lld} ${tools.bintools} \
                  $out/link-rpath $out/link-args
              '';

          testEnv = {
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

          # the gate's entry, built apart from the binaries above. `nix run .#gate` builds it at the
          # host's own budget, before the gate states its own. so it's only the crates
          # `gateEntry` names, and the binaries compile inside the gate at the gate's budget.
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
          conformanceChecks = import ./nix/conformance.nix {
            inherit
              pkgs
              conformance
              testBusybox
              supportedToolchains
              ;
          };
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

          # every check `repo-check` runs, by its name, with the subcommand it runs. the root
          # AGENTS.md names each subcommand, and `checks-list` holds it to this table.
          repoChecks = {
            links = "links";
            private-names = "names";
            docs-history = "history";
            docs-length = "length";
            lint-attributes = "attributes";
            lint-test-modules = "test-modules";
            lint-pipes = "pipes";
            lint-errexit = "errexit";
            lint-removal = "removal";
            lint-spawns = "spawns";
            lint-blocking = "blocking";
            lint-sleeps = "sleeps";
            lint-threads = "threads";
            lint-machine = "machine";
            lint-manifests = "manifests";
            width = "width";
            lint-comments = "comments";
            lint-closed-sets = "closed-sets";
            lint-errors = "errors";
          };
          # the tracked file set is exactly the flake source, so a check lists it from there.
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
            inherit witness;
            rust-toolchain = rustToolchain;
            comparison-toolchain = comparisonToolchain;
            inherit conformance shikumi;
          }
          // rustToolchainPackages
          // import ./nix/measure.nix {
            inherit
              rustToolchain
              testBusybox
              shikumi
              bench
              pkgs
              ;
          };

          devShells.default = pkgs.mkShell {
            env = testEnv;
            packages = with pkgs; [
              cargo-nextest
              rust-analyzer
              deadnix
              rustfmt
              clippy
              nixfmt
              statix
              cargo
              rustc
              perf
              git
            ];
          };

          checks =
            conformanceChecks.checks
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
              referencePage = ./docs/reference/declarations.md;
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
            }
            // lib.mapAttrs (name: subcommand: repoCheckRun { inherit name subcommand; }) repoChecks
            // {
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
                      --argstr source ${./crates/rust-builder/src} \
                      --argstr workspace ${./Cargo.toml} --argstr root ${builderCrates}
                    touch $out
                  '';
              witness-files =
                pkgs.runCommand "witness-files" { nativeBuildInputs = [ nix-unit.packages.${system}.default ]; }
                  ''
                    export XDG_CACHE_HOME="$TMPDIR/cache"
                    tracked=${
                      lib.fileset.toSource {
                        root = ./.;
                        fileset = lib.fileset.unions [
                          ./Cargo.toml
                          ./Cargo.lock
                          ./crates/closed
                          ./crates/parallel
                          ./crates/witness
                        ];
                      }
                    }
                    edited() {
                      cp -r "$tracked" "copies/$1"
                      chmod -R u+w "copies/$1"
                      echo "$3" >> "copies/$1/$2"
                    }
                    mkdir copies
                    edited lock Cargo.lock "# edited"
                    edited other-crate crates/parallel/src/lib.rs "// edited"
                    edited own-tests crates/witness/tests/run.rs "// edited"
                    edited own-program crates/witness/src/main.rs "// edited"
                    edited taken-crate crates/closed/src/lib.rs "// edited"
                    edited dependency crates/witness/Cargo.toml "[dependencies.libc]
                    workspace = true"
                    nix-unit --eval-store "$TMPDIR/store" --option store "$TMPDIR/store" \
                      ${sourceOf ./nix/witness}/tests.nix --argstr nixpkgs ${nixpkgs} \
                      --argstr system ${system} --argstr tracked "$tracked" \
                      --argstr copies "$PWD/copies"
                    touch $out
                  '';
              # the root AGENTS.md lists every check, so a check added here without its line there
              # fails, and so does a line naming none. every system has the same checks.
              checks-list =
                let
                  checksList = import ./nix/checks-list { inherit lib; };
                  agents = builtins.readFile ./AGENTS.md;
                  found = checksList.compare {
                    listed = checksList.listed agents;
                    defined = builtins.attrNames self.checks.x86_64-linux;
                    said = checksList.subcommands agents;
                    runs = repoChecks;
                  };
                  differences = lib.mapAttrsToList (what: names: "${what}: ${lib.concatStringsSep ", " names}") (
                    lib.filterAttrs (_: names: names != [ ]) found
                  );
                in
                pkgs.runCommand "checks-list" { nativeBuildInputs = [ nix-unit.packages.${system}.default ]; } ''
                  export XDG_CACHE_HOME="$TMPDIR/cache"
                  nix-unit --eval-store "$TMPDIR/store" --option store "$TMPDIR/store" \
                    ${sourceOf ./nix/checks-list}/tests.nix --argstr nixpkgs ${nixpkgs}
                  ${lib.optionalString (differences != [ ]) ''
                    echo "AGENTS.md's list of checks and the flake's checks differ" >&2
                    printf '%s\n' ${lib.escapeShellArgs differences} >&2
                    exit 1
                  ''}
                  touch $out
                '';
            };

          apps = {
            gate = {
              type = "app";
              program = lib.getExe gate;
              meta.description = "Every check in `checks`, with build slots and cores sized from the machine";
            };
            platforms = {
              type = "app";
              program = "${lib.getExe' (named "shikumi-platform") "shikumi-platform"}";
              meta.description = "The platform matrix's machines, one at a time, each run in a VM of its distribution";
            };
          };

          legacyPackages = {
            # what the gate keeps after a green run, as `.#gate-dependencies` names it.
            gate-dependencies = lib.mapAttrs (_: started: started.dependencies) startedFromDependencies;
          }
          # the platform matrix, never a check: each machine boots a distribution's x86_64 image,
          # and `nix run .#platforms` builds them one at a time.
          // lib.optionalAttrs (system == "x86_64-linux") {
            platforms = lib.makeOverridable (import ./nix/platforms) {
              inherit pkgs shikumi bench;
              tool = named "shikumi-platform";
              cargo = "${rustToolchain}/cargo/bin/cargo";
              conformance = conformanceChecks;
              # the slot's tests, its escape probe and leaky controls among them, and the attacks.
              sandboxTests = [
                {
                  binary = "${startedFromDependencies.sandbox-tests}/bin/shikumi_sandbox";
                  filter = "linux::";
                }
                {
                  binary = "${startedFromDependencies.sandbox-tests}/bin/sandbox";
                  filter = "escape::";
                  # the planted fault runs these alone, since each fails at once without busybox.
                  fault = true;
                }
              ];
              busybox = testBusybox;
              registry = {
                layer = declarationLayer;
                inherit nixpkgs;
                nixpkgsHash = nixpkgs.narHash;
                fixtures = sourceOf ./nix/declarations/tests/fixtures;
                planted = sourceOf ./nix/declarations/tests/planted;
                references = sourceOf ./crates/registry/fixtures;
                repository = ./nix/declarations/tests/repository.sh;
                unwrapped = lib.getExe shikumi.unwrapped;
              };
            };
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
      legacyPackages = outputOf "legacyPackages";
      apps = outputOf "apps";
      formatter = outputOf "formatter";
    };
}
