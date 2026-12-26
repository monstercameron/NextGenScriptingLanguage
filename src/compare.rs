//! Differential comparison harness for Bash originals vs Execute ports (issue #403).
//!
//! This module provides both:
//! - the pure comparison primitives ([`Outcome`], [`Difference`], [`Report`], [`compare`]),
//!   which take already-captured outcomes and report where they differ without starting any
//!   process or reading any file; and
//! - the execution harness ([`run_compare`], [`record_case`], [`cli`]), which runs the
//!   original Bash script and the Execute `.program` in isolated temporary sandboxes with
//!   logging fake binaries on `PATH`, compares stdout, stderr, exit status, created/modified
//!   files and fake-tool call sequences, and returns a structured [`CompareReport`].

#[cfg(any(unix, test))]
use anyhow::Context;
use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
#[cfg(any(unix, test))]
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Protocol identifier of JSON reports emitted by `execute compare`.
pub const PROTOCOL: &str = "execute.compare/1";

/// Default per-run timeout in seconds, matching `tools/port_compare.py`.
#[cfg(unix)]
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum number of attempts to create a unique sandbox directory.
#[cfg(unix)]
const WORK_DIR_ATTEMPTS: usize = 8;

/// Everything observed from one run: exit status, output, fake-binary call log and the final
/// file tree, keyed by a path the caller has already normalised.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Outcome {
    pub status: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub fake_calls: Vec<String>,
    pub files: BTreeMap<String, Vec<u8>>,
}

/// One place where the original and the port disagree.
///
/// `field` is one of `status`, `stdout`, `stderr`, `fake_calls` or `files`. For `files`,
/// `path` names the file. `detail` describes the difference without copying raw bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Difference {
    pub field: &'static str,
    pub path: Option<String>,
    pub detail: String,
}

/// The result of comparing an original run with a port run.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Report {
    pub differences: Vec<Difference>,
}

impl Report {
    /// True when no field differs.
    pub fn is_identical(&self) -> bool {
        self.differences.is_empty()
    }

    /// The report as a JSON document: `{"identical": bool, "differences": [...]}`.
    pub fn to_json(&self) -> Value {
        let differences: Vec<Value> = self
            .differences
            .iter()
            .map(|difference| {
                json!({
                    "field": difference.field,
                    "path": difference.path,
                    "detail": difference.detail,
                })
            })
            .collect();
        json!({
            "identical": self.is_identical(),
            "differences": differences,
        })
    }
}

/// Configuration for one logging fake binary placed first on `PATH`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct FakeSpec {
    /// Literal text printed to stdout before `body` runs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stdout: Option<String>,
    /// Literal text printed to stderr before `body` runs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stderr: Option<String>,
    /// POSIX shell body executed after logging the invocation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// Fixed exit status. Overrides the exit status of `body` when both are set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<i32>,
}

/// One structured fake-binary invocation captured from the `PATH` shim directory.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct FakeCall {
    pub tool: String,
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    pub exit_status: i32,
}

/// One reproducible differential-comparison fixture (`CASE.json`).
///
/// Accepts both `record_case` fixtures (`args`, `stdin`, `env`, `expected_stdout`,
/// `expected_stderr`, `expected_exit`, `recorded_calls`) and `tools/port_compare.py`
/// case entries (`argv`, `inputs`, `files`, `fakes`, `name`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CompareCase {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(alias = "argv")]
    pub args: Vec<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub inputs: BTreeMap<String, String>,
    pub stdin: String,
    pub env: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub files: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub fakes: BTreeMap<String, FakeSpec>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_stdout: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_stderr: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_exit: Option<i32>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub recorded_calls: Vec<String>,
}

/// Options controlling [`run_compare`] and [`record_case`].
#[derive(Debug, Clone, Default)]
pub struct CompareOptions {
    /// Path to the `execute` binary. When `None`, `current_exe()` is used if it is
    /// `execute`, otherwise `PATH` is searched for `execute`.
    pub execute_bin: Option<PathBuf>,
    /// Optional `--manifest-dir` passed to `execute run`.
    pub manifest_dir: Option<PathBuf>,
    /// Extra environment variables merged after the case's `env`.
    pub env: BTreeMap<String, String>,
    /// Additional environment variable names captured in structured [`FakeCall`] records.
    pub capture_env: Vec<String>,
    /// Extra or override fake binaries installed during recording and comparison.
    pub fakes: BTreeMap<String, FakeSpec>,
    /// Optional stdin content used when recording a case.
    pub stdin: Option<String>,
    /// Optional initial sandbox files (`home/...` or `work/...`) used when recording a case.
    pub files: BTreeMap<String, String>,
    /// Optional per-run timeout (defaults to 30 seconds when `None`).
    pub timeout: Option<Duration>,
}

/// Differential result for one case inside a [`CompareReport`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaseReport {
    pub name: String,
    pub report: Report,
    pub original_status: Option<i32>,
    pub port_status: Option<i32>,
    pub original_calls: Vec<FakeCall>,
    pub port_calls: Vec<FakeCall>,
}

impl CaseReport {
    /// True when no field differed between the original script and the port.
    pub fn is_identical(&self) -> bool {
        self.report.is_identical()
    }

    /// Serialise this case result as JSON.
    pub fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "identical": self.is_identical(),
            "original_status": self.original_status,
            "port_status": self.port_status,
            "original_calls": self.original_calls,
            "port_calls": self.port_calls,
            "differences": self.report.to_json()["differences"].clone(),
        })
    }
}

/// Structured result returned by [`run_compare`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompareReport {
    pub protocol: &'static str,
    pub original: String,
    pub port: String,
    pub case_path: String,
    pub cases: Vec<CaseReport>,
}

impl CompareReport {
    /// True when every case has no differences.
    pub fn is_identical(&self) -> bool {
        self.cases.iter().all(CaseReport::is_identical)
    }

    /// Exit code corresponding to this report: `0` when all cases match, `1` otherwise.
    pub fn exit_code(&self) -> i32 {
        if self.is_identical() {
            0
        } else {
            1
        }
    }

