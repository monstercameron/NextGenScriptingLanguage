; Comments and Execute directive headers
(comment) @comment
(header_comment) @comment.documentation

; Labels
(step_label) @label

; Declarations and keywords
[
  "execute"
  "accept"
  "offer"
  "produce"
  "one"
  "of"
  "from"
  "with"
  "default"
  "described"
  "as"
  "define"
  "a"
  "program"
  "named"
  "file"
  "use"
  "value"
  "bytes"
  "folder"
  "read"
  "stdin"
  "stdout"
  "stderr"
  "take"
  "at"
  "run"
  "then"
  "pipe"
  "to"
  "save"
  "append"
  "capture"
  "parse"
  "encode"
  "and"
  "discard"
  "timeout"
  "keep"
  "status"
  "result"
  "secret"
  "cache"
  "retry"
  "up"
  "waiting"
  "environment"
  "without"
  "interactively"
  "hand"
  "over"
  "launch"
  "detached"
  "arguments"
  "flags"
  "alias"
  "prompt"
  "directory"
  "path"
  "flag"
  "option"
  "stream"
  "the"
  "first"
  "line"
  "lines"
  "show"
  "each"
  "open"
  "screen"
  "titled"
  "divide"
  "into"
  "two"
  "columns"
  "place"
  "on"
  "left"
  "right"
  "give"
  "percent"
  "width"
  "connect"
  "in"
  "heading"
  "field"
  "list"
  "table"
  "panel"
  "badge"
  "button"
  "chart"
  "bar"
  "labelled"
  "key"
  "include"
  "column"
  "label"
  "size"
  "values"
  "rows"
  "horizontal"
  "vertical"
  "axis"
  "close"
  "press"
  "bars"
  "add"
  "send"
  "that"
  "item"
  "error"
  "its"
  "graph"
  "end"
  "render"
  "properties"
  "emit"
  "bind"
  "capacity"
  "lossless"
  "drop"
  "newest"
  "oldest"
  "latest"
  "listen"
  "whenever"
  "arrives"
  "opens"
  "pressed"
  "submitted"
  "chosen"
  "an"
  "command"
  "fails"
  "succeeds"
  "every"
  "schedule"
  "exit"
  "interrupt"
  "temporary"
  "JSON"
] @keyword

; Control flow
(otherwise_statement) @keyword.control
(try_statement) @keyword.control
(finally_statement) @keyword.control
[
  "if"
  "otherwise"
  "for"
  "repeat"
  "times"
  "while"
  "catch"
  "break"
  "continue"
  "return"
  "fail"
  "message"
  "parallel"
  "race"
  "most"
  "spawn"
  "await"
  "inspect"
  "cancel"
] @keyword.control

; Operators and predicates
[
  "is"
  "not"
  "contains"
  "does"
  "contain"
] @keyword.operator

; Types and units
(type_name) @type.builtin
(output_type) @type.builtin
(time_unit) @type.builtin

; Functions and targets
(define_program_statement
  name: (identifier) @function.definition)
(run_program_statement
  name: (identifier) @function.call)
(applet_name) @function.builtin
(render_target) @type

; Names and bindings
(accept_declaration
  name: (identifier) @variable.parameter)
(offer_declaration
  name: (identifier) @variable.parameter)
(graph_block
  name: (graph_identifier) @module)
(port_ref
  node: (graph_identifier) @variable
  port: (graph_identifier) @property)
(argument
  name: (identifier) @variable.parameter)
(record_pair
  key: (string) @property)
(identifier) @variable

; Literals
(string) @string
(raw_string) @string.special
(number) @number
(boolean) @boolean
(null) @constant.builtin

; Punctuation
[
  "["
  "]"
  "{"
  "}"
] @punctuation.bracket

[
  ","
  ":"
  "."
] @punctuation.delimiter
