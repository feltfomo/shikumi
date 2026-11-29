# a callable attribute set, which Nix applies as a function, in place of the declaration.
{
  __functor = _: { shikumi }: shikumi.project { project.summary = "Never called"; };
}