    /// Total number of differences across all cases.
    pub fn difference_count(&self) -> usize {
        self.cases
            .iter()
            .map(|case| case.report.differences.len())
            .sum()
    }

    /// Serialise the report as a JSON document for agents and CI.
    pub fn to_json(&self) -> Value {
        let passed = self.cases.iter().filter(|case| case.is_identical()).count();
        let failed = self.cases.len() - passed;
        let differences: Vec<Value> = self
            .cases
            .iter()
            .flat_map(|case| {
                case.report.differences.iter().map(move |difference| {
                    json!({
                        "case": case.name,
                        "field": difference.field,
                        "path": difference.path,
                        "detail": difference.detail,
                    })
                })
            })
            .collect();
        json!({
            "protocol": self.protocol,
            "original": self.original,
            "port": self.port,
            "case_path": self.case_path,
            "identical": self.is_identical(),
            "exit_code": self.exit_code(),
            "total": self.cases.len(),
            "passed": passed,
            "failed": failed,
            "differences": differences,
            "cases": self.cases.iter().map(CaseReport::to_json).collect::<Vec<Value>>(),
        })
    }

    /// Format a concise human-readable summary of the comparison.
    pub fn to_text(&self) -> String {
        let mut out = String::new();
        let mut failed = 0usize;
        for case in &self.cases {
            if case.is_identical() {
                out.push_str(&format!("ok   {}\n", case.name));
            } else {
                failed += 1;
                out.push_str(&format!("FAIL {}\n", case.name));
                for difference in &case.report.differences {
                    match &difference.path {
                        Some(path) => out.push_str(&format!(
                            "     {} ({}): {}\n",
                            difference.field, path, difference.detail
                        )),
                        None => out.push_str(&format!(
                            "     {}: {}\n",
                            difference.field, difference.detail
                        )),
                    }
                }
            }
        }
        let passed = self.cases.len() - failed;
        out.push_str(&format!("{passed}/{} cases identical\n", self.cases.len()));
        out
    }
}

/// Compares an original outcome with a port outcome, field by field.
pub fn compare(original: &Outcome, port: &Outcome) -> Report {
    let mut differences = Vec::new();

    if original.status != port.status {
        differences.push(Difference {
            field: "status",
            path: None,
            detail: format!("original {:?}, port {:?}", original.status, port.status),
        });
    }

    if let Some(detail) = bytes_difference(&original.stdout, &port.stdout) {
        differences.push(Difference {
            field: "stdout",
            path: None,
            detail,
        });
    }

    if let Some(detail) = bytes_difference(&original.stderr, &port.stderr) {
        differences.push(Difference {
            field: "stderr",
            path: None,
            detail,
        });
    }

    if let Some(detail) = calls_difference(&original.fake_calls, &port.fake_calls) {
        differences.push(Difference {
            field: "fake_calls",
            path: None,
            detail,
        });
    }

    // BTreeMap keys are sorted, so the union below is reported in a stable order.
    let mut paths: Vec<&String> = original.files.keys().chain(port.files.keys()).collect();
    paths.sort();
    paths.dedup();
    for path in paths {
        let detail = match (original.files.get(path), port.files.get(path)) {
            (Some(_), None) => Some("present in original, missing in port".to_string()),
            (None, Some(_)) => Some("missing in original, present in port".to_string()),
            (Some(left), Some(right)) => bytes_difference(left, right),
            (None, None) => None,
        };
        if let Some(detail) = detail {
            differences.push(Difference {
                field: "files",
                path: Some(path.clone()),
                detail,
            });
        }
    }

    Report { differences }
}

/// Runs `original_script` (via `bash`) and `port_program` (via `execute run`) in isolated
/// temporary sandboxes for every case in `case_path`, returning a structured [`CompareReport`].
///
/// The returned report has [`CompareReport::exit_code`] equal to `0` when every case matches
/// and `1` when any difference is found.
pub fn run_compare(
    original_script: &Path,
    port_program: &Path,
    case_path: &Path,
    options: &CompareOptions,
) -> Result<CompareReport> {
    #[cfg(unix)]
    {
        unix_harness::run_compare_unix(original_script, port_program, case_path, options)
    }
    #[cfg(not(unix))]
    {
        let _ = (original_script, port_program, case_path, options);
        bail!("execute compare requires a Unix host (Bash and POSIX fake scripts)")
    }
}

/// Runs `original_script` once with logging fakes generated from static command discovery
/// (`crate::migrate_scan::scan`) and writes a reproducible `CASE.json` fixture to
/// `output_case_path`.
pub fn record_case(
    original_script: &Path,
    args: &[String],
    output_case_path: &Path,
    options: &CompareOptions,
) -> Result<CompareCase> {
    #[cfg(unix)]
    {
        unix_harness::record_case_unix(original_script, args, output_case_path, options)
    }
    #[cfg(not(unix))]
    {
        let _ = (original_script, args, output_case_path, options);
        bail!("execute compare record requires a Unix host (Bash and POSIX fake scripts)")
    }
}

const USAGE: &str = "\
Usage:
  execute compare ORIGINAL.sh PORT.program --case CASE.json [--json] [--manifest-dir DIR] [--execute-bin PATH] [--env KEY=VAL] [--capture-env KEY]
  execute compare record ORIGINAL.sh [--output CASE.json | -o CASE.json] [--json] [--stdin TEXT] [--env KEY=VAL] [--capture-env KEY] [-- ARGS...]";

/// Entry point for `execute compare ...`.
///
/// Returns `Ok(0)` when all compared cases are identical (or when recording succeeds),
/// and `Ok(1)` when any difference is detected.
pub fn cli(args: &[String]) -> Result<i32> {
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help") {
        writeln!(io::stdout(), "{USAGE}")?;
        return Ok(0);
    }
    if args[0] == "record" {
        return cli_record(&args[1..]);
    }
    cli_compare(args)
}

