//! Tests for issue #306: bounded linear-time regex and glob applets.

use flow::applets::{
    execute, execute_with_context, AppletError, AppletErrorKind, ExecutionBudgetExceeded,
    ExecutionContext,
};
use flow::manifest::Registry;
use serde_json::{json, Map, Value};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

fn run(operation: &str, args: Value, input: &[u8]) -> Result<Value, AppletError> {
    let map: Map<String, Value> = args.as_object().cloned().unwrap_or_default();
    execute(operation, &map, input)
}

#[test]
fn regex_match_forty_plus_pattern_parity_table() {
    // (pattern, text, flags, expected_match, expected_offset)
    let cases: &[(&str, &str, &str, Option<&str>, Option<(usize, usize)>)] = &[
        (r"^\d+$", "12345", "", Some("12345"), Some((0, 5))),
        (r"^\d+$", "123a5", "", None, None),
        (r"^-?[0-9]+$", "-42", "", Some("-42"), Some((0, 3))),
        (r"^-?[0-9]+$", "-0042", "", Some("-0042"), Some((0, 5))),
        (r"^-?[0-9]+$", "42\n", "", None, None),
        (r"^-?[0-9]+$", " 42 ", "", None, None),
        (
            r"^#[0-9A-Fa-f]{6}$",
            "#0fa0FF",
            "",
            Some("#0fa0FF"),
            Some((0, 7)),
        ),
        (r"^#[0-9A-Fa-f]{6}$", "#12345", "", None, None),
        (
            r"^([0-9A-Fa-f]{2}:){5}[0-9A-Fa-f]{2}$",
            "AA:BB:CC:11:22:33",
            "",
            Some("AA:BB:CC:11:22:33"),
            Some((0, 17)),
        ),
        (
            r"\bfoo\b",
            "bar foobar foo baz",
            "",
            Some("foo"),
            Some((11, 14)),
        ),
        (r"\Bfoo\B", "xfooy", "", Some("foo"), Some((1, 4))),
        (r"\Bfoo\B", " foo ", "", None, None),
        (r"a|ab", "ab", "", Some("a"), Some((0, 1))),
        (r"b|ab", "ab", "", Some("ab"), Some((0, 2))),
        (r"a+?", "aaa", "", Some("a"), Some((0, 1))),
        (r"a+", "aaa", "", Some("aaa"), Some((0, 3))),
        (r"a??", "a", "", Some(""), Some((0, 0))),
        (r"a{2,4}", "aaaaa", "", Some("aaaa"), Some((0, 4))),
        (r"a{2,4}?", "aaaaa", "", Some("aa"), Some((0, 2))),
        (r"a{3}", "aa", "", None, None),
        (r"a{2,}", "aaa", "", Some("aaa"), Some((0, 3))),
        (r"(?i)hello", "HeLLo", "", Some("HeLLo"), Some((0, 5))),
        (r"hello", "HeLLo", "i", Some("HeLLo"), Some((0, 5))),
        (r"(?i:ab)c", "ABc", "", Some("ABc"), Some((0, 3))),
        (r"(?i:ab)c", "ABC", "", None, None),
        (r"((?i)a)b", "Ab", "", Some("Ab"), Some((0, 2))),
        (r"((?i)a)b", "AB", "", None, None),
        (r"(?m)^bar$", "foo\nbar\nbaz", "", Some("bar"), Some((4, 7))),
        (r"^bar$", "foo\nbar\nbaz", "m", Some("bar"), Some((4, 7))),
        (r"(?s)a.b", "a\nb", "", Some("a\nb"), Some((0, 3))),
        (r"a.b", "a\nb", "s", Some("a\nb"), Some((0, 3))),
        (r"a.b", "a\nb", "", None, None),
        (r"\Aabc", "abc", "", Some("abc"), Some((0, 3))),
        (r"\Abar", "foo\nbar", "m", None, None),
        (r"bar\z", "foo\nbar", "", Some("bar"), Some((4, 7))),
        (r"bar\z", "bar\nfoo", "m", None, None),
        (r"[^a-z]+", "abc123def", "", Some("123"), Some((3, 6))),
        (r"[]a]", "]", "", Some("]"), Some((0, 1))),
        (r"[-a]", "-", "", Some("-"), Some((0, 1))),
        (r"[a-]", "-", "", Some("-"), Some((0, 1))),
        (r"[\d]+", "xy987z", "", Some("987"), Some((2, 5))),
        (r"\s+", "a \t\nb", "", Some(" \t\n"), Some((1, 4))),
        (r"\S+", "  hi  ", "", Some("hi"), Some((2, 4))),
        (r"\D+", "123ab45", "", Some("ab"), Some((3, 5))),
        (r"\W+", "ab--cd", "", Some("--"), Some((2, 4))),
        (r"\w+", "!!foo_1!!", "", Some("foo_1"), Some((2, 7))),
        ("café", "un café!", "", Some("café"), Some((3, 8))),
        ("(?i)café", "CAFÉ", "", Some("CAFÉ"), Some((0, 5))),
        ("😀+", "a😀😀b", "", Some("😀😀"), Some((1, 9))),
        ("", "abc", "", Some(""), Some((0, 0))),
        ("^$", "", "", Some(""), Some((0, 0))),
        ("a*", "bbb", "", Some(""), Some((0, 0))),
        ("x{foo}", "x{foo}", "", Some("x{foo}"), Some((0, 6))),
        (r"\x41\u0042\u{43}", "ABC", "", Some("ABC"), Some((0, 3))),
        (r"(?:foo|bar)+", "barfoo!", "", Some("barfoo"), Some((0, 6))),
    ];

    assert!(cases.len() >= 40);
    for &(pattern, text, flags, expected_match, expected_offset) in cases {
        let mut args = json!({
            "pattern": pattern,
            "text": text,
        });
        if !flags.is_empty() {
            args["flags"] = json!(flags);
        }
        let result = run("text.regex_match", args, &[])
            .unwrap_or_else(|e| panic!("pattern={pattern:?} text={text:?} flags={flags:?}: {e}"));
        match (expected_match, expected_offset) {
            (Some(matched), Some((start, end))) => {
                assert_eq!(
                    result["matches"],
                    json!(true),
                    "pattern={pattern:?} text={text:?} flags={flags:?}"
                );
                assert_eq!(
                    result["groups"][0],
                    json!(matched),
                    "pattern={pattern:?} text={text:?} flags={flags:?}"
                );
                assert_eq!(
                    result["offsets"][0],
                    json!([start, end]),
                    "pattern={pattern:?} text={text:?} flags={flags:?}"
                );
            }
            (None, None) => {
                assert_eq!(
                    result,
                    json!({
                        "matches": false,
                        "groups": [],
                        "named_groups": {},
                        "offsets": [],
                    }),
                    "pattern={pattern:?} text={text:?} flags={flags:?}"
                );
            }
            _ => unreachable!(),
        }
    }
}

