# a Cargo workspace as Cargo reads it before it builds a package, as crane's `mkDummySrc` makes one:
# the root's manifest and lock, every member's manifest, and the members `own` names whole. every
# other member's targets are stubs, made in the build: what Cargo would find of it, its library,
# its binaries and its build script, so an edit to a member's source leaves the source as it was.
{
  lib,
  # the workspace's root directory.
  root,
  # the members kept whole, by their directory under `root`.
  own ? [ ],
}:
let
  members = (lib.importTOML (lib.path.append root "Cargo.toml")).workspace.members;
  others = lib.subtractLists own members;
  manifestOf = member: lib.path.append root "${member}/Cargo.toml";
  has = member: file: builtins.pathExists (lib.path.append root "${member}/${file}");

  # the member's targets Cargo finds, each a file under the member: its manifest's own and the ones
  # it discovers by their place, which whether the file is there decides, not what it holds.
  targets =
    member:
    let
      manifest = lib.importTOML (manifestOf member);
      library = manifest.lib.path or "src/lib.rs";
      named =
        kind: dir:
        map (target: target // { path = target.path or "${dir}/${target.name}.rs"; }) (
          manifest.${kind} or [ ]
        );
      binaries = named "bin" "src/bin" ++ named "example" "examples";
      # a test or a bench libtest runs needs no `main` of its own; one with `harness = false` does.
      harnessed = named "test" "tests" ++ named "bench" "benches";
      own = lib.partition (target: target.harness or true) harnessed;
      build = manifest.package.build or "build.rs";
      inMember = map (path: "${member}/${path}");
      paths = map (target: target.path);
    in
    {
      empty = inMember (lib.optional (manifest ? lib || has member library) library ++ paths own.right);
      mains = inMember (
        paths binaries
        ++ paths own.wrong
        ++ lib.optional (has member "src/main.rs") "src/main.rs"
        ++ lib.optional (lib.isString build && has member build) build
      );
    };
  stubbed = map targets others;
  # a stub's file, by the path under the root: an empty library, and a binary or a build script
  # that does nothing.
  empty = lib.concatMap (targets: targets.empty) stubbed;
  mains = lib.concatMap (targets: targets.mains) stubbed;
in
{
  inherit empty mains;
  # every member's package name, as Cargo names the member's units.
  packages = map (member: (lib.importTOML (manifestOf member)).package.name) members;
  source = lib.fileset.toSource {
    inherit root;
    fileset = lib.fileset.unions (
      [
        (lib.path.append root "Cargo.toml")
        (lib.path.append root "Cargo.lock")
      ]
      ++ map (lib.path.append root) own
      ++ map manifestOf others
    );
  };
  # makes every stub in the unpacked source, in the build's own directory.
  postPatch = lib.optionalString (empty ++ mains != [ ]) ''
    mkdir -p ${lib.escapeShellArgs (lib.unique (map dirOf (empty ++ mains)))}
    ${lib.optionalString (empty != [ ]) "touch ${lib.escapeShellArgs empty}"}
    for main in ${lib.escapeShellArgs mains}; do
      printf 'fn main() {}\n' > "$main"
    done
  '';
}
