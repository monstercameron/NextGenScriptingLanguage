//! Issue #442: the Lua config subset encodes and decodes data only. Round trips must be
//! exact, and anything that is code, a variable, a long bracket or an ambiguous table
//! must be refused with a line and column.

use flow::applets::{execute_in_cwd, AppletErrorKind};
use flow::contracts::effect_category;
use flow::lua_config::{
    decode, decode_call, decode_literal, encode, encode_call, encode_literal,
    read_simple_assignments, render_call_file, MAX_DEPTH,
};
use flow::manifest::Registry;
use serde_json::{json, Map, Number, Value};
use std::fs;
use std::path::Path;

fn round_trip(value: &Value) {
    let text = encode(value).expect("encode");
    let back = decode(&text).unwrap_or_else(|e| panic!("decode of {text} failed: {e}"));
    assert_eq!(&back, value, "encoded as {text}");
}

#[test]
fn tricky_strings_round_trip() {
    let samples = [
        "plain",
        "say \"hi\"",
        "back\\slash",
        "line\nbreak\r\n",
        "tab\tand\u{0b}\u{0c}",
        "nul\0byte",
        "]] close bracket",
        "[[open long",
        "--[[ looks like a comment",
        "'single' and \"double\"",
        "héllo wörld ✓ 日本語 🦀",
        "\u{7f}\u{1b}[0m",
        "",
    ];
    for s in samples {
        round_trip(&Value::String(s.to_string()));
    }
}

#[test]
fn string_encoding_uses_decimal_escapes() {
    assert_eq!(encode(&json!("a\"b")).unwrap(), "\"a\\034b\"");
    assert_eq!(encode(&json!("a\\b")).unwrap(), "\"a\\092b\"");
    assert_eq!(encode(&json!("x\ny")).unwrap(), "\"x\\010y\"");
    assert_eq!(encode(&json!("\0")).unwrap(), "\"\\000\"");
    assert_eq!(encode(&json!("é")).unwrap(), "\"\\195\\169\"");
    assert_eq!(encode(&json!("]]")).unwrap(), "\"]]\"");
}

#[test]
fn scalars_and_numbers_round_trip() {
    for v in [
        Value::Null,
        json!(true),
        json!(false),
        json!(0),
        json!(-1),
        json!(i64::MIN),
        json!(i64::MAX),
        json!(1.0),
        json!(-0.5),
        json!(1e300),
        json!(1e-7),
        json!(f64::MIN_POSITIVE),
        json!(123456.789),
    ] {
        round_trip(&v);
    }
    assert_eq!(encode(&json!(1.0)).unwrap(), "1.0");
    assert_eq!(decode("1e2").unwrap(), json!(100.0));
    assert!(decode("1e2").unwrap().as_f64().is_some());
}

#[test]
fn integer_out_of_range_is_refused_on_encode_and_decode() {
    assert!(encode(&json!(u64::MAX)).is_err());
    assert!(decode("9223372036854775808").is_err());
    assert!(decode("1e400").is_err());
}

#[test]
fn nested_values_round_trip() {
    round_trip(&json!({
        "list": [1, 2.5, -3, true, null, "x"],
        "nested": { "deep": [{ "k": "v" }, [[1]]] },
        "end": { "function": 1, "and": 2, "nil": 3 },
        "odd key ]]\"\\": "value",
        "": "empty key",
        "emoji 🦀": ["ok"]
    }));
}

#[test]
fn encoding_is_deterministic_and_bracketed() {
    assert_eq!(
        encode(&json!({ "b": 1, "a": 2 })).unwrap(),
        "{ [\"a\"] = 2, [\"b\"] = 1 }"
    );
    assert_eq!(encode(&json!([1, "x", null])).unwrap(), "{ 1, \"x\", nil }");
    assert_eq!(encode(&json!({})).unwrap(), "{}");
}

#[test]
fn empty_array_documents_its_limit() {
    // `{}` is one form for both; it decodes as an empty record.
    assert_eq!(encode(&json!([])).unwrap(), "{}");
    assert_eq!(decode("{}").unwrap(), json!({}));
}