fn cli_compare(args: &[String]) -> Result<i32> {
    let mut options = CompareOptions::default();
    let mut case_path: Option<PathBuf> = None;
    let mut as_json = false;
    let mut positionals: Vec<PathBuf> = Vec::new();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "-h" | "--help" => {
                writeln!(io::stdout(), "{USAGE}")?;
                return Ok(0);
            }
            "--json" => as_json = true,
            "--case" => {
                let value = take_flag_value(args, &mut index, "--case")?;
                case_path = Some(PathBuf::from(value));
            }
            "--manifest-dir" => {
                let value = take_flag_value(args, &mut index, "--manifest-dir")?;
                options.manifest_dir = Some(PathBuf::from(value));
            }
            "--execute-bin" => {
                let value = take_flag_value(args, &mut index, "--execute-bin")?;
                options.execute_bin = Some(PathBuf::from(value));
            }
            "--env" => {
                let value = take_flag_value(args, &mut index, "--env")?;
                let (key, val) = parse_env_pair(value)?;
                options.env.insert(key, val);
            }
            "--capture-env" => {
                let value = take_flag_value(args, &mut index, "--capture-env")?;
                options.capture_env.push(value.to_string());
            }
            flag if flag.starts_with("--") => bail!("unknown option `{flag}`\n{USAGE}"),
            other => positionals.push(PathBuf::from(other)),
        }
        index += 1;
    }
    if positionals.len() != 2 {
        bail!("expected ORIGINAL.sh and PORT.program\n{USAGE}");
    }
    let case_path =
        case_path.ok_or_else(|| anyhow!("missing required --case CASE.json\n{USAGE}"))?;
    let report = run_compare(&positionals[0], &positionals[1], &case_path, &options)?;
    if as_json {
        writeln!(
            io::stdout(),
            "{}",
            serde_json::to_string_pretty(&report.to_json())?
        )?;
    } else {
        io::stdout().write_all(report.to_text().as_bytes())?;
    }
    Ok(report.exit_code())
}

fn cli_record(args: &[String]) -> Result<i32> {
    let mut options = CompareOptions::default();
    let mut output_path: Option<PathBuf> = None;
    let mut as_json = false;
    let mut original_script: Option<PathBuf> = None;
    let mut script_args: Vec<String> = Vec::new();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--" => {
                script_args.extend(args[index + 1..].iter().cloned());
                break;
            }
            "-h" | "--help" => {
                writeln!(io::stdout(), "{USAGE}")?;
                return Ok(0);
            }
            "--json" => as_json = true,
            "-o" | "--output" => {
                let flag = args[index].as_str();
                let value = take_flag_value(args, &mut index, flag)?;
                output_path = Some(PathBuf::from(value));
            }
            "--stdin" => {
                let value = take_flag_value(args, &mut index, "--stdin")?;
                options.stdin = Some(value.to_string());
            }
            "--env" => {
                let value = take_flag_value(args, &mut index, "--env")?;
                let (key, val) = parse_env_pair(value)?;
                options.env.insert(key, val);
            }
            "--capture-env" => {
                let value = take_flag_value(args, &mut index, "--capture-env")?;
                options.capture_env.push(value.to_string());
            }
            flag if flag.starts_with("--") => bail!("unknown option `{flag}`\n{USAGE}"),
            other => {
                if original_script.replace(PathBuf::from(other)).is_some() {
                    bail!("`execute compare record` accepts one ORIGINAL.sh before `--`\n{USAGE}");
                }
            }
        }
        index += 1;
    }
    let original_script = original_script.ok_or_else(|| anyhow!("missing ORIGINAL.sh\n{USAGE}"))?;
    let output_path = output_path.unwrap_or_else(|| PathBuf::from("case.json"));
    let recorded = record_case(&original_script, &script_args, &output_path, &options)?;
    if as_json {
        writeln!(io::stdout(), "{}", serde_json::to_string_pretty(&recorded)?)?;
    } else {
        let status_label = recorded
            .expected_exit
            .map_or_else(|| "none".to_string(), |code| code.to_string());
        writeln!(
            io::stdout(),
            "recorded {} ({} fake call(s), exit {status_label})",
            output_path.display(),
            recorded.recorded_calls.len()
        )?;
    }
    Ok(0)
}

fn take_flag_value<'a>(args: &'a [String], index: &mut usize, flag: &str) -> Result<&'a str> {
    *index += 1;
    args.get(*index)
        .map(String::as_str)
        .ok_or_else(|| anyhow!("{flag} requires a value"))
}

fn parse_env_pair(raw: &str) -> Result<(String, String)> {
    let (key, value) = raw
        .split_once('=')
        .ok_or_else(|| anyhow!("--env expects KEY=VALUE, got `{raw}`"))?;
    if key.is_empty() {
        bail!("--env key must not be empty");
    }
    Ok((key.to_string(), value.to_string()))
}

/// Describes the first byte at which two byte strings differ, if any.
fn bytes_difference(original: &[u8], port: &[u8]) -> Option<String> {
    let offset = original
        .iter()
        .zip(port)
        .position(|(left, right)| left != right)
        .or_else(|| (original.len() != port.len()).then(|| original.len().min(port.len())))?;
    Some(format!(
        "first difference at byte {offset}; original {} bytes, port {} bytes",
        original.len(),
        port.len()
    ))
}

/// Describes the first fake-call entry at which two call logs differ, if any.
fn calls_difference(original: &[String], port: &[String]) -> Option<String> {
    let index = original
        .iter()
        .zip(port)
        .position(|(left, right)| left != right)
        .or_else(|| (original.len() != port.len()).then(|| original.len().min(port.len())))?;
    Some(format!(
        "first difference at call {index}; original {} calls, port {} calls",
        original.len(),
        port.len()
    ))
}

