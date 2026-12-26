/**
 * @file Tree-sitter grammar for Execute (.program) files.
 * @license MIT
 *
 * Covers Execute programs, streams, screens, and graphs as documented in
 * docs/grammar.md. This grammar intentionally avoids an external C scanner
 * so it can be generated and inspected directly; line-oriented blocks are
 * represented by their header clauses while indentation queries drive editor
 * folding and auto-indent.
 */

/// <reference types="tree-sitter-cli/dsl" />
// @ts-check

module.exports = grammar({
  name: "execute",

  extras: ($) => [/[ \t\r]+/, $.comment, $.header_comment],

  word: ($) => $.identifier,

  conflicts: ($) => [
    [$.with_arguments],
  ],

  rules: {
    source_file: ($) =>
      seq(
        repeat("\n"),
        optional(
          seq(
            $._statement,
            repeat(seq(repeat1("\n"), $._statement)),
            repeat("\n"),
          ),
        ),
      ),

    header_comment: (_) =>
      token(
        prec(
          2,
          /#[ \t]*execute-(?:policy|description|example):[^\n]*/,
        ),
      ),

    comment: (_) => token(prec(1, /#[^\n]*/)),

    _statement: ($) =>
      choice(
        $.version_declaration,
        $.accept_declaration,
        $.offer_declaration,
        $.produce_declaration,
        $.graph_block,
        $.define_program_statement,
        $.use_statement,
        $.read_statement,
        $.take_statement,
        $.if_statement,
        $.otherwise_if_statement,
        $.otherwise_statement,
        $.for_each_statement,
        $.parallel_for_each_statement,
        $.repeat_statement,
        $.while_statement,
        $.task_group_statement,
        $.spawn_statement,
        $.job_statement,
        $.with_temporary_statement,
        $.try_statement,
        $.catch_statement,
        $.finally_statement,
        $.on_lifecycle_statement,
        $.on_schedule_statement,
        $.every_statement,
        $.listen_statement,
        $.whenever_statement,
        $.stream_statement,
        $.stream_limit_statement,
        $.stream_sink_statement,
        $.screen_open_statement,
        $.screen_layout_statement,
        $.screen_widget_statement,
        $.screen_widget_detail,
        $.screen_action_statement,
        $.flow_statement,
        $.labeled_statement,
        $.run_program_statement,
        $.run_statement,
        $.then_statement,
        $.pipe_statement,
      ),

    labeled_statement: ($) =>
      seq(
        field("label", $.step_label),
        field(
          "statement",
          choice(
            $.use_statement,
            $.read_statement,
            $.take_statement,
            $.run_program_statement,
            $.run_statement,
            $.then_statement,
            $.pipe_statement,
            $.flow_statement,
          ),
        ),
      ),

    step_label: (_) => token(seq(/[A-Za-z][A-Za-z0-9_-]*/, ":")),

    version_declaration: ($) => seq("execute", field("version", $.number)),

    accept_declaration: ($) =>
      seq(
        "accept",
        field("name", $.identifier),
        "as",
        field("type", $.type_name),
        optional($.one_of_clause),
        optional($.from_source_clause),
        repeat($.declaration_option),
      ),

    offer_declaration: ($) =>
      seq(
        "offer",
        field("name", $.identifier),
        "as",
        field("type", $.type_name),
      ),

    produce_declaration: ($) =>
      seq(
        "produce",
        field("type", $.output_type),
        optional(seq("described", "as", field("description", $.string))),
      ),

    type_name: (_) =>
      choice(
        seq(
          "list",
          "of",
          choice(
            seq("unsigned", "integer"),
            "usize",
            "text",
            "integer",
            "boolean",
            "json",
            "path",
            "file",
            "directory",
          ),
        ),
        seq("unsigned", "integer"),
        "usize",
        "text",
        "path",
        "file",
        "directory",
        "integer",
        "boolean",
        "json",
      ),

    output_type: ($) => choice($.type_name, "none"),

    one_of_clause: ($) => seq("one", "of", $.list),

    from_source_clause: ($) =>
      seq(
        "from",
        choice(
          seq("environment", $.string),
          "arguments",
          seq("argument", $.number),
          seq("program", choice("directory", "path")),
          seq(
            choice("flag", "option"),
            $.string,
            optional(seq("alias", $.string)),
          ),
          seq(optional("secret"), "prompt", $.string),
        ),
      ),

    declaration_option: ($) =>
      choice(
        seq("with", "default", $._value),
        seq("described", "as", $.string),
      ),

    define_program_statement: ($) =>
      seq("define", "a", "program", "named", field("name", $.identifier)),

    use_statement: ($) =>
      choice(
        seq(
          "use",
          "value",
          field("value", choice($.raw_string, $._value)),
          optional(seq("as", field("binding", $.identifier))),
        ),
        seq("use", "bytes", field("binding", $.identifier)),
        seq("use", "folder", field("path", $._value)),
      ),

    read_statement: ($) =>
      choice(
        seq(
          "read",
          "from",
          "stdin",
          optional(seq("as", field("binding", $.identifier))),
        ),
        seq(
          "read",
          optional("file"),
          field("path", $._value),
          optional(seq("as", field("binding", $.identifier))),
        ),
      ),

    take_statement: ($) =>
      seq(
        "take",
        field("type", $.type_name),
        "at",
        field("pointer", $.string),
        "from",
        field("source", $._value),
        "as",
        field("binding", $.identifier),
      ),

    run_program_statement: ($) =>
      seq(
        "run",
        "program",
        choice(
          seq("file", field("path", $.string)),
          field("name", $.identifier),
        ),
        optional($.with_arguments),
        repeat($.command_suffix),
      ),

    run_statement: ($) =>
      seq(
        "run",
        field("target", $.command_target),
        optional($.with_arguments),
        repeat($.command_suffix),
      ),

    then_statement: ($) =>
      choice(
        seq("then", "save", "to", optional("file"), field("path", $._value)),
        seq("then", "append", "to", optional("file"), field("path", $._value)),
        seq("then", "capture", "bytes", "as", field("binding", $.identifier)),
        seq("then", "parse", "json", "as", field("binding", $.identifier)),
        seq("then", "encode", field("value", $._value), "as", "json"),
        seq("then", $.screen_action_statement),
        seq(
          "then",
          "program",
          field("name", $.identifier),
          optional($.with_arguments),
          repeat($.command_suffix),
        ),
        seq(
          "then",
          field("target", $.command_target),
          optional($.with_arguments),
          repeat($.command_suffix),
        ),
      ),

    pipe_statement: ($) =>
      seq(
        "pipe",
        "to",
        field("target", $.command_target),
        optional($.with_arguments),
        repeat($.command_suffix),
      ),

    command_target: ($) => choice($.string, $.applet_name, $.identifier),

    applet_name: (_) => token(/[A-Za-z_][A-Za-z0-9_]*(\.[A-Za-z_][A-Za-z0-9_]*)+/),

    with_arguments: ($) =>
      seq("with", $.argument, repeat(seq("and", $.argument))),

    argument: ($) =>
      choice(
        seq("arguments", choice($.list, $.identifier)),
        seq("flags", choice($.list, $.identifier)),
        seq(field("name", $.identifier), field("value", choice($.raw_string, $._value))),
      ),

    command_suffix: ($) =>
      choice(
        seq("as", field("binding", $.identifier)),
        seq("and", "discard", "stderr"),
        seq("and", "timeout", $.number, $.time_unit),
        seq("and", "keep", "status", "as", field("binding", $.identifier)),
        seq("and", "keep", "result", "as", field("binding", $.identifier)),
        seq("and", "keep", "secret"),
        seq("and", "cache"),
        seq(
          "and",
          "retry",
          "up",
          "to",
          $.number,
          choice("time", "times"),
          optional(seq("waiting", $.number, $.time_unit)),
        ),
        seq("and", "environment", $.record),
        seq("and", "without", "environment", $.list),
        seq("and", "stderr", "to", $._value),
        seq("and", "stdin", "from", $._value),
        seq("and", "stdout", "to", $._value),
        "interactively",
        seq("hand", "over", "to"),
        seq("launch", "detached"),
      ),

    time_unit: (_) =>
      choice(
        "millisecond",
        "milliseconds",
        "second",
        "seconds",
        "minute",
        "minutes",
        "hour",
        "hours",
      ),

    if_statement: ($) => seq("if", field("condition", $.condition)),

    otherwise_if_statement: ($) =>
      seq("otherwise", "if", field("condition", $.condition)),

    otherwise_statement: (_) => "otherwise",

    condition: ($) =>
      choice(
        seq(
          "run",
          field("target", $.command_target),
          optional($.with_arguments),
          choice("succeeds", "fails"),
        ),
        seq(
          field("left", $._operand),
          choice(
            seq("is", "not"),
            "is",
            seq("does", "not", "contain"),
            "contains",
          ),
          field("right", $._operand),
        ),
      ),

    _operand: ($) => choice($.string, $.number, $.boolean, $.null, $.list, $.identifier),

    for_each_statement: ($) =>
      seq(
        "for",
        "each",
        field("item", $.identifier),
        "in",
        field("collection", $._operand),
      ),

    parallel_for_each_statement: ($) =>
      seq(
        "parallel",
        "for",
        "each",
        field("item", $.identifier),
        "in",
        field("collection", $._operand),
        "at",
        "most",
        field("limit", $.number),
        "as",
        field("binding", $.identifier),
      ),

    repeat_statement: ($) =>
      seq("repeat", field("count", choice($.number, $.identifier)), "times"),

    while_statement: ($) =>
      seq(
        "while",
        field("left", $._operand),
        choice(seq("is", "not"), "is"),
        field("right", $._operand),
      ),

    task_group_statement: ($) =>
      seq(
        choice("parallel", "race"),
        "at",
        "most",
        field("limit", $.number),
        "as",
        field("binding", $.identifier),
      ),

    spawn_statement: ($) =>
      seq("spawn", "as", field("binding", $.identifier)),

    job_statement: ($) =>
      choice(
        seq("await", field("job", $.identifier), repeat($.command_suffix)),
        seq(
          "inspect",
          field("job", $.identifier),
          "as",
          field("binding", $.identifier),
        ),
        seq("cancel", field("job", $.identifier)),
      ),

    with_temporary_statement: ($) =>
      seq(
        "with",
        "temporary",
        choice("file", "directory"),
        "as",
        field("binding", $.identifier),
      ),

    try_statement: (_) => "try",

    catch_statement: ($) =>
      seq("catch", optional(field("binding", $.identifier))),

    finally_statement: (_) => "finally",

    on_lifecycle_statement: ($) => seq("on", choice("exit", "interrupt")),

    on_schedule_statement: ($) =>
      seq("on", "schedule", field("cron", $.string)),

    every_statement: ($) =>
      seq("every", field("interval", $.number), field("unit", $.time_unit)),

    listen_statement: ($) =>
      seq(
        "listen",
        "to",
        field("target", choice("stdin", $.command_target)),
        optional($.with_arguments),
      ),

    whenever_statement: ($) =>
      seq(
        "whenever",
        choice(
          seq("a", "line", "arrives", "as", field("binding", $.identifier)),
          seq("the", "program", "opens"),
          seq("key", field("key", $.string), "is", "pressed"),
          seq(field("port", $.identifier), "arrives"),
          seq(field("widget", $.identifier), "is", choice("submitted", "pressed")),
          seq("an", "item", "is", "chosen", "in", field("widget", $.identifier)),
          seq("a", "command", "fails"),
        ),
      ),

    stream_statement: ($) =>
      seq(
        "stream",
        "from",
        field("source", $.command_target),
        optional($.with_arguments),
      ),

    stream_limit_statement: ($) =>
      seq("take", "the", "first", field("count", $.number), choice("line", "lines")),

    stream_sink_statement: (_) => seq("show", "each", "line"),

    screen_open_statement: ($) =>
      seq("open", "a", "screen", "titled", field("title", $.string)),

    screen_layout_statement: ($) =>
      choice(
        seq("divide", "the", "screen", "into", "two", "columns"),
        seq("place", field("component", $.identifier), "on", "the", choice("left", "right")),
        seq(
          "give",
          field("component", $.identifier),
          field("percent", $.number),
          "percent",
          "of",
          "the",
          "width",
        ),
        seq(
          "connect",
          field("output", $.identifier),
          "from",
          field("source", $.identifier),
          "to",
          field("input", $.identifier),
          "in",
          field("target", $.identifier),
        ),
      ),

    screen_widget_statement: ($) =>
      seq(
        "show",
        "a",
        choice(
          "heading",
          seq("text", "field"),
          "list",
          "table",
          seq("text", "panel"),
          "badge",
          "button",
          seq("line", "chart"),
          seq("bar", "chart"),
        ),
        "named",
        field("name", $.identifier),
        optional(
          choice(
            seq("with", "text", $.string),
            seq("with", "value", $.string),
            seq("labelled", $.string),
            seq("with", "key", $.string),
          ),
        ),
      ),

    screen_widget_detail: ($) =>
      choice(
        seq("include", $.string),
        seq("column", $.string, "from", $.string),
        seq("label", "each", "bar", "from", $.string),
        seq("size", "each", "bar", "from", $.string),
        seq("label", "bar", "values", "with", $.string),
        seq("give", field("widget", $.identifier), field("rows", $.number), "rows"),
        seq(
          "label",
          "the",
          choice("horizontal", "vertical"),
          "axis",
          "of",
          field("widget", $.identifier),
          $.string,
        ),
      ),

    screen_action_statement: ($) =>
      choice(
        seq("close", "the", "screen"),
        seq("press", field("widget", $.identifier)),
        seq(
          "show",
          choice("JSON", seq("the", "result")),
          "as",
          choice("rows", "bars"),
          "in",
          field("widget", $.identifier),
        ),
        seq("show", "field", $.string, "in", field("widget", $.identifier)),
        seq("add", "field", $.string, "to", field("widget", $.identifier)),
        seq("send", $.screen_value, "as", field("port", $.identifier)),
        seq("show", $.screen_value, "in", field("widget", $.identifier)),
      ),

    screen_value: ($) =>
      choice(
        $.string,
        seq("the", "value", "of", $.identifier),
        seq("that", "item"),
        seq("the", "result"),
        seq("the", "error"),
        seq("its", "error"),
      ),

    flow_statement: ($) =>
      choice(
        "break",
        "continue",
        seq("return", optional($._value)),
        seq("exit", "with", "status", field("status", $.number)),
        seq(
          "fail",
          "with",
          "message",
          field("message", $.string),
          optional(seq("and", "status", field("status", $.number))),
        ),
      ),

    graph_block: ($) =>
      seq(
        "graph",
        field("name", $.graph_identifier),
        repeat1("\n"),
        repeat(seq($._graph_statement, repeat1("\n"))),
        "end",
        "graph",
      ),

    _graph_statement: ($) =>
      choice(
        $.graph_run_statement,
        $.graph_every_statement,
        $.graph_listen_statement,
        $.graph_render_statement,
        $.graph_stream_statement,
        $.graph_stream_stage,
        $.stream_limit_statement,
        $.stream_sink_statement,
        $.graph_emit_statement,
        $.graph_bind_statement,
      ),

    graph_run_statement: ($) =>
      seq(
        "run",
        field("target", $.command_target),
        optional($.with_arguments),
        "as",
        field("node", $.graph_identifier),
      ),

    graph_every_statement: ($) =>
      seq(
        "every",
        field("interval", $.number),
        field("unit", $.time_unit),
        "as",
        field("node", $.graph_identifier),
      ),

    graph_listen_statement: ($) =>
      seq(
        "listen",
        "to",
        field("target", choice("stdin", $.command_target)),
        optional($.with_arguments),
        "as",
        field("node", $.graph_identifier),
      ),

    graph_render_statement: ($) =>
      seq(
        "render",
        field("component", $.render_target),
        optional(seq("with", "properties", $.record)),
        "as",
        field("node", $.graph_identifier),
      ),

    render_target: (_) => token(/[A-Za-z_][A-Za-z0-9_-]*:[A-Za-z_][A-Za-z0-9_-]*/),

    graph_stream_statement: ($) =>
      seq(
        "stream",
        "from",
        field("source", $.command_target),
        optional($.with_arguments),
        "as",
        field("node", $.graph_identifier),
      ),

    graph_stream_stage: ($) =>
      seq(
        "pipe",
        "to",
        field("target", $.command_target),
        optional($.with_arguments),
      ),

    graph_emit_statement: ($) =>
      seq(
        "emit",
        "result",
        "from",
        field("node", $.graph_identifier),
        "to",
        field("port", $.graph_identifier),
      ),

    graph_bind_statement: ($) =>
      seq(
        "bind",
        $.port_ref,
        "to",
        $.port_ref,
        optional(
          seq(
            "with",
            "capacity",
            field("capacity", $.number),
            optional(
              choice(
                "lossless",
                seq("drop", "newest"),
                seq("drop", "oldest"),
                "latest",
              ),
            ),
          ),
        ),
      ),

    port_ref: ($) =>
      seq(
        field("node", $.graph_identifier),
        token.immediate("."),
        field("port", $.graph_identifier),
      ),

    graph_identifier: (_) => /[A-Za-z_][A-Za-z0-9_-]*/,

    _value: ($) =>
      choice(
        $.string,
        $.number,
        $.boolean,
        $.null,
        $.list,
        $.record,
        $.identifier,
      ),

    list: ($) =>
      seq(
        "[",
        optional(
          seq(
            repeat("\n"),
            $._value,
            repeat(seq(",", repeat("\n"), $._value)),
            repeat("\n"),
          ),
        ),
        "]",
      ),

    record: ($) =>
      seq(
        "{",
        optional(
          seq(
            repeat("\n"),
            $.record_pair,
            repeat(seq(",", repeat("\n"), $.record_pair)),
            repeat("\n"),
          ),
        ),
        "}",
      ),

    record_pair: ($) =>
      seq(field("key", $.string), ":", field("value", $._value)),

    raw_string: (_) =>
      token(seq('"""', /([^"]|"[^"]|""[^"])*/, '"""')),

    string: (_) =>
      token(seq('"', repeat(choice(/[^"\\\n]/, /\\./)), '"')),

    number: (_) => token(/-?\d+(?:\.\d+)?/),

    boolean: (_) => choice("true", "false"),

    null: (_) => "null",

    identifier: (_) => /[A-Za-z_][A-Za-z0-9_]*/,
  },
});
