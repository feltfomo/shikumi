# forces a value a declaration or the manifest wrote, inside a frame the producer reads. every place
# the layer first touches a user's value goes through here.
#
# a failure inside the frame happened in the user's own code, since nothing of Shikumi's runs inside
# it, whether or not the evaluator gives it a position there. a failure outside every such frame, in
# Shikumi's own Nix, is a bug in Shikumi. the frame's text is the layer table's, which the producer
# reads too.
let
  frame = (builtins.fromJSON (builtins.readFile ./layer.json)).frames.value;
in
# `addErrorContext` forces its value itself, so no call of Shikumi's own sits inside the frame.
value: builtins.addErrorContext frame value