/// Loads either a single `CompareCase` JSON object (as written by [`record_case`]) or a
/// versioned `{"version": 1, "cases": [...]}` file (as used by `tools/port_compare.py`).
#[cfg(any(unix, test))]
fn load_cases(case_path: &Path) -> Result<Vec<CompareCase>> {
    let text = fs::read_to_string(case_path)
        .with_context(|| format!("reading case file {}", case_path.display()))?;
    let value: Value = serde_json::from_str(&text)
        .with_context(|| format!("parsing case file {}", case_path.display()))?;
    if let Some(cases_value) = value.get("cases") {
        if let Some(version) = value.get("version") {
            if version.as_u64() != Some(1) {
                bail!(
                    "{}: case.json version must be 1, found {version}",
                    case_path.display()
                );
            }
        }
        let cases: Vec<CompareCase> = serde_json::from_value(cases_value.clone())
            .with_context(|| format!("parsing cases array in {}", case_path.display()))?;
        if cases.is_empty() {
            bail!("{}: case file contains no cases", case_path.display());
        }
        return Ok(cases);
    }
    let single: CompareCase = serde_json::from_value(value)
        .with_context(|| format!("parsing case object in {}", case_path.display()))?;
    Ok(vec![single])
}

#[cfg(any(unix, test))]
fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

#[cfg(any(unix, test))]
fn is_shell_ident(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(ch) if ch.is_ascii_alphabetic() || ch == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

#[cfg(any(unix, test))]
fn is_safe_fake_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains('\0')
        && !name.chars().any(char::is_whitespace)
}

#[cfg(any(unix, test))]
fn fake_script(spec: &FakeSpec, capture_env: &[String]) -> String {
    let mut script = String::from(
        "#!/bin/sh\n\
         name=$(basename \"$0\")\n\
         {\n\
           printf '%s' \"$name\"\n\
           for argument in \"$@\"; do\n\
             printf ' [%s]' \"$argument\"\n\
           done\n\
           printf '\\n'\n\
         } >> \"$PORT_FAKE_LOG\"\n",
    );
    if let Some(stdout) = &spec.stdout {
        script.push_str(&format!("printf '%s' {}\n", shell_quote(stdout)));
    }
    if let Some(stderr) = &spec.stderr {
        script.push_str(&format!("printf '%s' {} >&2\n", shell_quote(stderr)));
    }
    if let Some(body) = &spec.body {
        script.push_str("(\n");
        script.push_str(body);
        if !body.ends_with('\n') {
            script.push('\n');
        }
        script.push_str(")\n");
        script.push_str("rc=$?\n");
        if let Some(status) = spec.status {
            script.push_str(&format!("rc={status}\n"));
        }
    } else {
        let status = spec.status.unwrap_or(0);
        script.push_str(&format!("rc={status}\n"));
    }
    script.push_str(
        "if [ -n \"${PORT_FAKE_META_LOG:-}\" ]; then\n\
           {\n\
             printf 'CALL\\0%s\\0%s\\0%s\\0' \"$name\" \"$rc\" \"$#\"\n\
             for argument in \"$@\"; do\n\
               printf '%s\\0' \"$argument\"\n\
             done\n",
    );
    for key in capture_env {
        if is_shell_ident(key) {
            script.push_str(&format!(
                "    if [ \"${{{key}+set}}\" = set ]; then\n\
                       printf 'ENV\\0%s\\0%s\\0' {quoted} \"${key}\"\n\
                     fi\n",
                quoted = shell_quote(key)
            ));
        }
    }
    script.push_str(
        "    printf 'END\\0'\n\
           } >> \"$PORT_FAKE_META_LOG\"\n\
         fi\n\
         exit \"$rc\"\n",
    );
    script
}

#[cfg(any(unix, test))]
fn replace_bytes(haystack: &[u8], needle: &[u8], replacement: &[u8]) -> Vec<u8> {
    if needle.is_empty() {
        return haystack.to_vec();
    }
    let mut out = Vec::with_capacity(haystack.len());
    let mut cursor = 0;
    while cursor <= haystack.len() {
        if haystack.len() - cursor < needle.len() {
            out.extend_from_slice(&haystack[cursor..]);
            break;
        }
        if &haystack[cursor..cursor + needle.len()] == needle {
            out.extend_from_slice(replacement);
            cursor += needle.len();
        } else {
            out.push(haystack[cursor]);
            cursor += 1;
        }
    }
    out
}

#[cfg(any(unix, test))]
fn decode_normalized(bytes: &[u8], sandbox_root: &[u8]) -> String {
    let normalized = replace_bytes(bytes, sandbox_root, b"<SANDBOX>");
    String::from_utf8_lossy(&normalized).into_owned()
}

#[cfg(any(unix, test))]
fn parse_fake_meta_log(bytes: &[u8], sandbox_root: &[u8]) -> Vec<FakeCall> {
    if bytes.is_empty() {
        return Vec::new();
    }
    let fields: Vec<&[u8]> = bytes.split(|&byte| byte == 0).collect();
    let mut calls = Vec::new();
    let mut index = 0;
    while index < fields.len() {
        if fields[index] != b"CALL" {
            index += 1;
            continue;
        }
        if index + 3 >= fields.len() {
            break;
        }
        let tool = decode_normalized(fields[index + 1], sandbox_root);
        let exit_status = std::str::from_utf8(fields[index + 2])
            .ok()
            .and_then(|raw| raw.parse::<i32>().ok())
            .unwrap_or(-1);
        let argc = std::str::from_utf8(fields[index + 3])
            .ok()
            .and_then(|raw| raw.parse::<usize>().ok())
            .unwrap_or(0);
        index += 4;
        let bound = argc.min(fields.len().saturating_sub(index));
        let mut args = Vec::with_capacity(bound);
        for _ in 0..bound {
            args.push(decode_normalized(fields[index], sandbox_root));
            index += 1;
        }
        let mut env = BTreeMap::new();
        while index < fields.len() {
            if fields[index] == b"END" {
                index += 1;
                break;
            }
            if fields[index] == b"ENV" && index + 2 < fields.len() {
                let key = String::from_utf8_lossy(fields[index + 1]).into_owned();
                let value = decode_normalized(fields[index + 2], sandbox_root);
                env.insert(key, value);
                index += 3;
            } else {
                index += 1;
            }
        }
        calls.push(FakeCall {
            tool,
            args,
            env,
            exit_status,
        });
    }
    calls
}