#[test]
fn generated_values_round_trip() {
    // Deterministic xorshift generator; no external dependency.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }
    const CHARS: &[char] = &[
        'a', 'Z', '0', '"', '\\', ' ', '\n', '\r', '\t', '\0', '\u{7f}', 'é', '日', ']', '[', '=',
        '-', ',', ';', '{', '}', '\'', '✓', '🦀',
    ];
    fn text(rng: &mut Rng) -> String {
        let len = rng.below(9);
        (0..len)
            .map(|_| CHARS[rng.below(CHARS.len() as u64) as usize])
            .collect()
    }
    fn gen(rng: &mut Rng, depth: usize) -> Value {
        let kind = if depth >= 3 {
            rng.below(5)
        } else {
            rng.below(8)
        };
        match kind {
            0 => Value::Null,
            1 => Value::Bool(rng.below(2) == 0),
            2 => json!(rng.next() as i64),
            3 => {
                let f = f64::from_bits(rng.next());
                if f.is_finite() {
                    Value::Number(Number::from_f64(f).unwrap())
                } else {
                    json!(0.5)
                }
            }
            4 => Value::String(text(rng)),
            5 => Value::Array((0..=rng.below(3)).map(|_| gen(rng, depth + 1)).collect()),
            _ => {
                let mut map = serde_json::Map::new();
                for _ in 0..rng.below(4) {
                    map.insert(text(rng), gen(rng, depth + 1));
                }
                Value::Object(map)
            }
        }
    }
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for _ in 0..2000 {
        let v = gen(&mut rng, 0);
        round_trip(&v);
    }
}

#[test]
fn decodes_plain_identifiers_quotes_escapes_and_separators() {
    assert_eq!(
        decode("{ name = \"x\", _under = 1; other = 'it\\'s' }").unwrap(),
        json!({ "name": "x", "_under": 1, "other": "it's" })
    );
    assert_eq!(
        decode("'\\a\\b\\f\\n\\r\\t\\v\\\\\\\"\\''").unwrap(),
        Value::String("\u{7}\u{8}\u{c}\n\r\t\u{b}\\\"'".to_string())
    );
    assert_eq!(decode("{1;2;}").unwrap(), json!([1, 2]));
    assert_eq!(decode("{ 1, 2, }").unwrap(), json!([1, 2]));
    assert_eq!(decode("  nil  ").unwrap(), Value::Null);
}

#[test]
fn comments_are_skipped() {
    assert_eq!(
        decode("-- header\n--[[ block\n]] { a = 1, -- trailing\n b = 2; }").unwrap(),
        json!({ "a": 1, "b": 2 })
    );
}

#[test]
fn hostile_inputs_are_refused() {
    let refused = [
        "os.execute(\"x\")",
        "a = b",
        "{ 1 + 1 }",
        "{ 1 - 1 }",
        "{ 1 } .. \"x\"",
        "\"unterminated",
        "\"a\nb\"",
        "\"a\rb\"",
        "--[[ never closed",
        "1 --[==[ level comment ]==]",
        "[[long]]",
        "{ [[long]] }",
        "{ [==[x]==] = 1 }",
        "{ f() }",
        "function() end",
        "{ a = 1, a = 2 }",
        "{ 1, a = 2 }",
        "{ a = 1, 2 }",
        "{ 1 2 }",
        "{ , }",
        "{ 1,, 2 }",
        "{ [1] = \"x\" }",
        "{ [true] = 1 }",
        "{ end = 1 }",
        "{ nil = 1 }",
        "{ [\"a\" = 1 }",
        "0x10",
        "1.",
        ".5",
        "1..2",
        "\"\\x41\"",
        "\"\\300\"",
        "\"\\q\"",
        "\"\\u{41}\"",
        "x",
        "and",
        "\"a\" \"b\"",
        "{ 1 ",
        "{ \"a\" ",
        "\"\\ddd\"",
    ];
    for src in refused {
        assert!(decode(src).is_err(), "should refuse {src:?}");
    }
}

