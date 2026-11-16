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

      # every Linux, and macOS on Apple silicon. the pinned nixpkgs no longer builds for Intel macOS,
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
          ./.config/nextest.toml
          ./Cargo.toml
          ./Cargo.lock
          ./crates
          ./bench
          ./tools
          ./nix/declarations/tests/fixtures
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

          cargoDeps = pkgs.rustPlatform.importCargoLock { lockFile = ./Cargo.lock; };

          # a static busybox, whose closure is its own store path, for tests that run a program in
          # Shikumi's own sandbox and have to bind everything it needs. tests find it through
          # SHIKUMI_TEST_BUSYBOX, which the shell, the nextest check and the conformance VMs set. the
          # sandbox exists on Linux only, and so does the variable.
          testBusybox = pkgs.pkgsStatic.busybox;
          # Shikumi's Rust builder, the program every Rust unit runs. it's an input of every such
          # unit, so it's built from its own two files and libc alone, never from the workspace:
          # a change anywhere else in Shikumi leaves its store path, and every unit's identity, as
          # they were. libc's own build script, `build.rs` in the libc crate the lock pins, only
          # adds cfgs for other systems and old compilers, so it isn't run here.
          rustBuilder =
            let
              # the crates the builder's manifest names, which this build has to give both of its
              # files. it builds libc alone, so a manifest naming any other is refused here, at
              # evaluation, rather than building a builder Cargo's build and this one disagree on.
              manifest = ./crates/rust-builder/Cargo.toml;
              dependencies = builtins.attrNames (builtins.fromTOML (builtins.readFile manifest)).dependencies;
              checkedDependencies =
                if dependencies == [ "libc" ] then
                  dependencies
                else
                  throw "${toString manifest} names ${builtins.toJSON dependencies}; the flake builds the Rust builder with libc alone";
              # rustc finds a crate's own dependencies by file name, `lib<name>.rlib`, so each is
              # written under that name.
              externs = lib.concatMapStringsSep " " (
                name: "--extern ${name}=lib${name}.rlib"
              ) checkedDependencies;
              # the libc the workspace's lock pins, so a lock bump reaches this build too.
              libcVersion =
                (lib.findFirst (
                  package: package.name == "libc"
                ) (throw "Cargo.lock has no libc") (builtins.fromTOML (builtins.readFile ./Cargo.lock)).package)
                .version;
              libc = "${cargoDeps}/libc-${libcVersion}";
              builder = ./crates/rust-builder/src;
            in
            pkgs.runCommandCC "shikumi-rust-builder" { nativeBuildInputs = [ pkgs.rustc ]; } ''
              flags="-Copt-level=2 -Cdebuginfo=0 --cap-lints=allow"
              rustc $flags --edition=2021 --crate-type=rlib --crate-name=libc ${libc}/src/lib.rs -o liblibc.rlib
              rustc $flags --edition=2024 --crate-type=rlib --crate-name=shikumi_rust_builder \
                ${builder}/lib.rs ${externs} -o libshikumi_rust_builder.rlib
              mkdir -p $out/bin
              rustc $flags --edition=2024 --crate-name=shikumi_rust_builder ${builder}/main.rs \
                ${externs} --extern shikumi_rust_builder=libshikumi_rust_builder.rlib \
                -L dependency=. -o $out/bin/shikumi-rust-builder
            '';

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
                mkdir $out
                ${lib.concatStrings (lib.mapAttrsToList (name: tool: "ln -s ${tool} $out/${name}\n") tools)}
                cp closure $out/closure
              '';

          testEnv = lib.optionalAttrs (lib.hasSuffix "-linux" system) {
            SHIKUMI_TEST_BUSYBOX = "${testBusybox}/bin/busybox";
            SHIKUMI_RUST_TOOLCHAIN = "${rustToolchain}";
          };

          # runs Cargo over the workspace with the vendored dependencies and records success. `env`
          # becomes the build's environment, for what the command's tests read.
          cargoCheck =
            {
              name,
              tools,
              command,
              env ? { },
            }:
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

          # every binary in the workspace, from one build: separate packages over the same source
          # and dependencies would each compile the shared dependency graph again.
          binaries = pkgs.rustPlatform.buildRustPackage {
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
            packages = with pkgs; [
              cargo-nextest
              deadnix
              rustfmt
              clippy
              nixfmt
              statix
              cargo
              rustc
              git
            ];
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
              clippy = cargoCheck {
                name = "clippy";
                tools = [ pkgs.clippy ];
                command = "cargo clippy --offline --workspace --all-targets -- --deny warnings";
              };
              nextest = cargoCheck {
                name = "nextest";
                # the Rust backend's sources are what Git tracks, which its tests make repositories
                # to show.
                tools = [
                  pkgs.cargo-nextest
                  pkgs.git
                ];
                command = "cargo nextest run --offline --workspace --no-tests fail";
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
              lint-manifests = repoCheckRun {
                name = "lint-manifests";
                subcommand = "manifests";
              };
              # the toolchain as the bench builds it: the builder is compiled here by rustc alone,
              # not by Cargo, so a builder Cargo builds can still fail here.
              rust-toolchain = rustToolchain;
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
      formatter = outputOf "formatter";
    };
}