#[test]
fn regex_match_captures_named_optional_and_stdin() {
    let region = run(
        "text.regex_match",
        json!({
            "pattern": r"^(?P<x>-?\d+),(?<y>-?\d+)\s+(?P<w>\d+)x(\d+)$",
        }),
        b"10,20 1920x1080",
    )
    .unwrap();
    assert_eq!(region["matches"], json!(true));
    assert_eq!(
        region["groups"],
        json!(["10,20 1920x1080", "10", "20", "1920", "1080"])
    );
    assert_eq!(
        region["named_groups"],
        json!({"x": "10", "y": "20", "w": "1920"})
    );
    assert_eq!(
        region["offsets"],
        json!([[0, 15], [0, 2], [3, 5], [6, 10], [11, 15]])
    );

    let optional = run(
        "text.regex_match",
        json!({
            "pattern": r"(a)|(b)",
            "text": "a",
        }),
        &[],
    )
    .unwrap();
    assert_eq!(
        optional,
        json!({
            "matches": true,
            "groups": ["a", "a", null],
            "named_groups": {},
            "offsets": [[0, 1], [0, 1], null],
        })
    );
}

#[test]
fn regex_replace_split_and_find_all_cover_templates_limits_and_unicode() {
    assert_eq!(
        run(
            "text.regex_replace",
            json!({
                "pattern": r"[0-9]+",
                "replacement": "N",
                "text": "abc 123 def 45",
            }),
            &[]
        )
        .unwrap(),
        json!("abc N def N")
    );
    assert_eq!(
        run(
            "text.regex_replace",
            json!({
                "pattern": r"[0-9]+",
                "replacement": "N",
                "text": "abc 123 def 45",
                "all": false,
            }),
            &[]
        )
        .unwrap(),
        json!("abc N def 45")
    );
    assert_eq!(
        run(
            "text.regex_replace",
            json!({
                "pattern": r"(?P<k>\w+)=(\w+)",
                "replacement": "${k}:$2 ($$0=$&)",
                "text": "a=1 b=2",
            }),
            &[]
        )
        .unwrap(),
        json!("a:1 ($0=a=1) b:2 ($0=b=2)")
    );
    assert_eq!(
        run(
            "text.regex_replace",
            json!({
                "pattern": r"\n+$",
                "replacement": "",
                "text": "hello\n\n",
            }),
            &[]
        )
        .unwrap(),
        json!("hello")
    );

    assert_eq!(
        run(
            "text.regex_split",
            json!({"pattern": "[,;]", "text": "a,b;c"}),
            &[]
        )
        .unwrap(),
        json!(["a", "b", "c"])
    );
    assert_eq!(
        run(
            "text.regex_split",
            json!({"pattern": "[,;]", "text": "a,b;c,d", "limit": 2}),
            &[]
        )
        .unwrap(),
        json!(["a", "b;c,d"])
    );
    assert_eq!(
        run("text.regex_split", json!({"pattern": ",", "text": ""}), &[]).unwrap(),
        json!([""])
    );
    assert_eq!(
        run(
            "text.regex_split",
            json!({"pattern": "", "text": "ab"}),
            &[]
        )
        .unwrap(),
        json!(["", "a", "b", ""])
    );

    assert_eq!(
        run(
            "text.regex_find_all",
            json!({"pattern": r"(\w+)", "text": "one two three", "limit": 2}),
            &[]
        )
        .unwrap(),
        json!([
            {"match": "one", "start": 0, "end": 3, "groups": ["one", "one"], "named_groups": {}},
            {"match": "two", "start": 4, "end": 7, "groups": ["two", "two"], "named_groups": {}}
        ])
    );
    assert_eq!(
        run(
            "text.regex_find_all",
            json!({"pattern": "a*", "text": "ab"}),
            &[]
        )
        .unwrap(),
        json!([
            {"match": "a", "start": 0, "end": 1, "groups": ["a"], "named_groups": {}},
            {"match": "", "start": 2, "end": 2, "groups": [""], "named_groups": {}}
        ])
    );
}

