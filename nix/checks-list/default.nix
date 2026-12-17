# the root AGENTS.md's list of the gate's checks, read and held to the flake's `checks`. a check's
# bullet in that list starts with its names, each in backticks, then a colon, and names the
# `repo-check` subcommand it runs, if any, as "Subcommand `name`". a bullet's continuation lines are
# indented.
{ lib }:
let
  # the heading the list sits under, up to the next heading of the same level.
  heading = "## The checks";

  # the index of the first of `lines` that `found` takes, or their count.
  firstOr = found: lines: lib.lists.findFirstIndex found (builtins.length lines) lines;

  section =
    lines:
    let
      after = lib.drop (firstOr (line: line == heading) lines + 1) lines;
    in
    lib.take (firstOr (lib.hasPrefix "## ") after) after;

  # each bullet's lines joined, its continuation lines' indentation taken off.
  bullets =
    lines:
    let
      starts = lib.filter (at: lib.hasPrefix "- " (builtins.elemAt lines at)) (
        lib.range 0 (builtins.length lines - 1)
      );
      bullet =
        at:
        let
          rest = lib.drop (at + 1) lines;
          continued = lib.take (firstOr (line: !lib.hasPrefix "  " line) rest) rest;
        in
        lib.concatStringsSep " " ([ (builtins.elemAt lines at) ] ++ map lib.trim continued);
    in
    map bullet starts;

  # the names a bullet opens with, none when it doesn't open with names and a colon, and the
  # subcommand it names, or null.
  entryOf =
    bullet:
    let
      head = builtins.match "- ((`[a-z0-9-]+`, )*`[a-z0-9-]+`):.*" bullet;
      subcommand = builtins.match ".*Subcommand `([a-z-]+)`.*" bullet;
    in
    {
      names =
        if head == null then
          [ ]
        else
          lib.filter (part: builtins.match "[a-z0-9-]+" part != null) (
            lib.splitString "`" (builtins.head head)
          );
      subcommand = if subcommand == null then null else builtins.head subcommand;
    };

  entries = text: map entryOf (bullets (section (lib.splitString "\n" text)));
in
{
  # every check name `text`, the AGENTS.md file, lists, in its order.
  listed = text: lib.concatMap (entry: entry.names) (entries text);

  # the subcommand `text` names for each check it lists, or null for none.
  subcommands =
    text:
    lib.listToAttrs (
      lib.concatMap (entry: map (name: lib.nameValuePair name entry.subcommand) entry.names) (
        entries text
      )
    );

  # how a list falls short of `defined`, the names of the flake's checks: what it leaves out, what
  # it names that isn't a check, and what it names twice. `runs` is the subcommand each check that
  # runs `repo-check` runs, and `said` what the list says each runs. each check whose two differ is
  # `misnamed`.
  compare =
    {
      listed,
      defined,
      said ? { },
      runs ? { },
    }:
    {
      misnamed = lib.filter (name: (said.${name} or null) != (runs.${name} or null)) (
        lib.unique (builtins.attrNames said ++ builtins.attrNames runs)
      );
      missing = lib.subtractLists listed defined;
      extra = lib.subtractLists defined listed;
      repeated = lib.unique (lib.filter (name: lib.count (other: other == name) listed > 1) listed);
    };
}