#[cfg(unix)]
mod unix_harness {
    use super::*;
    use std::collections::BTreeSet;
    use std::io::Read;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    use std::path::Component;
    use std::process::{Command, Stdio};
    use std::thread;
    use std::time::Instant;

    struct CapturedRun {
        status: Option<i32>,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
        fake_calls: Vec<String>,
        fake_call_details: Vec<FakeCall>,
        files: BTreeMap<String, Vec<u8>>,
        dirs: BTreeSet<String>,
        symlinks: BTreeMap<String, String>,
    }

    impl CapturedRun {
        fn to_outcome(&self) -> Outcome {
            Outcome {
                status: self.status,
                stdout: self.stdout.clone(),
                stderr: self.stderr.clone(),
                fake_calls: self.fake_calls.clone(),
                files: self.files.clone(),
            }
        }
    }

    struct Sandbox {
        path: PathBuf,
        home: PathBuf,
        work: PathBuf,
        bin: PathBuf,
        fake_log: PathBuf,
        fake_meta_log: PathBuf,
    }

    impl Sandbox {
        fn create(case: &CompareCase, options: &CompareOptions) -> Result<Self> {
            let root = create_temp_dir("execute-compare-")?;
            let home = root.join("home");
            let work = root.join("work");
            let bin = root.join("bin");
            let fake_log = root.join("fake.log");
            let fake_meta_log = root.join("fake-meta.log");
            for dir in [&home, &work, &bin] {
                fs::create_dir(dir).with_context(|| format!("creating {}", dir.display()))?;
            }
            fs::write(&fake_log, b"")
                .with_context(|| format!("creating {}", fake_log.display()))?;
            fs::write(&fake_meta_log, b"")
                .with_context(|| format!("creating {}", fake_meta_log.display()))?;

            let mut fakes = case.fakes.clone();
            for (name, spec) in &options.fakes {
                fakes.insert(name.clone(), spec.clone());
            }
            let capture_env = collected_capture_env(case, options);
            for (name, spec) in &fakes {
                if !is_safe_fake_name(name) {
                    bail!("invalid fake binary name `{name}`");
                }
                let script_path = bin.join(name);
                fs::write(&script_path, fake_script(spec, &capture_env))
                    .with_context(|| format!("writing fake binary {}", script_path.display()))?;
                let mut perms = fs::metadata(&script_path)?.permissions();
                perms.set_mode(0o755);
                fs::set_permissions(&script_path, perms)?;
            }

            for (relative, content) in &case.files {
                let target = resolve_sandbox_file(&home, &work, relative)?;
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)
                        .with_context(|| format!("creating {}", parent.display()))?;
                }
                fs::write(&target, content)
                    .with_context(|| format!("writing {}", target.display()))?;
            }