#[test]
fn refusals_report_line_and_column() {
    let err = decode("{\n  1,\n  a = 2\n}").unwrap_err();
    assert_eq!((err.line, err.column), (3, 3), "{err}");
    assert!(err.message.contains("mix"), "{err}");

    let err = decode("{ 1 + 1 }").unwrap_err();
    assert_eq!((err.line, err.column), (1, 5), "{err}");

    let err = decode("{ a = 1, a = 2 }").unwrap_err();
    assert!(err.message.contains("duplicate"), "{err}");
}

#[test]
fn mixed_tables_are_refused_not_guessed() {
    assert!(decode("{ 1, [\"a\"] = 2 }").is_err());
    assert!(decode("{ [\"a\"] = 2, 1 }").is_err());
}

#[test]
fn nesting_limit_is_enforced_on_both_sides() {
    let ok_depth = "{".repeat(MAX_DEPTH) + &"}".repeat(MAX_DEPTH);
    assert!(decode(&ok_depth).is_ok());
    let too_deep = "{".repeat(MAX_DEPTH + 1) + &"}".repeat(MAX_DEPTH + 1);
    assert!(decode(&too_deep).is_err());

    let mut v = json!(1);
    for _ in 0..MAX_DEPTH {
        v = Value::Array(vec![v]);
    }
    assert!(encode(&v).is_ok());
    v = Value::Array(vec![v]);
    assert!(encode(&v).is_err());
}

#[test]
fn call_file_round_trips_with_tricky_arguments() {
    let args = json!({
        "workspace": "name with \"quote\" and \\backslash",
        "mode": "tile",
        "note": "line\nbreak ]] \u{1f980}"
    });
    let text = encode_call("o.workspace_mode", &args).unwrap();
    assert!(text.starts_with("o.workspace_mode({ "), "{text}");
    let call = decode_call(&text).unwrap();
    assert_eq!(call.function, "o.workspace_mode");
    assert_eq!(call.args, args);
}

#[test]
fn call_file_reads_omarchy_shape_and_refuses_other_calls() {
    let call = decode_call("o.workspace_mode({ workspace = \"1\", mode = \"tile\" })\n").unwrap();
    assert_eq!(call.function, "o.workspace_mode");
    assert_eq!(call.args, json!({ "workspace": "1", "mode": "tile" }));

    let call = decode_call("-- note\no.f({}); ").unwrap();
    assert_eq!(call.args, json!({}));

    let refused = [
        "os.execute(\"x\")",
        "os.execute({ a = 1 }) os.execute({ b = 2 })",
        "a = b",
        "o:method({})",
        "o.f({1, 2})",
        "o.f({ a = 1 }) .. \"x\"",
        "o.f{ a = 1 }",
        "o..f({})",
        "o.end({})",
        "{ a = 1 }",
    ];
    for src in refused {
        assert!(decode_call(src).is_err(), "should refuse {src:?}");
    }
}

#[test]
fn call_encoder_refuses_bad_names_and_non_records() {
    assert!(encode_call("o.end", &json!({})).is_err());
    assert!(encode_call("o:f", &json!({})).is_err());
    assert!(encode_call("o.1x", &json!({})).is_err());
    assert!(encode_call("o.f", &json!([1])).is_err());
    assert!(encode_call("o.f", &json!("x")).is_err());
}

#[test]
fn encode_error_names_the_path() {
    let err = encode(&json!({ "hosts": [1, u64::MAX] })).unwrap_err();
    assert!(err.path.contains("hosts"), "{err}");
}

