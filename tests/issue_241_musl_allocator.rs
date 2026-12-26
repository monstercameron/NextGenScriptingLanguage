use flow::terminal_text::{escape_controls, escape_json_for_terminal};
use serde_json::{json, value::RawValue, Value};
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

/// Candidate external global allocator crates tracked by issue #241.
/// None of these are currently locked in `Cargo.lock`, so enabling one requires
/// an online lockfile update rather than an offline `--locked` build.
const UNVENDORED_GLOBAL_ALLOCATORS: &[&str] = &[
    "mimalloc",
    "libmimalloc-sys",
    "jemalloc",
    "jemallocator",
    "tikv-jemallocator",
    "snmalloc",
    "snmalloc-rs",
    "rpmalloc",
    "talc",
    "wee_alloc",
    "dlmalloc",
];

fn read_manifest_file(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(name);
    fs::read_to_string(&path).unwrap_or_else(|error| panic!("reading {}: {error}", path.display()))
}

fn toml_section_lines<'a>(content: &'a str, header: &str) -> Vec<&'a str> {
    let mut lines = content.lines();
    assert!(
        lines.any(|line| line.trim() == header),
        "missing TOML section {header}"
    );
    lines
        .take_while(|line| !line.trim_start().starts_with('['))
        .collect()
}

fn section_contains(lines: &[&str], expected: &str) -> bool {
    lines.iter().any(|line| line.trim() == expected)
}

fn locked_package_names(cargo_lock: &str) -> BTreeSet<String> {
    cargo_lock
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            let rest = trimmed.strip_prefix("name = \"")?;
            let name = rest.strip_suffix('"')?;
            Some(name.to_owned())
        })
        .collect()
}

fn build_structured_record(index: usize) -> Value {
    json!({
        "id": index,
        "event": "applet.output",
        "ok": index % 5 != 0,
        "retries": (index % 3) as u64,
        "tags": ["musl", "json", "pipeline", format!("shard-{}", index % 8)],
        "meta": {
            "source": "execute",
            "profile": "static",
            "message": format!("processed record {index} cleanly"),
            "error": Value::Null,
        }
    })
}

#[test]
fn cargo_toml_documents_musl_min_profile_and_allocator_status() {
    let cargo_toml = read_manifest_file("Cargo.toml");

    // Static musl guidance and issue #241 allocator note live above [profile.min].
    assert!(
        cargo_toml.contains("x86_64-unknown-linux-musl"),
        "Cargo.toml should document the static musl build target"
    );
    assert!(
        cargo_toml.contains("Issue #241") && cargo_toml.contains("musl's default allocator"),
        "Cargo.toml should record the current musl allocator status for issue #241"
    );

    let min_profile = toml_section_lines(&cargo_toml, "[profile.min]");
    assert!(
        section_contains(&min_profile, "inherits = \"release\""),
        "[profile.min] should inherit release settings"
    );
    assert!(
        section_contains(&min_profile, "opt-level = \"z\""),
        "[profile.min] should remain size-focused"
    );
    assert!(
        section_contains(&min_profile, "panic = \"abort\""),
        "[profile.min] should abort on panic"
    );

    let release_profile = toml_section_lines(&cargo_toml, "[profile.release]");
    assert!(section_contains(&release_profile, "lto = \"fat\""));
    assert!(section_contains(&release_profile, "codegen-units = 1"));
    assert!(section_contains(&release_profile, "strip = true"));
    assert!(section_contains(&release_profile, "panic = \"abort\""));

    // Keep low-allocation structured-data helpers pinned in [dependencies].
    let dependencies = toml_section_lines(&cargo_toml, "[dependencies]");
    assert!(
        section_contains(
            &dependencies,
            "serde_json = { version = \"1\", features = [\"raw_value\"] }"
        ),
        "serde_json raw_value feature supports low-allocation JSON framing"
    );
    assert!(
        section_contains(
            &dependencies,
            "serde = { version = \"1\", features = [\"derive\", \"rc\"] }"
        ),
        "serde rc feature supports shared allocations"
    );
    assert!(
        dependencies
            .iter()
            .any(|line| line.trim_start().starts_with("memchr = ")),
        "memchr supports fast byte scanning on text/JSON paths"
    );
}

