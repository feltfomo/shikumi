# the clock, read after a trace a mebibyte long. the control's answer holds what was planted, and its
# error output, the trace, runs on far past a pipe's buffer, so a check that stopped reading at the
# answer's match while that output was still being written would see the control fail.
{ shikumi }:
shikumi.project {
  project = {
    summary = builtins.trace (builtins.concatStringsSep "" (
      builtins.genList (_: "0123456789abcdef") 65536
    )) "Planted at ${toString builtins.currentTime}";
    maintainers = [ "someone" ];
  };
}