#[test]
fn long_bracket_strings_follow_lua_5_4_rules() {
    assert_eq!(decode_literal("[[hello]]").unwrap(), json!("hello"));
    assert_eq!(decode_literal("[[\nhello]]").unwrap(), json!("hello"));
    assert_eq!(decode_literal("[[\r\nhello]]").unwrap(), json!("hello"));
    assert_eq!(decode_literal("[[\n\rhello]]").unwrap(), json!("hello"));
    assert_eq!(decode_literal("[[\rhello]]").unwrap(), json!("hello"));
    assert_eq!(decode_literal("[[\n\nhello]]").unwrap(), json!("\nhello"));
    assert_eq!(
        decode_literal("[[\r\na\r\nb\rc\n\rd]]").unwrap(),
        json!("a\nb\nc\nd")
    );
    assert_eq!(decode_literal("[=[a]]b\nc]=]").unwrap(), json!("a]]b\nc"));
    assert_eq!(
        decode_literal("[==[a]=]b]]c]==]").unwrap(),
        json!("a]=]b]]c")
    );
    // Backslashes and quotes are literal inside long brackets.
    assert_eq!(
        decode_literal(r#"[[say "hi" \n literal]]"#).unwrap(),
        json!(r#"say "hi" \n literal"#)
    );
    // Long block comments and long-bracket table keys.
    assert_eq!(
        decode_literal("--[==[ comment with ]] inside ]==] { [ [[a]] ] = [[b]] }").unwrap(),
        json!({ "a": "b" })
    );
    assert_eq!(
        decode_literal("{ [[x]], [=[y]=] }").unwrap(),
        json!(["x", "y"])
    );

    // Invalid forms.
    assert!(decode_literal("[[unterminated").is_err());
    assert!(decode_literal("[=[wrong close]]").is_err());
    assert!(decode_literal("{ [[k]] = 1 }").is_err());
    // Strict `decode` remains backwards-compatible and rejects long brackets.
    assert!(decode("[[hello]]").is_err());
    assert!(decode("1 --[=[ note ]=]").is_err());
}

#[test]
fn encode_literal_uses_long_brackets_when_needed_and_round_trips() {
    assert_eq!(encode_literal(&json!("plain")).unwrap(), "\"plain\"");
    assert_eq!(
        encode_literal(&json!("name with \"quote\" and \\backslash")).unwrap(),
        "[[name with \"quote\" and \\backslash]]"
    );
    assert_eq!(encode_literal(&json!("a\nb")).unwrap(), "[[a\nb]]");
    assert_eq!(encode_literal(&json!("\n\"q\"")).unwrap(), "[[\n\n\"q\"]]");
    assert_eq!(encode_literal(&json!("a\n]]b")).unwrap(), "[=[a\n]]b]=]");
    assert_eq!(encode_literal(&json!("a\n]")).unwrap(), "[=[a\n]]=]");
    // Control bytes, CR, and non-ASCII stay decimal-escaped for lossless round-trip.
    assert_eq!(encode_literal(&json!("a\rb")).unwrap(), "\"a\\013b\"");
    assert_eq!(encode_literal(&json!("a\0b")).unwrap(), "\"a\\000b\"");
    assert_eq!(
        encode_literal(&json!("héllo\n")).unwrap(),
        "\"h\\195\\169llo\\010\""
    );

    let samples = [
        "plain",
        "name with \"quote\" and \\backslash",
        "line1\nline2",
        "\nleading",
        "ends with ]",
        "contains ]] and ]=]",
        "a]]]=]b\n",
        "crlf\r\nkept",
        "nul\0byte",
        "unicode ✓ 🦀\n",
        "",
    ];
    for sample in samples {
        let value = Value::String(sample.to_string());
        let encoded = encode_literal(&value).unwrap();
        let decoded = decode_literal(&encoded)
            .unwrap_or_else(|e| panic!("failed to decode {encoded:?}: {e}"));
        assert_eq!(decoded, value, "sample={sample:?} encoded={encoded:?}");
    }
}

#[test]
fn render_call_file_validates_function_and_round_trips_tricky_workspace() {
    let args = json!({
        "workspace": "ws \"one\" \\ two\nline]]",
        "mode": "tile",
    });
    let rendered = render_call_file("o.workspace_mode", &args).unwrap();
    assert!(rendered.starts_with("o.workspace_mode({ "), "{rendered}");
    assert!(rendered.ends_with(")\n"), "{rendered}");
    assert!(
        rendered.contains("[=[ws \"one\" \\ two\nline]]]=]"),
        "{rendered}"
    );

    let call = decode_call(&rendered).unwrap();
    assert_eq!(call.function, "o.workspace_mode");
    assert_eq!(call.args, args);

    for bad in [
        "",
        ".f",
        "f.",
        "o..f",
        "o:f",
        "o.end",
        "o.1x",
        "o.f()",
        "o.f; os.execute('x')",
        "o. f",
    ] {
        assert!(
            render_call_file(bad, &json!({})).is_err(),
            "should reject function path {bad:?}"
        );
    }
    assert!(render_call_file("o.f", &json!([1, 2])).is_err());
    assert!(render_call_file("o.f", &json!("text")).is_err());
}

#[test]
fn read_simple_assignments_extracts_bindings_and_refuses_code() {
    assert_eq!(read_simple_assignments("").unwrap(), json!({}));
    assert_eq!(
        read_simple_assignments("-- comment only\n--[[ block ]]\n").unwrap(),
        json!({})
    );

    let src = r#"
-- Hyprland settings
local mode = "tile"
gaps = 8;
enabled = true
ratio = 1.5
note = [[
hello
world
]]
nested = { a = 1, b = { "x", "y" } }
localx = 'kept'
"#;
    assert_eq!(
        read_simple_assignments(src).unwrap(),
        json!({
            "mode": "tile",
            "gaps": 8,
            "enabled": true,
            "ratio": 1.5,
            "note": "hello\nworld\n",
            "nested": { "a": 1, "b": ["x", "y"] },
            "localx": "kept"
        })
    );

    for bad in [
        "local a = 1\nlocal a = 2",
        "local a = 1\na = 2",
        "local = 1",
        "local end = 1",
        "local function f() end",
        "a == 1",
        "os.execute(\"x\")",
        "x = foo()",
        "x = 1 + 1",
        "return { a = 1 }",
        "if true then x = 1 end",
    ] {
        assert!(
            read_simple_assignments(bad).is_err(),
            "should refuse {bad:?}"
        );
    }
}

fn as_args(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

#[test]
fn lua_literal_call_file_and_read_simple_applets() {
    let dir = tempfile::tempdir().unwrap();

    // lua.literal
    let lit = execute_in_cwd(
        "lua.literal",
        &as_args(json!({ "value": "say \"hi\"\n\\ok" })),
        &[],
        dir.path(),
    )
    .unwrap();
    assert_eq!(lit, json!("[[say \"hi\"\n\\ok]]"));

    // lua.call_file write + idempotency
    let workspace = "ws \"quote\" \\ slash\nline2";
    let call_args = as_args(json!({
        "path": "modes.lua",
        "function": "o.workspace_mode",
        "args": {
            "workspace": workspace,
            "mode": "tile",
        }
    }));
    let first = execute_in_cwd("lua.call_file", &call_args, &[], dir.path()).unwrap();
    assert_eq!(first, json!({ "changed": true, "path": "modes.lua" }));
    let second = execute_in_cwd("lua.call_file", &call_args, &[], dir.path()).unwrap();
    assert_eq!(second, json!({ "changed": false, "path": "modes.lua" }));

    // lua.read_simple reads the written call file back intact.
    let read_call = execute_in_cwd(
        "lua.read_simple",
        &as_args(json!({ "path": "modes.lua" })),
        &[],
        dir.path(),
    )
    .unwrap();
    assert_eq!(
        read_call,
        json!({
            "function": "o.workspace_mode",
            "args": {
                "workspace": workspace,
                "mode": "tile",
            }
        })
    );

    // lua.read_simple reads top-level assignments from file and inline text.
    let settings = dir.path().join("settings.lua");
    fs::write(&settings, "local mode = 'tile'\ngaps = 12\n").unwrap();
    let from_file = execute_in_cwd(
        "lua.read_simple",
        &as_args(json!({ "path": settings })),
        &[],
        dir.path(),
    )
    .unwrap();
    assert_eq!(from_file, json!({ "mode": "tile", "gaps": 12 }));

    let from_text = execute_in_cwd(
        "lua.read_simple",
        &as_args(json!({ "text": "local title = [[\nhello\n]]\n" })),
        &[],
        dir.path(),
    )
    .unwrap();
    assert_eq!(from_text, json!({ "title": "hello\n" }));

    // Refusals.
    assert!(execute_in_cwd(
        "lua.call_file",
        &as_args(json!({ "path": "bad.lua", "function": "o:exec", "args": {} })),
        &[],
        dir.path(),
    )
    .is_err());
    assert!(execute_in_cwd(
        "lua.call_file",
        &as_args(json!({ "path": "bad.lua", "function": "o.f", "args": [1] })),
        &[],
        dir.path(),
    )
    .is_err());
    let missing_err = execute_in_cwd(
        "lua.read_simple",
        &as_args(json!({ "path": "does-not-exist.lua" })),
        &[],
        dir.path(),
    )
    .unwrap_err();
    assert_eq!(missing_err.kind, AppletErrorKind::Absence);
    assert!(execute_in_cwd("lua.read_simple", &as_args(json!({})), &[], dir.path()).is_err());
    assert!(execute_in_cwd(
        "lua.read_simple",
        &as_args(json!({ "path": "modes.lua", "text": "a = 1" })),
        &[],
        dir.path(),
    )
    .is_err());
    assert!(execute_in_cwd(
        "lua.read_simple",
        &as_args(json!({ "text": "os.execute('x')" })),
        &[],
        dir.path(),
    )
    .is_err());

    #[cfg(unix)]
    {
        let target = dir.path().join("real.lua");
        let link = dir.path().join("link.lua");
        fs::write(&target, "keep\n").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let err = execute_in_cwd(
            "lua.call_file",
            &as_args(json!({
                "path": "link.lua",
                "function": "o.workspace_mode",
                "args": { "mode": "tile" }
            })),
            &[],
            dir.path(),
        )
        .unwrap_err();
        assert!(err.message.contains("symlink"), "{err}");
        assert_eq!(fs::read_to_string(&target).unwrap(), "keep\n");
    }
}

#[test]
fn lua_manifests_are_valid_and_complete() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
    let files = [
        "core.lua_encode.json",
        "core.lua_decode.json",
        "core.lua_literal.json",
        "core.lua_call_file.json",
        "core.lua_read_simple.json",
    ];
    let mut sources = Vec::with_capacity(files.len());
    for file in files {
        let raw = fs::read_to_string(manifest_dir.join(file))
            .unwrap_or_else(|e| panic!("failed to read {file}: {e}"));
        let parsed: Value =
            serde_json::from_str(&raw).unwrap_or_else(|e| panic!("invalid JSON in {file}: {e}"));

        let params = parsed["parameters"].as_object().expect("parameters object");
        let inputs = parsed["contract"]["ports"]["inputs"]
            .as_object()
            .expect("contract.ports.inputs object");
        assert_eq!(
            params.len(),
            inputs.len(),
            "{file}: inputs must match parameters 1:1"
        );
        for (name, param) in params {
            assert!(
                inputs.contains_key(name),
                "{file}: missing input port {name}"
            );
            let desc = param["description"].as_str().unwrap_or_default();
            assert!(
                !desc.trim().is_empty(),
                "{file}: empty description for {name}"
            );
            assert_ne!(
                param["type"].as_str(),
                Some("text"),
                "{file}: parameter {name} must use \"string\", not \"text\""
            );
        }

        let effects = parsed["contract"]["effects"]
            .as_array()
            .expect("contract.effects array");
        for effect in effects {
            let name = effect.as_str().expect("effect string");
            assert_ne!(
                effect_category(name),
                "undeclared",
                "{file}: effect {name} is undeclared"
            );
        }

        assert_eq!(
            parsed["contract"]["output"]["type"],
            parsed["contract"]["ports"]["outputs"]["value"]["schema"]["type"],
            "{file}: output type mismatch"
        );
        let phrases = parsed["phrases"].as_array().expect("phrases array");
        assert!(!phrases.is_empty(), "{file}: phrases must be non-empty");
        let examples = parsed["examples"].as_array().expect("examples array");
        assert_eq!(examples.len(), 1, "{file}: expected exactly 1 example");

        sources.push(raw);
    }

    let registry =
        Registry::from_sources(&sources).expect("manifests must pass Registry validation");
    for name in [
        "lua.encode",
        "lua.decode",
        "lua.literal",
        "lua.call_file",
        "lua.read_simple",
    ] {
        assert!(registry.resolve(name).is_ok(), "missing {name} in registry");
    }
}
