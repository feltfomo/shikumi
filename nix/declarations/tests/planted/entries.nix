# the entries a planted case's directory may hold besides its repository's own files, each read by
# `nix/declarations-no-builds.sh` or `nix/declarations/tests/repository.sh` under its name here.
# `declarations-checks.nix` fails evaluation when either script stops reading one.
{
  refusal = "the text a finding's `error` line has to hold, so neither a frame of the trace nor a line of source the finding shows can stand in for the refusal";
  request = "the evaluation the control asks for in place of the `app` project's declaration, which the references' `planted-request.json` asks for otherwise";
  control = "more arguments for the control, a line each";
  warm = "runs the control once before the run that counts";
  reached = "the lines one of which the control's answer or error has to hold, a line for each way an implementation reaches it";
  outside-as = "how the case's `outside/` directory is put outside every repository, at `$outside/<case>`: as a `directory`, or as a `git` repository committed at a fixed date, so a locked reference to it names the same tree everywhere";
  outside = "the directory `outside-as` puts outside every repository";
  caches = "the views, a line each, run under the check's cache directory and under a second one of another length, which have to print the same or be refused the same way";
  context = "makes the case the toolchain context's: the producer resolves its catalog's package to a store path without building it, and a control build of the same entry writes exactly that path";
  victim = "a repository the producer evaluates first, whose keyed copy the control's store then holds as the producer's does";
  links = "the symlinks the repository gets, one per line as `path target`, with `@outside@` standing for `$outside`";
  untracked = "the paths the repository holds but Git doesn't track, one per line";
}
