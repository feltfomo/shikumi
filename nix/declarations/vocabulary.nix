# `shikumi.lib.types`, the vocabulary a repository writes its extension schemas in. each constructor
# returns plain data that serializes as it stands, and Shikumi's checker, in Rust, owns what every
# type accepts, which docs/reference/declarations.md's Types table lists. nothing here checks a
# value or a schema. a schema built wrong is still data, and the checker reports it against the
# manifest. the checker's own types, such as the one for a command line, have no constructor here,
# so a repository can't name them.
let
  scalar = tag: { _tag = tag; };
in
{
  text = scalar "text";
  identifier = scalar "identifier";
  path = scalar "path";
  glob = scalar "glob";
  enum = values: {
    _tag = "enum";
    inherit values;
  };
  json = scalar "json";
  listOf = element: {
    _tag = "list";
    inherit element;
    nonEmpty = false;
  };
  nonEmptyListOf = element: {
    _tag = "list";
    inherit element;
    nonEmpty = true;
  };
  attrsOf = element: {
    _tag = "attrs";
    inherit element;
  };
  record = fields: {
    _tag = "record";
    inherit fields;
  };
  required = type: {
    inherit type;
    required = true;
  };
  optional = type: {
    inherit type;
    required = false;
  };
}
