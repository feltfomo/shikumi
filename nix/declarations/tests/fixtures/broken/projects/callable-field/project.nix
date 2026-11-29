{ shikumi }:
shikumi.project {
  project = {
    # a callable attribute set where a string belongs.
    summary = {
      __functor = _: text: text;
    };
    maintainers = [ "someone" ];
  };
}