#[test]
fn glob_match_supports_shell_wildcards_classes_escapes_and_case_folding() {
    let cases = [
        ("monitoradded>>*", "monitoradded>>DP-1", true, true),
        ("monitoradded>>*", "workspace>>2", true, false),
        ("*glob*", "prefix-glob-suffix", true, true),
        ("*.png", "dir/sub/photo.PNG", false, true),
        ("*.png", "dir/sub/photo.PNG", true, false),
        ("file?.log", "fileé.log", true, true),
        ("file[0-9].log", "file7.log", true, true),
        ("file[!0-9].log", "filex.log", true, true),
        ("file[^0-9].log", "file7.log", true, false),
        (r"a\*b\?c", "a*b?c", true, true),
        (r"a\*b\?c", "axbyc", true, false),
        ("[]]", "]", true, true),
        ("", "", true, true),
        ("*", "", true, true),
    ];
    for (pattern, text, case_sensitive, expected) in cases {
        let actual = run(
            "text.glob_match",
            json!({
                "pattern": pattern,
                "text": text,
                "case_sensitive": case_sensitive,
            }),
            &[],
        )
        .unwrap();
        assert_eq!(
            actual,
            json!(expected),
            "pattern={pattern:?} text={text:?} case_sensitive={case_sensitive}"
        );
    }
    assert!(run(
        "text.glob_match",
        json!({"pattern": "unterminated[abc", "text": "a"}),
        &[]
    )
    .is_err());
}