#[test]
fn cargo_lock_matches_offline_allocator_inventory() {
    let cargo_toml = read_manifest_file("Cargo.toml");
    let cargo_lock = read_manifest_file("Cargo.lock");
    let locked = locked_package_names(&cargo_lock);

    assert!(
        locked.contains("bumpalo"),
        "expected transitive arena allocator `bumpalo` to remain locked in Cargo.lock"
    );

    for crate_name in UNVENDORED_GLOBAL_ALLOCATORS {
        let dep_prefix = format!("{crate_name} =");
        let declared_as_dep = cargo_toml
            .lines()
            .map(str::trim_start)
            .any(|line| !line.starts_with('#') && line.starts_with(&dep_prefix));
        if declared_as_dep {
            assert!(
                locked.contains(*crate_name),
                "Cargo.toml declares allocator `{crate_name}` that is missing from Cargo.lock"
            );
        } else {
            assert!(
                !locked.contains(*crate_name),
                "unexpected global allocator `{crate_name}` found in Cargo.lock; update issue #241 documentation and benchmarks"
            );
        }
    }
}

#[test]
fn structured_json_batch_roundtrips_and_supports_raw_value_slicing() {
    const RECORD_COUNT: usize = 250;

    let mut lines = Vec::with_capacity(RECORD_COUNT);
    for index in 0..RECORD_COUNT {
        let record = build_structured_record(index);
        let encoded = serde_json::to_string(&record).expect("serialize structured record");
        lines.push((record, encoded));
    }

    let mut decoded_count = 0usize;
    let mut raw_bytes = 0usize;
    for (expected, encoded) in &lines {
        let raw: &RawValue =
            serde_json::from_str(encoded).expect("borrow raw JSON without full Value tree");
        assert_eq!(raw.get(), encoded.as_str());
        raw_bytes += raw.get().len();

        let parsed: Value = serde_json::from_str(raw.get()).expect("parse structured JSON value");
        assert_eq!(&parsed, expected);
        decoded_count += 1;
    }

    assert_eq!(decoded_count, RECORD_COUNT);
    assert!(raw_bytes > RECORD_COUNT * 100);
}

#[test]
fn structured_json_terminal_escaping_preserves_valid_json_and_strips_raw_controls() {
    const BATCH_COUNT: usize = 128;

    let clean_record = build_structured_record(1);
    let clean_json = serde_json::to_string(&clean_record).expect("serialize clean record");
    assert_eq!(
        escape_json_for_terminal(&clean_json),
        clean_json,
        "clean ASCII JSON must pass through unchanged"
    );

    for index in 0..BATCH_COUNT {
        let payload = json!({
            "id": index,
            "stream": "stdout",
            "line": format!("status\u{009b}[31malert\u{202e}end-{index}"),
            "notes": format!("ok\nline-{index}\tvalue"),
        });
        let encoded = serde_json::to_string(&payload).expect("serialize control-bearing record");
        assert!(
            encoded.contains('\u{009b}') && encoded.contains('\u{202e}'),
            "serde_json leaves C1 and bidi characters unescaped"
        );

        let escaped = escape_json_for_terminal(&encoded);
        assert!(!escaped.contains('\u{009b}'));
        assert!(!escaped.contains('\u{202e}'));
        assert!(escaped.contains("\\u009b"));
        assert!(escaped.contains("\\u202e"));

        let decoded: Value =
            serde_json::from_str(&escaped).expect("escaped output must remain valid JSON");
        assert_eq!(decoded, payload);

        let text = format!("row-{index}\n\t\u{001b}[32mok\u{001b}[0m");
        let rendered = escape_controls(&text);
        assert!(!rendered.contains('\u{001b}'));
        assert!(rendered.contains('\n') && rendered.contains('\t'));
        assert!(rendered.contains("\\u{1b}"));
    }
}