            Ok(Self {
                path: root,
                home,
                work,
                bin,
                fake_log,
                fake_meta_log,
            })
        }

        fn environment(
            &self,
            case: &CompareCase,
            options: &CompareOptions,
        ) -> BTreeMap<String, String> {
            let mut env = BTreeMap::new();
            env.insert(
                "PATH".to_string(),
                format!("{}:/usr/bin:/bin", self.bin.display()),
            );
            env.insert("HOME".to_string(), self.home.display().to_string());
            env.insert("LANG".to_string(), "C.UTF-8".to_string());
            env.insert("LC_ALL".to_string(), "C.UTF-8".to_string());
            env.insert(
                "PORT_FAKE_LOG".to_string(),
                self.fake_log.display().to_string(),
            );
            env.insert(
                "PORT_FAKE_META_LOG".to_string(),
                self.fake_meta_log.display().to_string(),
            );
            for (key, value) in &case.env {
                env.insert(key.clone(), value.clone());
            }
            for (key, value) in &options.env {
                env.insert(key.clone(), value.clone());
            }
            env
        }

        fn snapshot(
            &self,
            status: Option<i32>,
            stdout: Vec<u8>,
            stderr: Vec<u8>,
        ) -> Result<CapturedRun> {
            let sandbox_root = self.path.to_string_lossy().into_owned();
            let root_bytes = sandbox_root.as_bytes();
            let fake_log_bytes = fs::read(&self.fake_log).unwrap_or_default();
            let fake_calls = if fake_log_bytes.is_empty() {
                Vec::new()
            } else {
                decode_normalized(&fake_log_bytes, root_bytes)
                    .lines()
                    .map(ToOwned::to_owned)
                    .collect()
            };
            let meta_bytes = fs::read(&self.fake_meta_log).unwrap_or_default();
            let fake_call_details = parse_fake_meta_log(&meta_bytes, root_bytes);

            let mut files = BTreeMap::new();
            let mut dirs = BTreeSet::new();
            let mut symlinks = BTreeMap::new();
            snapshot_dir(&self.home, "home", &mut files, &mut dirs, &mut symlinks)?;
            snapshot_dir(&self.work, "work", &mut files, &mut dirs, &mut symlinks)?;

            Ok(CapturedRun {
                status,
                stdout: replace_bytes(&stdout, root_bytes, b"<SANDBOX>"),
                stderr: replace_bytes(&stderr, root_bytes, b"<SANDBOX>"),
                fake_calls,
                fake_call_details,
                files,
                dirs,
                symlinks,
            })
        }
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = remove_tree(&self.path);
        }
    }

    fn collected_capture_env(case: &CompareCase, options: &CompareOptions) -> Vec<String> {
        let mut keys = BTreeSet::new();
        for key in case.env.keys() {
            if is_shell_ident(key) {
                keys.insert(key.clone());
            }
        }
        for key in options.env.keys() {
            if is_shell_ident(key) {
                keys.insert(key.clone());
            }
        }
        for key in &options.capture_env {
            if is_shell_ident(key) {
                keys.insert(key.clone());
            }
        }
        keys.into_iter().collect()
    }

    fn resolve_sandbox_file(home: &Path, work: &Path, relative: &str) -> Result<PathBuf> {
        let (base, inner) = if let Some(rest) = relative.strip_prefix("home/") {
            (home, rest)
        } else if let Some(rest) = relative.strip_prefix("work/") {
            (work, rest)
        } else {
            (work, relative)
        };
        let inner_path = Path::new(inner);
        if inner.is_empty() || inner_path.is_absolute() {
            bail!("invalid sandbox file path `{relative}`");
        }
        for component in inner_path.components() {
            match component {
                Component::Normal(_) | Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    bail!("sandbox file path must not escape its root: `{relative}`");
                }
            }
        }
        Ok(base.join(inner_path))
    }

    fn snapshot_dir(
        dir: &Path,
        prefix: &str,
        files: &mut BTreeMap<String, Vec<u8>>,
        dirs: &mut BTreeSet<String>,
        symlinks: &mut BTreeMap<String, String>,
    ) -> Result<()> {
        if !dir.exists() {
            return Ok(());
        }
        let mut entries: Vec<_> = fs::read_dir(dir)
            .with_context(|| format!("reading {}", dir.display()))?
            .collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let name = entry.file_name();
            let name_text = name.to_string_lossy();
            let relative = format!("{prefix}/{name_text}");
            let path = entry.path();
            let meta =
                fs::symlink_metadata(&path).with_context(|| format!("stat {}", path.display()))?;
            if meta.file_type().is_symlink() {
                let target =
                    fs::read_link(&path).with_context(|| format!("readlink {}", path.display()))?;
                symlinks.insert(relative, target.to_string_lossy().into_owned());
            } else if meta.is_dir() {
                dirs.insert(relative.clone());
                snapshot_dir(&path, &relative, files, dirs, symlinks)?;
            } else if meta.is_file() {
                let bytes =
                    fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
                files.insert(relative, bytes);
            }
        }
        Ok(())
    }

    fn create_temp_dir(prefix: &str) -> Result<PathBuf> {
        let parent = std::env::temp_dir();
        for _ in 0..WORK_DIR_ATTEMPTS {
            let mut random = [0u8; 16];
            getrandom::fill(&mut random)
                .map_err(|error| anyhow!("random sandbox directory name: {error}"))?;
            let hex: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
            let path = parent.join(format!("{prefix}{hex}"));
            let mut builder = fs::DirBuilder::new();
            builder.mode(0o700);
            match builder.create(&path) {
                Ok(()) => return Ok(path),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(error).with_context(|| format!("creating {}", path.display()))
                }
            }
        }
        bail!("could not create a unique sandbox directory after {WORK_DIR_ATTEMPTS} attempts")
    }

    fn remove_tree(path: &Path) -> io::Result<()> {
        let metadata = fs::symlink_metadata(path)?;
        if metadata.is_dir() {
            for entry in fs::read_dir(path)? {
                remove_tree(&entry?.path())?;
            }
            fs::remove_dir(path)
        } else {
            fs::remove_file(path)
        }
    }

    fn absolute_path(path: &Path) -> Result<PathBuf> {
        if path.is_absolute() {
            Ok(path.to_path_buf())
        } else {
            Ok(std::env::current_dir()
                .context("reading current directory")?
                .join(path))
        }
    }

    fn resolve_execute_bin(options: &CompareOptions) -> Result<PathBuf> {
        if let Some(bin) = &options.execute_bin {
            let abs = absolute_path(bin)?;
            if !abs.is_file() {
                bail!("execute binary not found: {}", abs.display());
            }
            return Ok(abs);
        }
        if let Ok(exe) = std::env::current_exe() {
            if exe
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name == "execute" || name == "execute.exe")
            {
                return Ok(exe);
            }
        }
        if let Some(path_var) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path_var) {
                let candidate = dir.join("execute");
                if candidate.is_file() {
                    return Ok(candidate);
                }
            }
        }
        bail!("could not locate the `execute` binary; pass CompareOptions::execute_bin or --execute-bin PATH")
    }

    fn run_once(
        program: &Path,
        args: &[String],
        sandbox: &Sandbox,
        case: &CompareCase,
        options: &CompareOptions,
    ) -> Result<CapturedRun> {
        let timeout = options.timeout.unwrap_or(DEFAULT_TIMEOUT);
        let env = sandbox.environment(case, options);
        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(&sandbox.work)
            .env_clear()
            .envs(&env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = command
            .spawn()
            .with_context(|| format!("starting {}", program.display()))?;

        let stdin_handle = child.stdin.take().map(|mut stdin_pipe| {
            let stdin_bytes = case.stdin.clone().into_bytes();
            thread::spawn(move || {
                if !stdin_bytes.is_empty() {
                    let _ = stdin_pipe.write_all(&stdin_bytes);
                }
            })
        });

        let stdout_handle = child.stdout.take().map(|mut pipe| {
            thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = pipe.read_to_end(&mut buf);
                buf
            })
        });
        let stderr_handle = child.stderr.take().map(|mut pipe| {
            thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = pipe.read_to_end(&mut buf);
                buf
            })
        });

        let deadline = Instant::now() + timeout;
        let (status, timed_out) = loop {
            match child.try_wait() {
                Ok(Some(exit)) => break (exit.code(), false),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        break (None, true);
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(error)
                        .with_context(|| format!("waiting for {}", program.display()));
                }
            }
        };

        if let Some(handle) = stdin_handle {
            let _ = handle.join();
        }
        let stdout = stdout_handle
            .and_then(|handle| handle.join().ok())
            .unwrap_or_default();
        let mut stderr = stderr_handle
            .and_then(|handle| handle.join().ok())
            .unwrap_or_default();
        if timed_out {
            stderr.extend_from_slice(b"<timeout>");
        }

        sandbox.snapshot(status, stdout, stderr)
    }

    fn compare_runs(original: &CapturedRun, port: &CapturedRun) -> Report {
        let mut report = compare(&original.to_outcome(), &port.to_outcome());

        let has_call_diff = report
            .differences
            .iter()
            .any(|difference| difference.field == "fake_calls");
        if !has_call_diff && original.fake_call_details != port.fake_call_details {
            let index = original
                .fake_call_details
                .iter()
                .zip(&port.fake_call_details)
                .position(|(left, right)| left != right)
                .unwrap_or_else(|| {
                    original
                        .fake_call_details
                        .len()
                        .min(port.fake_call_details.len())
                });
            report.differences.push(Difference {
                field: "fake_calls",
                path: None,
                detail: format!(
                    "first metadata difference at call {index}; original {} calls, port {} calls",
                    original.fake_call_details.len(),
                    port.fake_call_details.len()
                ),
            });
        }

        let mut dir_paths: Vec<&String> = original.dirs.iter().chain(port.dirs.iter()).collect();
        dir_paths.sort();
        dir_paths.dedup();
        for path in dir_paths {
            let detail = match (original.dirs.contains(path), port.dirs.contains(path)) {
                (true, false) => Some("directory present in original, missing in port".to_string()),
                (false, true) => Some("directory missing in original, present in port".to_string()),
                _ => None,
            };
            if let Some(detail) = detail {
                report.differences.push(Difference {
                    field: "files",
                    path: Some(path.clone()),
                    detail,
                });
            }
        }

        let mut link_paths: Vec<&String> = original
            .symlinks
            .keys()
            .chain(port.symlinks.keys())
            .collect();
        link_paths.sort();
        link_paths.dedup();
        for path in link_paths {
            let detail = match (original.symlinks.get(path), port.symlinks.get(path)) {
                (Some(_), None) => Some("symlink present in original, missing in port".to_string()),
                (None, Some(_)) => Some("symlink missing in original, present in port".to_string()),
                (Some(left), Some(right)) if left != right => Some(format!(
                    "symlink target differs: original {left}, port {right}"
                )),
                _ => None,
            };
            if let Some(detail) = detail {
                report.differences.push(Difference {
                    field: "files",
                    path: Some(path.clone()),
                    detail,
                });
            }
        }

        report
    }

    pub fn run_compare_unix(
        original_script: &Path,
        port_program: &Path,
        case_path: &Path,
        options: &CompareOptions,
    ) -> Result<CompareReport> {
        let original_abs = absolute_path(original_script)?;
        let port_abs = absolute_path(port_program)?;
        let case_abs = absolute_path(case_path)?;
        if !original_abs.is_file() {
            bail!("original script not found: {}", original_abs.display());
        }
        if !port_abs.is_file() {
            bail!("port program not found: {}", port_abs.display());
        }
        let execute_bin = resolve_execute_bin(options)?;
        let manifest_dir = options
            .manifest_dir
            .as_deref()
            .map(absolute_path)
            .transpose()?;
        let cases = load_cases(&case_abs)?;
        let bash = Path::new("bash");

        let mut case_reports = Vec::with_capacity(cases.len());
        for (idx, case) in cases.iter().enumerate() {
            let name = case
                .name
                .clone()
                .unwrap_or_else(|| format!("case-{}", idx + 1));

            let mut bash_args = vec![original_abs.to_string_lossy().into_owned()];
            bash_args.extend(case.args.iter().cloned());

            let mut port_args = vec!["run".to_string(), port_abs.to_string_lossy().into_owned()];
            if let Some(dir) = &manifest_dir {
                port_args.push("--manifest-dir".to_string());
                port_args.push(dir.to_string_lossy().into_owned());
            }
            for (key, value) in &case.inputs {
                port_args.push("--input".to_string());
                port_args.push(format!("{key}={value}"));
            }
            if !case.args.is_empty() {
                port_args.push("--".to_string());
                port_args.extend(case.args.iter().cloned());
            }

            let original_sandbox = Sandbox::create(case, options)?;
            let port_sandbox = Sandbox::create(case, options)?;
            let original_run = run_once(bash, &bash_args, &original_sandbox, case, options)?;
            let port_run = run_once(&execute_bin, &port_args, &port_sandbox, case, options)?;
            let report = compare_runs(&original_run, &port_run);

            case_reports.push(CaseReport {
                name,
                report,
                original_status: original_run.status,
                port_status: port_run.status,
                original_calls: original_run.fake_call_details,
                port_calls: port_run.fake_call_details,
            });
        }

        Ok(CompareReport {
            protocol: PROTOCOL,
            original: original_script.display().to_string(),
            port: port_program.display().to_string(),
            case_path: case_path.display().to_string(),
            cases: case_reports,
        })
    }

    fn discover_external_commands(script_bytes: &[u8]) -> Result<Vec<String>> {
        let root = create_temp_dir("execute-compare-scan-")?;
        let scan_dir = root.join(".local").join("bin");
        let result = (|| -> Result<Vec<String>> {
            fs::create_dir_all(&scan_dir)?;
            let target = scan_dir.join("script.sh");
            fs::write(&target, script_bytes)?;
            let report = crate::migrate_scan::scan(&root).map_err(|error| anyhow!(error))?;
            let commands = report
                .entries
                .into_iter()
                .flat_map(|entry| entry.external_commands)
                .filter(|name| is_safe_fake_name(name))
                .collect::<BTreeSet<String>>()
                .into_iter()
                .collect();
            Ok(commands)
        })();
        let _ = remove_tree(&root);
        result
    }

    pub fn record_case_unix(
        original_script: &Path,
        args: &[String],
        output_case_path: &Path,
        options: &CompareOptions,
    ) -> Result<CompareCase> {
        let original_abs = absolute_path(original_script)?;
        if !original_abs.is_file() {
            bail!("original script not found: {}", original_abs.display());
        }
        let script_bytes = fs::read(&original_abs)
            .with_context(|| format!("reading {}", original_abs.display()))?;
        let discovered = discover_external_commands(&script_bytes)?;

        let mut fakes = BTreeMap::new();
        for name in discovered {
            fakes.insert(
                name,
                FakeSpec {
                    status: Some(0),
                    ..Default::default()
                },
            );
        }
        for (name, spec) in &options.fakes {
            fakes.insert(name.clone(), spec.clone());
        }

        let mut case = CompareCase {
            name: original_script
                .file_name()
                .map(|name| name.to_string_lossy().into_owned()),
            args: args.to_vec(),
            inputs: BTreeMap::new(),
            stdin: options.stdin.clone().unwrap_or_default(),
            env: options.env.clone(),
            files: options.files.clone(),
            fakes,
            expected_stdout: None,
            expected_stderr: None,
            expected_exit: None,
            recorded_calls: Vec::new(),
        };

        let sandbox = Sandbox::create(&case, options)?;
        let mut bash_args = vec![original_abs.to_string_lossy().into_owned()];
        bash_args.extend(args.iter().cloned());
        let observed = run_once(Path::new("bash"), &bash_args, &sandbox, &case, options)?;

        case.expected_stdout = Some(String::from_utf8_lossy(&observed.stdout).into_owned());
        case.expected_stderr = Some(String::from_utf8_lossy(&observed.stderr).into_owned());
        case.expected_exit = observed.status;
        case.recorded_calls = observed.fake_calls;

        if let Some(parent) = output_case_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("creating {}", parent.display()))?;
            }
        }
        let mut json_text = serde_json::to_string_pretty(&case)?;
        json_text.push('\n');
        fs::write(output_case_path, json_text)
            .with_context(|| format!("writing case file {}", output_case_path.display()))?;
        Ok(case)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Outcome {
        let mut files = BTreeMap::new();
        files.insert("out/result.txt".to_string(), b"done\n".to_vec());
        Outcome {
            status: Some(0),
            stdout: b"hello\n".to_vec(),
            stderr: Vec::new(),
            fake_calls: vec!["git status".to_string()],
            files,
        }
    }

    #[test]
    fn identical_outcomes_have_no_differences() {
        let report = compare(&sample(), &sample());
        assert!(report.is_identical());
        assert_eq!(report.to_json()["identical"], json!(true));
    }

    #[test]
    fn one_changed_stdout_byte_names_stdout() {
        let original = sample();
        let mut port = sample();
        port.stdout = b"hellO\n".to_vec();
        let report = compare(&original, &port);
        assert_eq!(report.differences.len(), 1);
        assert_eq!(report.differences[0].field, "stdout");
        assert_eq!(report.differences[0].path, None);
        assert!(report.differences[0].detail.contains("byte 4"));
    }

    #[test]
    fn stdout_length_difference_reports_the_shorter_length_as_offset() {
        let original = sample();
        let mut port = sample();
        port.stdout = b"hello".to_vec();
        let report = compare(&original, &port);
        assert_eq!(report.differences.len(), 1);
        assert!(report.differences[0].detail.contains("byte 5"));
    }

    #[test]
    fn status_and_call_log_differences_are_reported_in_order() {
        let original = sample();
        let mut port = sample();
        port.status = Some(2);
        port.fake_calls.push("rm -rf out".to_string());
        let report = compare(&original, &port);
        let fields: Vec<&str> = report.differences.iter().map(|d| d.field).collect();
        assert_eq!(fields, vec!["status", "fake_calls"]);
    }

    #[test]
    fn missing_and_changed_files_name_their_path() {
        let original = sample();
        let mut port = sample();
        port.files.clear();
        port.files
            .insert("out/extra.txt".to_string(), b"x".to_vec());
        let report = compare(&original, &port);
        let paths: Vec<Option<&str>> = report
            .differences
            .iter()
            .map(|d| d.path.as_deref())
            .collect();
        assert_eq!(paths, vec![Some("out/extra.txt"), Some("out/result.txt")]);
    }

    #[test]
    fn report_json_names_the_field() {
        let original = sample();
        let mut port = sample();
        port.stderr = b"oops".to_vec();
        let value = compare(&original, &port).to_json();
        assert_eq!(value["identical"], json!(false));
        assert_eq!(value["differences"][0]["field"], json!("stderr"));
        assert_eq!(value["differences"][0]["path"], Value::Null);
    }

    #[test]
    fn parse_fake_meta_log_handles_args_env_exit_and_sandbox_normalization() {
        let raw = b"CALL\0mytool\07\02\0greet\0/tmp/sb/file\0ENV\0HOME\0/tmp/sb/home\0END\0";
        let calls = parse_fake_meta_log(raw, b"/tmp/sb");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].tool, "mytool");
        assert_eq!(calls[0].exit_status, 7);
        assert_eq!(calls[0].args, vec!["greet", "<SANDBOX>/file"]);
        assert_eq!(
            calls[0].env.get("HOME").map(String::as_str),
            Some("<SANDBOX>/home")
        );
    }

    #[test]
    fn fake_script_quotes_outputs_and_filters_invalid_env_names() {
        let spec = FakeSpec {
            stdout: Some("it's ok\n".to_string()),
            stderr: Some("warn\n".to_string()),
            body: Some("exit 3".to_string()),
            status: None,
        };
        let rendered = fake_script(&spec, &["GOOD_KEY".to_string(), "BAD;KEY".to_string()]);
        assert!(rendered.contains("printf '%s' 'it'\\''s ok\n'"));
        assert!(rendered.contains("printf '%s' 'warn\n' >&2"));
        assert!(rendered.contains("GOOD_KEY"));
        assert!(!rendered.contains("BAD;KEY"));
    }

    #[test]
    fn load_cases_supports_single_and_versioned_formats() {
        let dir = tempfile::tempdir().unwrap();
        let single_path = dir.path().join("single.json");
        fs::write(
            &single_path,
            r#"{"args":["a"],"stdin":"in","env":{"K":"V"},"expected_exit":0,"recorded_calls":["t [a]"]}"#,
        )
        .unwrap();
        let single = load_cases(&single_path).unwrap();
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].args, vec!["a"]);
        assert_eq!(single[0].stdin, "in");
        assert_eq!(single[0].expected_exit, Some(0));

        let multi_path = dir.path().join("multi.json");
        fs::write(
            &multi_path,
            r#"{"version":1,"cases":[{"name":"one","argv":["x"]}]}"#,
        )
        .unwrap();
        let multi = load_cases(&multi_path).unwrap();
        assert_eq!(multi.len(), 1);
        assert_eq!(multi[0].name.as_deref(), Some("one"));
        assert_eq!(multi[0].args, vec!["x"]);
    }
}
