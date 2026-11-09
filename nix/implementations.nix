# the Nix implementations Shikumi is checked and measured against, each defined once, so a
# conformance check and a measurement of one name the same Nix.
{ pkgs }:
{
  cppnix-2-35 = {
    package = pkgs.nixVersions.nix_2_35;
    family = "CppNix";
  };
  determinate-3-24 = {
    package = import ./determinate.nix { inherit pkgs; };
    family = "Determinate Nix";
  };
  lix-2-95 = {
    package = pkgs.lixPackageSets.lix_2_95.lix;
    family = "Lix";
  };
  lix-2-96 = {
    package = pkgs.lixPackageSets.lix_2_96.lix;
    family = "Lix";
  };
}
