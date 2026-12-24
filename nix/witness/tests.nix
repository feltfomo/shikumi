# nix-unit tests of what the witness's identity follows, run by the gate's `witness-files` check.
# each compares the derivation a copy of the repository gives with the one the tracked files give.
{
  nixpkgs,
  system,
  # the tracked files, and a directory of copies of them, each with one file edited and named for
  # that file's kind.
  tracked,
  copies,
}:
let
  pkgs = import nixpkgs {
    localSystem.system = system;
    config = { };
  };
  witnessOf =
    root:
    (import ./. {
      inherit pkgs;
      root = /. + root;
    }).drvPath;
  moves = copy: {
    expr = witnessOf "${copies}/${copy}" != witnessOf tracked;
    expected = true;
  };
  stays = copy: {
    expr = witnessOf "${copies}/${copy}" != witnessOf tracked;
    expected = false;
  };
in
{
  testTheLockLeavesTheWitness = stays "lock";
  testAnotherCrateLeavesTheWitness = stays "other-crate";
  testItsOwnTestsLeaveTheWitness = stays "own-tests";
  testItsOwnProgramMovesTheWitness = moves "own-program";
  testTheCrateItTakesMovesTheWitness = moves "taken-crate";
  testAnotherDependencyIsRefused = {
    expr = witnessOf "${copies}/dependency";
    expectedError.type = "ThrownError";
  };
}