#[test]
fn pathological_patterns_stay_linear_bounded_and_cancellable() {
    let one_mb = "a".repeat(1_000_000);
    for pattern in ["(a*)*b", "(a+)+b"] {
        let result = run(
            "text.regex_match",
            json!({"pattern": pattern, "text": one_mb}),
            &[],
        )
        .unwrap();
        assert_eq!(result["matches"], json!(false), "pattern={pattern}");
    }

    // Unsupported backtracking/lookaround features and repetition bombs are refused.
    for bad in [
        r"(a)\1",
        r"(?=a)b",
        r"(?!a)b",
        r"(?<=a)b",
        r"(?<!a)b",
        r"(?>a+)b",
        r"a{1000}{1000}",
        r"a{2000}",
    ] {
        assert!(
            run(
                "text.regex_match",
                json!({"pattern": bad, "text": "a"}),
                &[]
            )
            .is_err(),
            "expected refusal for {bad:?}"
        );
    }

    // Cooperative cancellation stops long scans promptly.
    let checks = AtomicUsize::new(0);
    let checkpoint = || {
        if checks.fetch_add(1, Ordering::Relaxed) >= 2 {
            Err(ExecutionBudgetExceeded::Cancelled)
        } else {
            Ok(())
        }
    };
    let context = ExecutionContext::new(&checkpoint);
    let args: Map<String, Value> = json!({"pattern": "(a*)*b", "text": one_mb})
        .as_object()
        .cloned()
        .unwrap();
    let error = execute_with_context("text.regex_match", &args, &[], Path::new("."), &context)
        .expect_err("expected cooperative cancellation");
    assert_eq!(error.kind, AppletErrorKind::Cancelled);
}

#[test]
fn all_five_manifests_are_valid_discoverable_and_cacheable() {
    let sources = [
        include_str!("../manifests/core.text_regex_match.json"),
        include_str!("../manifests/core.text_regex_replace.json"),
        include_str!("../manifests/core.text_regex_split.json"),
        include_str!("../manifests/core.text_regex_find_all.json"),
        include_str!("../manifests/core.text_glob_match.json"),
    ];
    let registry = Registry::from_sources(&sources).expect("manifests must validate");
    for (source, name, keyword) in [
        (sources[0], "text.regex_match", "regex"),
        (sources[1], "text.regex_replace", "regex"),
        (sources[2], "text.regex_split", "regex"),
        (sources[3], "text.regex_find_all", "regex"),
        (sources[4], "text.glob_match", "glob"),
    ] {
        assert!(registry.resolve(name).is_ok(), "missing {name}");
        let raw: Value = serde_json::from_str(source).unwrap();
        assert_eq!(raw["cacheable"], json!(true), "{name}");
        assert_eq!(raw["contract"]["effects"], json!([]), "{name}");
        assert_eq!(
            raw["contract"]["capabilities"],
            json!(["text.transform"]),
            "{name}"
        );
        assert_eq!(raw["examples"].as_array().unwrap().len(), 1, "{name}");
        assert!(
            raw["phrases"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p.as_str().is_some_and(|s| s.contains(keyword))),
            "{name} phrases should mention {keyword}"
        );
    }
}
