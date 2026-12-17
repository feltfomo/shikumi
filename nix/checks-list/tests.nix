# nix-unit tests of the checks list, run by the gate's `checks-list` check: a planted list that
# leaves a check out, names one that doesn't exist, names one twice or names the wrong subcommand
# is caught.
{ nixpkgs }:
let
  lib = import "${nixpkgs}/lib";
  checksList = import ./. { inherit lib; };

  planted = ''
    # working here

    ## Gates

    - `not-a-check`: a bullet in another section isn't read.

    ## The checks

    `checks-list` fails when this list and the flake's checks differ.

    - `format`: the formatters. Subcommand `formats`.
    - `conformance-a`, `conformance-b`,
      `conformance-c`: one per implementation.
    - prose that opens with no name isn't read.

    ## After

    - `after`: nor is one after the list.
  '';

  defined = [
    "format"
    "conformance-a"
    "conformance-b"
    "conformance-c"
  ];
in
{
  testTheListIsEveryNameItsBulletsOpenWith = {
    expr = checksList.listed planted;
    expected = defined;
  };

  testAListThatMatchesFindsNothing = {
    expr = checksList.compare {
      listed = checksList.listed planted;
      inherit defined;
    };
    expected = {
      misnamed = [ ];
      missing = [ ];
      extra = [ ];
      repeated = [ ];
    };
  };

  testTheSubcommandEachBulletNamesIsRead = {
    expr = checksList.subcommands planted;
    expected = {
      format = "formats";
      conformance-a = null;
      conformance-b = null;
      conformance-c = null;
    };
  };

  testACheckRunningAnotherSubcommandIsMisnamed = {
    expr =
      (checksList.compare {
        listed = checksList.listed planted;
        inherit defined;
        said = checksList.subcommands planted;
        runs.format = "format";
      }).misnamed;
    expected = [ "format" ];
  };

  testACheckWhoseSubcommandTheListLeavesOutIsMisnamed = {
    expr =
      (checksList.compare {
        listed = checksList.listed planted;
        inherit defined;
        said = checksList.subcommands planted;
        runs = {
          format = "formats";
          conformance-a = "conformance";
        };
      }).misnamed;
    expected = [ "conformance-a" ];
  };

  testACheckLeftOutIsMissing = {
    expr =
      (checksList.compare {
        listed = checksList.listed planted;
        defined = defined ++ [ "lint-new" ];
      }).missing;
    expected = [ "lint-new" ];
  };

  testANameThatIsNoCheckIsExtra = {
    expr =
      (checksList.compare {
        listed = checksList.listed planted;
        defined = lib.remove "format" defined;
      }).extra;
    expected = [ "format" ];
  };

  testANameListedTwiceIsRepeated = {
    expr =
      (checksList.compare {
        listed = checksList.listed planted ++ [ "format" ];
        inherit defined;
      }).repeated;
    expected = [ "format" ];
  };
}
