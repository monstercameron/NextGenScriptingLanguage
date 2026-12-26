//! Issue #507: expanded browser playground dialect (`try`/`catch`/`finally`,
//! dynamic JSON pointers, and in-process pure applet catalog) in parity with
//! native `execute`.

use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::process::Command;

const EXPECTED_CORE_APPLETS: &[&str] = &[
    "json.get",
    "json.keys",
    "json.length",
    "json.merge",
    "json.parse",
    "json.set",
    "json.stringify",
    "list.append",
    "list.make",
    "number.add",
    "number.compare",
    "record.make",
    "record.set",
    "text.format",
    "text.lower",
    "text.replace",
    "text.upper",
];

fn run_native(source: &str, inputs: &[(&str, &str)]) -> std::process::Output {
    let dir = tempfile::tempdir().expect("tempdir");
    let script = dir.path().join("issue507.program");
    fs::write(&script, source).expect("write script");
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_execute"));
    cmd.current_dir(dir.path())
        .arg("run")
        .arg(&script)
        .arg("--manifest-dir")
        .arg(manifest_dir);
    for (name, value) in inputs {
        cmd.arg("--input").arg(format!("{name}={value}"));
    }
    cmd.output().expect("run execute")
}

fn assert_native_ok(source: &str, inputs: &[(&str, &str)]) -> String {
    let out = run_native(source, inputs);
    assert!(
        out.status.success(),
        "program failed:\n{source}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("utf-8 stdout")
}

#[test]
fn browser_runtime_declares_all_expanded_applets_and_embedded_manifests() {
    let browser_rs = include_str!("../src/browser.rs");
    let browser_core = include_str!("../src/browser/core.rs");
    let manifests_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");

    assert!(
        browser_rs.contains("pub fn supported_applets()"),
        "src/browser.rs should expose pub fn supported_applets()"
    );
    assert!(
        browser_core.contains("pub fn supported_applets()"),
        "src/browser/core.rs should expose pub fn supported_applets()"
    );
    assert!(
        !browser_rs.contains("=> Some(\"try/catch/finally\")"),
        "try/catch/finally must no longer be rejected by the browser validator"
    );
    assert!(
        !browser_rs.contains("=> Some(\"dynamic JSON pointers\")"),
        "dynamic JSON pointers must no longer be rejected by the browser validator"
    );

    for applet in EXPECTED_CORE_APPLETS {
        assert!(
            browser_core.contains(&format!("\"{applet}\"")),
            "src/browser/core.rs missing {applet}"
        );
        let manifest_file = format!("core.{}.json", applet.replace('.', "_"));
        assert!(
            manifests_dir.join(&manifest_file).is_file(),
            "missing manifest file manifests/{manifest_file}"
        );
        assert!(
            browser_rs.contains(&format!("manifests/{manifest_file}")),
            "src/browser.rs must embed manifests/{manifest_file}"
        );
    }
}

#[test]
fn try_catch_finally_native_parity() {
    let caught = assert_native_ok(
        concat!(
            "try\n",
            "  run \"false\"\n",
            "catch err\n",
            "  run json.get with document err and pointer \"/kind\" as kind\n",
            "  run json.get with document err and pointer \"/status\" as status\n",
            "  run record.make with fields {\"kind\": kind, \"status\": status} as out\n",
            "  run json.stringify with value out as encoded\n",
            "  run \"printf\" with arguments [\"%s\", encoded]\n",
            "finally\n",
            "  run \"printf\" with arguments [\"|fin\"]\n",
        ),
        &[],
    );
    let (json_part, fin_part) = caught.split_once('|').expect("finally marker");
    let parsed: Value = serde_json::from_str(json_part).expect("json error summary");
    assert_eq!(parsed["kind"], json!("failure"));
    assert_eq!(parsed["status"], json!(1));
    assert_eq!(fin_part, "fin");

    let on_break = assert_native_ok(
        concat!(
            "repeat 2 times\n",
            "  try\n",
            "    run \"printf\" with arguments [\"loop\\n\"]\n",
            "    break\n",
            "  finally\n",
            "    run \"printf\" with arguments [\"fin\\n\"]\n",
            "run \"printf\" with arguments [\"done\\n\"]\n",
        ),
        &[],
    );
    assert_eq!(on_break, "loop\nfin\ndone\n");

    let on_return = assert_native_ok(
        concat!(
            "define a program named helper\n",
            "  try\n",
            "    use value \"early\"\n",
            "    then save to \"ret.txt\"\n",
            "    return\n",
            "    use value \"late\"\n",
            "    then save to \"ret.txt\"\n",
            "  finally\n",
            "    use value \"fin\"\n",
            "    then save to \"fin.txt\"\n",
            "run program helper\n",
            "read \"ret.txt\" as ret\n",
            "read \"fin.txt\" as fin\n",
            "run \"printf\" with arguments [\"%s:%s\\n\", fin, ret]\n",
        ),
        &[],
    );
    assert_eq!(on_return, "fin:early\n");

    let uncaught = run_native(
        concat!(
            "try\n",
            "  run \"false\"\n",
            "finally\n",
            "  run \"printf\" with arguments [\"cleaned\\n\"]\n",
            "run \"printf\" with arguments [\"after\\n\"]\n",
        ),
        &[],
    );
    assert!(!uncaught.status.success());
    assert_eq!(String::from_utf8_lossy(&uncaught.stdout), "cleaned\n");
}

#[test]
fn dynamic_json_pointers_native_parity() {
    let stdout = assert_native_ok(
        concat!(
            "accept key as text with default \"/user/name\"\n",
            "use value {\"user\": {\"name\": \"Ada\"}} as doc\n",
            "take text at key from doc as taken\n",
            "run json.get with document doc and pointer key as fetched\n",
            "run json.set with document doc and pointer key and value \"Lin\" as updated\n",
            "take text at key from updated as after\n",
            "run record.make with fields {\"taken\": taken, \"fetched\": fetched, \"after\": after} as out\n",
            "then encode out as json\n",
        ),
        &[],
    );
    let parsed: Value = serde_json::from_str(&stdout).expect("valid JSON");
    assert_eq!(
        parsed,
        json!({"taken": "Ada", "fetched": "Ada", "after": "Lin"})
    );
}

#[test]
fn expanded_core_applets_native_parity() {
    let stdout = assert_native_ok(
        concat!(
            "run record.make with fields {\"name\": \"Ada\", \"count\": 2} as rec\n",
            "run record.set with record rec and key \"ok\" and value true as rec2\n",
            "run list.make with items [1, \"two\"] as items\n",
            "run list.append with list items and item 3 as items2\n",
            "run json.get with document rec2 and pointer \"/name\" as name\n",
            "run json.get with document rec2 and pointers [\"/missing\", \"/name\"] as fallback\n",
            "run json.get with document rec2 and pointer \"/missing\" and default \"none\" as defaulted\n",
            "run json.keys with document rec2 as keys\n",
            "run json.length with document items2 as len\n",
            "run json.merge with left {\"a\": 1, \"b\": 2} and right {\"b\": 3} as merged\n",
            "run text.upper with text name as upper\n",
            "run text.lower with text \"Straße\" as lower\n",
            "run text.replace with text \"a-b-c\" and old \"-\" and new \"_\" as replaced\n",
            "run number.add with left 12 and right 30 as sum\n",
            "run number.compare with left 9 and right 10 as cmp_lt\n",
            "run number.compare with left 10 and right 10 as cmp_eq\n",
            "run number.compare with left 11 and right 10 as cmp_gt\n",
            "run record.make with fields {\"rec\": rec2, \"items\": items2, \"name\": name, \"fallback\": fallback, \"defaulted\": defaulted, \"keys\": keys, \"len\": len, \"merged\": merged, \"upper\": upper, \"lower\": lower, \"replaced\": replaced, \"sum\": sum, \"cmp\": [cmp_lt, cmp_eq, cmp_gt]} as out\n",
            "then encode out as json\n",
        ),
        &[],
    );
    let parsed: Value = serde_json::from_str(&stdout).expect("valid JSON");
    assert_eq!(
        parsed["rec"],
        json!({"count": 2, "name": "Ada", "ok": true})
    );
    assert_eq!(parsed["items"], json!([1, "two", 3]));
    assert_eq!(parsed["name"], json!("Ada"));
    assert_eq!(parsed["fallback"], json!("Ada"));
    assert_eq!(parsed["defaulted"], json!("none"));
    assert_eq!(parsed["keys"], json!(["count", "name", "ok"]));
    assert_eq!(parsed["len"], json!(3));
    assert_eq!(parsed["merged"], json!({"a": 1, "b": 3}));
    assert_eq!(parsed["upper"], json!("ADA"));
    assert_eq!(parsed["lower"], json!("straße"));
    assert_eq!(parsed["replaced"], json!("a_b_c"));
    assert_eq!(parsed["sum"], json!(42));
    assert_eq!(parsed["cmp"], json!([-1, 0, 1]));
}

#[test]
fn browser_core_sources_parse_and_check_cleanly() {
    let dir = tempfile::tempdir().expect("tempdir");
    let script = dir.path().join("check507.program");
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
    let source = concat!(
        "accept key as text with default \"/name\"\n",
        "try\n",
        "  run record.make with fields {\"name\": \"Ada\"} as doc\n",
        "  take text at key from doc as name\n",
        "  run text.upper with text name as loud\n",
        "  run list.make with items [loud] as list\n",
        "  run number.compare with left 1 and right 2 as cmp\n",
        "  run json.get with document doc and pointer key as fetched\n",
        "catch err\n",
        "  use value \"fallback\"\n",
        "finally\n",
        "  run \"true\"\n",
    );
    fs::write(&script, source).expect("write script");
    let out = Command::new(env!("CARGO_BIN_EXE_execute"))
        .arg("check")
        .arg(&script)
        .arg("--manifest-dir")
        .arg(manifest_dir)
        .output()
        .expect("run execute check");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
