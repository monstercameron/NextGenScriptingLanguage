//! `execute test [PATH...]`: run `*.test.program` files and check their results.
//!
//! A test is `NAME.test.program` with an optional sibling `NAME.test.json`:
//!
//! ```json
//! {"inputs": {"name": "world"}, "arguments": [],
//!  "expect": {"status": 0, "stdout": "hello world", "files": {"out.txt": "hi"}}}
//! ```
//!
//! Each test runs `execute` in a fresh temporary working directory. A `fixtures/bin`
//! directory next to the test is prepended to `PATH`, so fake tools live beside the
//! tests. Declarative `fakes` create portable fake-tool shims in a private temporary
//! directory prepended ahead of `fixtures/bin`, recording every invocation as JSONL
//! (`{"tool":"...","args":[...]}`) so `expect.calls` and `expect.no_other_calls` can
//! assert tool calls. `EXECUTE_TEST_FIXTURES` names the `fixtures` directory.
//! `stdin` pipes UTF-8 input to the tested program, `env` sets extra environment
//! variables, and `timeout_ms` bounds the case runtime. `stdout` and `stderr` are exact
//! text comparisons; `stdout_bytes` compares raw stdout bytes against a hex string or
//! byte array; `stderr_contains` lists substrings that stderr must each contain.
//! `files` maps paths relative to the working directory to their exact contents.
//! `now` pins the injectable clock the tested program reads through `time.now` to a
//! fixed Unix epoch second (forwarded via `--now`); `execute test --now EPOCH` pins
//! every test that sets no `now` of its own. `--filter NAME` runs only the test named
//! NAME (the file name without `.test.program`); the others are reported as skipped.
//! `-j N` / `--jobs N` runs tests in parallel with deterministic ordered output,
//! `--list` prints discovered test names without executing them, and `--update`
//! rewrites golden `expect.stdout`/`expect.stderr` fields in place. Output is TAP 13
//! by default, and `--json` prints one document for agents. The exit status is 0 only
//! when every test passes.

use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const PROGRAM_SUFFIX: &str = ".test.program";
const MAX_DISCOVERY_DEPTH: usize = 32;
const MAX_JOBS: usize = 64;
const TIMEOUT_POLL_INTERVAL: Duration = Duration::from_millis(10);
const TIMEOUT_DRAIN_GRACE: Duration = Duration::from_millis(250);

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Sidecar {
    pub inputs: BTreeMap<String, String>,
    pub arguments: Vec<String>,
    /// UTF-8 content piped to the test program's standard input.
    pub stdin: Option<String>,
    /// Extra environment variables passed to the test program.
    pub env: BTreeMap<String, String>,
    /// Fixed Unix epoch second for the injectable clock this test's program
    /// reads through `time.now`. Overrides `execute test --now` for this test.
    pub now: Option<i64>,
    /// Maximum wall-clock duration for this test case in milliseconds.
    pub timeout_ms: Option<u64>,
    /// Declarative fake tools prepended to `PATH` for this test case.
    pub fakes: BTreeMap<String, FakeConfig>,
    pub expect: Expect,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct FakeConfig {
    pub stdout: String,
    pub stderr: String,
    #[serde(alias = "status")]
    pub exit: i32,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum BytesExpectation {
    Hex(String),
    Array(Vec<u8>),
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ExpectedCall {
    pub tool: String,
    #[serde(default)]
    pub args: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Expect {
    #[serde(default)]
    pub status: i32,
    #[serde(default)]
    pub stdout: Option<String>,
    /// Exact raw stdout bytes as a hex string (optional `0x` prefix and ASCII
    /// whitespace) or an array of byte values (`0..=255`).
    #[serde(default)]
    pub stdout_bytes: Option<BytesExpectation>,
    /// Exact stderr, compared the same way as `stdout`.
    #[serde(default)]
    pub stderr: Option<String>,
    /// Substrings that stderr must each contain.
    #[serde(default)]
    pub stderr_contains: Vec<String>,
    #[serde(default)]
    pub files: BTreeMap<String, String>,
    /// Expected fake-tool invocations in order.
    #[serde(default)]
    pub calls: Option<Vec<ExpectedCall>>,
    /// When true, fail if any fake-tool invocation outside `expect.calls` occurred
    /// (or any invocation at all when `expect.calls` is omitted).
    #[serde(default)]
    pub no_other_calls: bool,
}

pub struct Outcome {
    pub name: String,
    pub file: PathBuf,
    pub failures: Vec<String>,
    pub exit: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl Outcome {
    fn passed(&self) -> bool {
        self.failures.is_empty()
    }
}

/// Entry point for `execute test ...`. Exits with status 1 when any test fails.
pub fn cli(arguments: &[String]) -> Result<()> {
    let mut policy = crate::execution_policy_options::ExecutionPolicyOptions::default();
    let mut json = false;
    let mut list = false;
    let mut update = false;
    let mut jobs: Option<usize> = None;
    let mut manifest_dir: Option<PathBuf> = None;
    let mut now: Option<i64> = None;
    let mut filter: Option<String> = None;
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut index = 0;
    while index < arguments.len() {
        match arguments[index].as_str() {
            "--json" => json = true,
            "--list" => list = true,
            "--update" => update = true,
            "-j" | "--jobs" => {
                if jobs.is_some() {
                    bail!("--jobs may be specified only once");
                }
                index += 1;
                let value = arguments
                    .get(index)
                    .context("--jobs requires a positive integer")?;
                jobs = Some(parse_jobs(value)?);
            }
            option if option.starts_with("--jobs=") => {
                if jobs.is_some() {
                    bail!("--jobs may be specified only once");
                }
                jobs = Some(parse_jobs(&option["--jobs=".len()..])?);
            }
            option if option.starts_with("-j") && option.len() > 2 => {
                if jobs.is_some() {
                    bail!("--jobs may be specified only once");
                }
                jobs = Some(parse_jobs(&option[2..])?);
            }
            "--filter" => {
                if filter.is_some() {
                    bail!("--filter may be specified only once");
                }
                index += 1;
                filter = Some(
                    arguments
                        .get(index)
                        .context("--filter requires a test name")?
                        .clone(),
                );
            }
            "--now" => {
                if now.is_some() {
                    bail!("--now may be specified only once");
                }
                index += 1;
                let value = arguments
                    .get(index)
                    .context("--now requires a Unix epoch second")?;
                now = Some(
                    value
                        .parse::<i64>()
                        .map_err(|_| anyhow!("--now must be a Unix epoch second"))?,
                );
            }
            "--manifest-dir" => {
                index += 1;
                manifest_dir = Some(PathBuf::from(
                    arguments
                        .get(index)
                        .context("--manifest-dir requires a directory")?,
                ));
            }
            _ if policy.parse_option(arguments, &mut index)? => {}
            option if option.starts_with("--") => bail!("unknown test option {option:?}"),
            path => roots.push(PathBuf::from(path)),
        }
        index += 1;
    }
    policy.load()?;
    let manifest_dir = manifest_dir.map(std::fs::canonicalize).transpose()?;
    if roots.is_empty() {
        let tests = PathBuf::from("tests");
        roots.push(if tests.is_dir() {
            tests
        } else {
            PathBuf::from(".")
        });
    }
    let files = discover(&roots)?;
    if files.is_empty() {
        bail!("no {PROGRAM_SUFFIX} files found under the given paths");
    }
    let (files, not_run) = select_by_name(files, filter.as_deref())?;
    if list {
        let names: Vec<String> = files.iter().map(|file| test_name(file)).collect();
        if json {
            writeln!(io::stdout(), "{}", serde_json::to_string_pretty(&names)?)?;
        } else {
            for name in names {
                writeln!(io::stdout(), "{name}")?;
            }
        }
        return Ok(());
    }
    let executable = std::env::current_exe().context("locating the execute executable")?;
    let outcomes = run_all(
        &executable,
        &files,
        manifest_dir.as_deref(),
        &policy,
        now,
        jobs.unwrap_or(1),
        update,
    );
    let failed = outcomes.iter().filter(|outcome| !outcome.passed()).count();
    let output = if json {
        serde_json::to_string_pretty(&json_report(&outcomes, &not_run))?
    } else {
        tap_report(&outcomes, &not_run)
    };
    writeln!(io::stdout(), "{output}")?;
    if failed > 0 {
        std::process::exit(1);
    }
    Ok(())
}

fn parse_jobs(value: &str) -> Result<usize> {
    let jobs = value
        .parse::<usize>()
        .map_err(|_| anyhow!("--jobs must be a positive integer"))?;
    if jobs == 0 {
        bail!("--jobs must be at least 1");
    }
    Ok(jobs)
}

fn run_all(
    executable: &Path,
    files: &[PathBuf],
    manifest_dir: Option<&Path>,
    policy: &crate::execution_policy_options::ExecutionPolicyOptions,
    now: Option<i64>,
    jobs: usize,
    update: bool,
) -> Vec<Outcome> {
    let workers = jobs.clamp(1, MAX_JOBS).min(files.len().max(1));
    if workers <= 1 || files.len() <= 1 {
        return files
            .iter()
            .map(|file| run_one_outcome(executable, file, manifest_dir, policy, now, update))
            .collect();
    }
    let next = AtomicUsize::new(0);
    let (sender, receiver) = mpsc::channel();
    thread::scope(|scope| {
        for _ in 0..workers {
            let sender = sender.clone();
            let next = &next;
            scope.spawn(move || loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                if index >= files.len() {
                    break;
                }
                let outcome =
                    run_one_outcome(executable, &files[index], manifest_dir, policy, now, update);
                let _ = sender.send((index, outcome));
            });
        }
        drop(sender);
        let mut collected: Vec<(usize, Outcome)> = receiver.into_iter().collect();
        collected.sort_by_key(|(index, _)| *index);
        collected.into_iter().map(|(_, outcome)| outcome).collect()
    })
}

fn run_one_outcome(
    executable: &Path,
    file: &Path,
    manifest_dir: Option<&Path>,
    policy: &crate::execution_policy_options::ExecutionPolicyOptions,
    now: Option<i64>,
    update: bool,
) -> Outcome {
    match run_one(executable, file, manifest_dir, policy, now, update) {
        Ok(outcome) => outcome,
        Err(error) => Outcome {
            name: test_name(file),
            file: file.to_path_buf(),
            failures: vec![format!("could not run test: {error:#}")],
            exit: None,
            stdout: String::new(),
            stderr: String::new(),
        },
    }
}

/// Splits `files` into the tests that `filter` names and the names of the rest, which
/// are reported as not run. With no filter every test is selected. A filter that names
/// no test is an error that lists the tests that were found.
fn select_by_name(
    files: Vec<PathBuf>,
    filter: Option<&str>,
) -> Result<(Vec<PathBuf>, Vec<String>)> {
    let Some(wanted) = filter else {
        return Ok((files, Vec::new()));
    };
    let (selected, rest): (Vec<PathBuf>, Vec<PathBuf>) = files
        .into_iter()
        .partition(|file| test_name(file) == wanted);
    if selected.is_empty() {
        let found: Vec<String> = rest.iter().map(|file| test_name(file)).collect();
        bail!(
            "--filter {wanted:?} matches no test; tests found: {}",
            found.join(", ")
        );
    }
    let not_run = rest.iter().map(|file| test_name(file)).collect();
    Ok((selected, not_run))
}

/// Collect `*.test.program` files under each root, in sorted order.
pub fn discover(roots: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for root in roots {
        if root.is_file() {
            if !is_test_program(root) {
                bail!("{} is not a {PROGRAM_SUFFIX} file", root.display());
            }
            found.push(root.clone());
        } else if root.is_dir() {
            collect(root, 0, &mut found)?;
        } else {
            bail!("{} does not exist", root.display());
        }
    }
    found.sort();
    found.dedup();
    Ok(found)
}

fn collect(directory: &Path, depth: usize, found: &mut Vec<PathBuf>) -> Result<()> {
    if depth > MAX_DISCOVERY_DEPTH {
        bail!("test discovery exceeds {MAX_DISCOVERY_DEPTH} directory levels");
    }
    let mut entries: Vec<PathBuf> = fs::read_dir(directory)
        .with_context(|| format!("reading {}", directory.display()))?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<_>>()?;
    entries.sort();
    for path in entries {
        let hidden = path
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with('.'));
        if path.is_dir() {
            if !hidden {
                collect(&path, depth + 1, found)?;
            }
        } else if is_test_program(&path) {
            found.push(path);
        }
    }
    Ok(())
}

fn is_test_program(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name.to_string_lossy().ends_with(PROGRAM_SUFFIX))
}

/// `login.test.program` is reported as `login`.
pub fn test_name(file: &Path) -> String {
    file.file_name()
        .map(|name| {
            name.to_string_lossy()
                .trim_end_matches(PROGRAM_SUFFIX)
                .to_owned()
        })
        .unwrap_or_default()
}

/// The sidecar sits beside the program: `NAME.test.program` uses `NAME.test.json`.
pub fn sidecar_path(file: &Path) -> PathBuf {
    let name = file
        .file_name()
        .map(|name| {
            name.to_string_lossy()
                .trim_end_matches(".program")
                .to_owned()
        })
        .unwrap_or_default();
    file.with_file_name(format!("{name}.json"))
}

pub fn load_sidecar(file: &Path) -> Result<Sidecar> {
    let path = sidecar_path(file);
    if !path.exists() {
        return Ok(Sidecar::default());
    }
    let text = fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

fn run_one(
    executable: &Path,
    file: &Path,
    manifest_dir: Option<&Path>,
    policy: &crate::execution_policy_options::ExecutionPolicyOptions,
    now: Option<i64>,
    update: bool,
) -> Result<Outcome> {
    let sidecar = load_sidecar(file)?;
    let program = fs::canonicalize(file)?;
    // The guard removes the directory when this function returns, on success or error.
    let work = WorkDir::create()?;
    let (exit, stdout, stderr, failures) = run_in(
        executable,
        file,
        &program,
        &sidecar,
        manifest_dir,
        policy,
        now,
        update,
        work.path(),
    )?;
    Ok(Outcome {
        name: test_name(file),
        file: file.to_path_buf(),
        failures,
        exit,
        stdout,
        stderr,
    })
}

type RunResult = (Option<i32>, String, String, Vec<String>);

#[allow(clippy::too_many_arguments)]
fn run_in(
    executable: &Path,
    case_file: &Path,
    program: &Path,
    sidecar: &Sidecar,
    manifest_dir: Option<&Path>,
    policy: &crate::execution_policy_options::ExecutionPolicyOptions,
    now: Option<i64>,
    update: bool,
    work: &Path,
) -> Result<RunResult> {
    if sidecar.timeout_ms == Some(0) {
        bail!("timeout_ms must be greater than 0");
    }
    let timeout = sidecar.timeout_ms.map(Duration::from_millis);
    let need_fakes = !sidecar.fakes.is_empty()
        || sidecar.expect.calls.is_some()
        || sidecar.expect.no_other_calls;
    let fake_harness = if need_fakes {
        Some(FakeHarness::create(&sidecar.fakes)?)
    } else {
        None
    };

    let fixtures = program
        .parent()
        .map(|parent| parent.join("fixtures"))
        .unwrap_or_else(|| PathBuf::from("fixtures"));
    let mut command = Command::new(executable);
    command.current_dir(work).arg(program);
    // A per-test `now` wins over the run-wide `--now`; either is forwarded via
    // `--now` so it pins `time.now` even when `EXECUTE_NOW` is set in the environment.
    if let Some(pinned) = sidecar.now.or(now) {
        command.arg("--now").arg(pinned.to_string());
    }
    if let Some(manifest_dir) = manifest_dir {
        command.arg("--manifest-dir").arg(manifest_dir);
    }
    policy.forward(&mut command);
    for (name, value) in &sidecar.inputs {
        command.arg("--input").arg(format!("{name}={value}"));
    }
    if !sidecar.arguments.is_empty() {
        command.arg("--").args(&sidecar.arguments);
    }
    for (key, value) in &sidecar.env {
        command.env(key, value);
    }
    let bin = fixtures.join("bin");
    let mut path = std::ffi::OsString::new();
    let sep = if cfg!(windows) { ";" } else { ":" };
    if let Some(harness) = &fake_harness {
        path.push(&harness.bin_dir);
        path.push(sep);
    }
    if bin.is_dir() {
        path.push(&bin);
        path.push(sep);
    }
    path.push(
        sidecar
            .env
            .get("PATH")
            .map(std::ffi::OsString::from)
            .or_else(|| std::env::var_os("PATH"))
            .unwrap_or_default(),
    );
    command.env("PATH", path);
    command.env("EXECUTE_TEST_FIXTURES", fixtures);
    if let Some(harness) = &fake_harness {
        command.env("EXECUTE_TEST_CALL_LOG", &harness.call_log);
    }

    let capture = run_command_with_timeout(
        &mut command,
        sidecar.stdin.as_deref().map(str::as_bytes),
        timeout,
        executable,
    )?;
    let stdout = String::from_utf8_lossy(&capture.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&capture.stderr).into_owned();
    let exit = capture.exit;

    let mut failures = Vec::new();
    if capture.timed_out {
        let ms = sidecar.timeout_ms.unwrap_or(0);
        failures.push(format!("test timed out after {ms}ms"));
        return Ok((exit, stdout, stderr, failures));
    }

    let expected_status = sidecar.expect.status;
    if exit != Some(expected_status) {
        failures.push(format!(
            "exit status {} but expected {expected_status}",
            exit.map_or("none (killed by a signal)".to_owned(), |code| code
                .to_string())
        ));
    }
    let (updated_stdout, updated_stderr) = if update && exit == Some(expected_status) {
        update_sidecar(case_file, &stdout, &stderr)?
    } else {
        (false, false)
    };
    if !updated_stdout {
        failures.extend(stream_failures(
            "stdout",
            &stdout,
            sidecar.expect.stdout.as_deref(),
            &[],
        ));
    }
    failures.extend(stdout_bytes_failures(
        &capture.stdout,
        sidecar.expect.stdout_bytes.as_ref(),
    )?);
    if !updated_stderr {
        failures.extend(stream_failures(
            "stderr",
            &stderr,
            sidecar.expect.stderr.as_deref(),
            &sidecar.expect.stderr_contains,
        ));
    } else {
        failures.extend(stream_failures(
            "stderr",
            &stderr,
            None,
            &sidecar.expect.stderr_contains,
        ));
    }
    for (relative, expected) in &sidecar.expect.files {
        let path = work.join(relative);
        match fs::read_to_string(&path) {
            Ok(actual) if &actual == expected => {}
            Ok(actual) => failures.push(format!(
                "{relative} is {actual:?} but expected {expected:?}"
            )),
            Err(_) => failures.push(format!("{relative} was not created")),
        }
    }
    if sidecar.expect.calls.is_some() || sidecar.expect.no_other_calls {
        let actual_calls = match &fake_harness {
            Some(harness) => parse_call_log(&harness.call_log)?,
            None => Vec::new(),
        };
        failures.extend(call_failures(
            &actual_calls,
            sidecar.expect.calls.as_deref(),
            sidecar.expect.no_other_calls,
        ));
    }
    Ok((exit, stdout, stderr, failures))
}

struct ChildCapture {
    exit: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    timed_out: bool,
}

fn run_command_with_timeout(
    command: &mut Command,
    stdin_bytes: Option<&[u8]>,
    timeout: Option<Duration>,
    executable: &Path,
) -> Result<ChildCapture> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    if stdin_bytes.is_some() {
        command.stdin(Stdio::piped());
    } else {
        command.stdin(Stdio::null());
    }
    let mut child = command
        .spawn()
        .with_context(|| format!("starting {}", executable.display()))?;

    let stdout_handle = child.stdout.take();
    let (stdout_tx, stdout_rx) = mpsc::channel();
    let stdout_thread = thread::spawn(move || {
        let mut buffer = Vec::new();
        if let Some(mut reader) = stdout_handle {
            let _ = reader.read_to_end(&mut buffer);
        }
        let _ = stdout_tx.send(buffer);
    });

    let stderr_handle = child.stderr.take();
    let (stderr_tx, stderr_rx) = mpsc::channel();
    let stderr_thread = thread::spawn(move || {
        let mut buffer = Vec::new();
        if let Some(mut reader) = stderr_handle {
            let _ = reader.read_to_end(&mut buffer);
        }
        let _ = stderr_tx.send(buffer);
    });

    let stdin_thread = if let Some(bytes) = stdin_bytes {
        let owned = bytes.to_vec();
        let stdin_handle = child.stdin.take();
        Some(thread::spawn(move || {
            if let Some(mut writer) = stdin_handle {
                let _ = writer.write_all(&owned);
            }
        }))
    } else {
        None
    };

    let (exit, timed_out) = if let Some(limit) = timeout {
        let deadline = Instant::now() + limit;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => break (status.code(), false),
                Ok(None) => {
                    let now = Instant::now();
                    if now >= deadline {
                        let _ = child.kill();
                        let status = child.wait().ok();
                        break (status.and_then(|s| s.code()), true);
                    }
                    let remaining = deadline.saturating_duration_since(now);
                    thread::sleep(remaining.min(TIMEOUT_POLL_INTERVAL));
                }
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(error)
                        .with_context(|| format!("waiting for {}", executable.display()));
                }
            }
        }
    } else {
        let status = child
            .wait()
            .with_context(|| format!("waiting for {}", executable.display()))?;
        (status.code(), false)
    };

    let stdout = if timed_out {
        stdout_rx
            .recv_timeout(TIMEOUT_DRAIN_GRACE)
            .unwrap_or_default()
    } else {
        let _ = stdout_thread.join();
        stdout_rx.try_recv().unwrap_or_default()
    };
    let stderr = if timed_out {
        stderr_rx
            .recv_timeout(TIMEOUT_DRAIN_GRACE)
            .unwrap_or_default()
    } else {
        let _ = stderr_thread.join();
        stderr_rx.try_recv().unwrap_or_default()
    };
    if !timed_out {
        if let Some(handle) = stdin_thread {
            let _ = handle.join();
        }
    }
    Ok(ChildCapture {
        exit,
        stdout,
        stderr,
        timed_out,
    })
}

struct FakeHarness {
    _root: WorkDir,
    bin_dir: PathBuf,
    call_log: PathBuf,
}

impl FakeHarness {
    fn create(fakes: &BTreeMap<String, FakeConfig>) -> Result<Self> {
        for tool in fakes.keys() {
            validate_fake_tool_name(tool)?;
        }
        let root = WorkDir::create()?;
        let bin_dir = root.path().join("bin");
        let data_dir = root.path().join("data");
        let call_log = root.path().join("calls.jsonl");
        fs::create_dir(&bin_dir)
            .with_context(|| format!("creating fake bin directory {}", bin_dir.display()))?;
        fs::create_dir(&data_dir)
            .with_context(|| format!("creating fake data directory {}", data_dir.display()))?;
        fs::write(&call_log, b"")
            .with_context(|| format!("creating fake call log {}", call_log.display()))?;
        for (index, (tool, config)) in fakes.iter().enumerate() {
            let stdout_file = data_dir.join(format!("{index}.stdout"));
            let stderr_file = data_dir.join(format!("{index}.stderr"));
            fs::write(&stdout_file, config.stdout.as_bytes())
                .with_context(|| format!("writing fake stdout {}", stdout_file.display()))?;
            fs::write(&stderr_file, config.stderr.as_bytes())
                .with_context(|| format!("writing fake stderr {}", stderr_file.display()))?;
            write_fake_shim(
                &bin_dir,
                tool,
                &call_log,
                &stdout_file,
                &stderr_file,
                config.exit,
            )?;
        }
        Ok(Self {
            _root: root,
            bin_dir,
            call_log,
        })
    }
}

fn validate_fake_tool_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        bail!("invalid fake tool name {name:?}");
    }
    Ok(())
}

#[cfg(unix)]
fn sh_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[cfg(unix)]
fn write_fake_shim(
    bin_dir: &Path,
    tool: &str,
    call_log: &Path,
    stdout_file: &Path,
    stderr_file: &Path,
    exit: i32,
) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let tool_json = serde_json::to_string(tool)?;
    let script = format!(
        "#!/bin/sh\n\
         _log={log}\n\
         _line=$(printf '{{\"tool\":%s,\"args\":[' {tool_json_arg})\n\
         _sep=''\n\
         for _a in \"$@\"; do\n\
           _ea=$(LC_ALL=C printf '%sx' \"$_a\" | LC_ALL=C awk '\n\
             BEGIN {{\n\
               ORS = \"\"\n\
               for (i = 1; i < 32; i++) {{\n\
                 c = sprintf(\"%c\", i)\n\
                 if (i == 8) esc[c] = \"\\\\b\"\n\
                 else if (i == 9) esc[c] = \"\\\\t\"\n\
                 else if (i == 10) esc[c] = \"\\\\n\"\n\
                 else if (i == 12) esc[c] = \"\\\\f\"\n\
                 else if (i == 13) esc[c] = \"\\\\r\"\n\
                 else esc[c] = sprintf(\"\\\\u%04x\", i)\n\
               }}\n\
               esc[\"\\\\\"] = \"\\\\\\\\\"\n\
               esc[\"\\\"\"] = \"\\\\\\\"\"\n\
             }}\n\
             {{ buf = buf (NR > 1 ? \"\\n\" : \"\") $0 }}\n\
             END {{\n\
               n = length(buf) - 1\n\
               for (i = 1; i <= n; i++) {{\n\
                 c = substr(buf, i, 1)\n\
                 if (c in esc) printf \"%s\", esc[c]\n\
                 else printf \"%s\", c\n\
               }}\n\
             }}\n\
           ')\n\
           _line=\"${{_line}}${{_sep}}\\\"${{_ea}}\\\"\"\n\
           _sep=','\n\
         done\n\
         printf '%s]}}\\n' \"$_line\" >> \"$_log\"\n\
         cat {stdout_path}\n\
         cat {stderr_path} >&2\n\
         exit {exit}\n",
        log = sh_single_quote(&call_log.to_string_lossy()),
        tool_json_arg = sh_single_quote(&tool_json),
        stdout_path = sh_single_quote(&stdout_file.to_string_lossy()),
        stderr_path = sh_single_quote(&stderr_file.to_string_lossy()),
        exit = exit,
    );
    let shim_path = bin_dir.join(tool);
    fs::write(&shim_path, script)
        .with_context(|| format!("writing fake shim {}", shim_path.display()))?;
    fs::set_permissions(&shim_path, fs::Permissions::from_mode(0o755))
        .with_context(|| format!("setting permissions on fake shim {}", shim_path.display()))?;
    Ok(())
}

#[cfg(windows)]
fn ps_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

#[cfg(windows)]
fn write_fake_shim(
    bin_dir: &Path,
    tool: &str,
    call_log: &Path,
    stdout_file: &Path,
    stderr_file: &Path,
    exit: i32,
) -> Result<()> {
    let ps_script = format!(
        "$log = {log}\n\
         $tool = {tool}\n\
         $out = {stdout_path}\n\
         $err = {stderr_path}\n\
         $entry = [ordered]@{{ tool = $tool; args = @($args) }} | ConvertTo-Json -Compress\n\
         [System.IO.File]::AppendAllText($log, $entry + \"`n\", [System.Text.UTF8Encoding]::new($false))\n\
         if (Test-Path -LiteralPath $out) {{ [Console]::Out.Write([System.IO.File]::ReadAllText($out)) }}\n\
         if (Test-Path -LiteralPath $err) {{ [Console]::Error.Write([System.IO.File]::ReadAllText($err)) }}\n\
         exit {exit}\n",
        log = ps_single_quote(&call_log.to_string_lossy()),
        tool = ps_single_quote(tool),
        stdout_path = ps_single_quote(&stdout_file.to_string_lossy()),
        stderr_path = ps_single_quote(&stderr_file.to_string_lossy()),
        exit = exit,
    );
    let ps_path = stdout_file.with_extension("ps1");
    fs::write(&ps_path, ps_script)
        .with_context(|| format!("writing fake helper {}", ps_path.display()))?;
    let cmd_script = format!(
        "@echo off\r\npowershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -File \"{}\" %*\r\n",
        ps_path.display()
    );
    let shim_path = bin_dir.join(format!("{tool}.cmd"));
    fs::write(&shim_path, cmd_script)
        .with_context(|| format!("writing fake shim {}", shim_path.display()))?;
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn write_fake_shim(
    _bin_dir: &Path,
    _tool: &str,
    _call_log: &Path,
    _stdout_file: &Path,
    _stderr_file: &Path,
    _exit: i32,
) -> Result<()> {
    bail!("declarative fakes are not supported on this platform")
}

fn parse_call_log(path: &Path) -> Result<Vec<ExpectedCall>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error).with_context(|| format!("reading fake call log {}", path.display()))
        }
    };
    parse_call_log_text(&text)
}

fn parse_call_log_text(text: &str) -> Result<Vec<ExpectedCall>> {
    let mut calls = Vec::new();
    for (line_number, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let call: ExpectedCall = serde_json::from_str(line)
            .with_context(|| format!("parsing fake call log line {}", line_number + 1))?;
        calls.push(call);
    }
    Ok(calls)
}

fn format_call(call: &ExpectedCall) -> String {
    format!("{} {:?}", call.tool, call.args)
}

fn format_calls(calls: &[ExpectedCall]) -> String {
    if calls.is_empty() {
        "[]".to_owned()
    } else {
        calls.iter().map(format_call).collect::<Vec<_>>().join(", ")
    }
}

fn call_failures(
    actual: &[ExpectedCall],
    expected: Option<&[ExpectedCall]>,
    no_other_calls: bool,
) -> Vec<String> {
    if expected.is_none() && !no_other_calls {
        return Vec::new();
    }
    if no_other_calls {
        let expected = expected.unwrap_or(&[]);
        if actual == expected {
            return Vec::new();
        }
        let mut failures = Vec::new();
        let shared = actual.len().min(expected.len());
        for index in 0..shared {
            if actual[index] != expected[index] {
                failures.push(format!(
                    "call {} was {} but expected {}",
                    index + 1,
                    format_call(&actual[index]),
                    format_call(&expected[index])
                ));
            }
        }
        if actual.len() > expected.len() {
            failures.push(format!(
                "unexpected extra call(s): {}",
                format_calls(&actual[expected.len()..])
            ));
        } else if actual.len() < expected.len() {
            failures.push(format!(
                "missing expected call(s): {}",
                format_calls(&expected[actual.len()..])
            ));
        }
        return failures;
    }
    let expected = expected.unwrap_or(&[]);
    let mut cursor = 0;
    for (index, wanted) in expected.iter().enumerate() {
        match actual[cursor..].iter().position(|seen| seen == wanted) {
            Some(offset) => cursor += offset + 1,
            None => {
                return vec![format!(
                    "expected call {} ({}) was not observed in order; actual calls: {}",
                    index + 1,
                    format_call(wanted),
                    format_calls(actual)
                )];
            }
        }
    }
    Vec::new()
}

fn decode_hex_bytes(input: &str) -> Result<Vec<u8>> {
    let trimmed = input.trim();
    let digits: String = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed)
        .chars()
        .filter(|ch| !ch.is_ascii_whitespace())
        .collect();
    if digits.len() % 2 != 0 {
        bail!("expect.stdout_bytes hex string has an odd number of digits");
    }
    let mut out = Vec::with_capacity(digits.len() / 2);
    for pair in digits.as_bytes().chunks_exact(2) {
        let high = hex_nibble(pair[0]).ok_or_else(|| {
            anyhow!(
                "invalid hex character {:?} in expect.stdout_bytes",
                pair[0] as char
            )
        })?;
        let low = hex_nibble(pair[1]).ok_or_else(|| {
            anyhow!(
                "invalid hex character {:?} in expect.stdout_bytes",
                pair[1] as char
            )
        })?;
        out.push((high << 4) | low);
    }
    Ok(out)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn format_hex_preview(bytes: &[u8]) -> String {
    const LIMIT: usize = 64;
    let preview: String = bytes
        .iter()
        .take(LIMIT)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    if bytes.len() > LIMIT {
        format!("{preview}... ({} bytes total)", bytes.len())
    } else {
        preview
    }
}

fn stdout_bytes_failures(
    actual: &[u8],
    expected: Option<&BytesExpectation>,
) -> Result<Vec<String>> {
    let Some(expected) = expected else {
        return Ok(Vec::new());
    };
    let expected_bytes = match expected {
        BytesExpectation::Hex(hex) => decode_hex_bytes(hex)?,
        BytesExpectation::Array(bytes) => bytes.clone(),
    };
    if actual == expected_bytes.as_slice() {
        Ok(Vec::new())
    } else {
        Ok(vec![format!(
            "stdout bytes {} ({} bytes) but expected {} ({} bytes)",
            format_hex_preview(actual),
            actual.len(),
            format_hex_preview(&expected_bytes),
            expected_bytes.len()
        )])
    }
}

fn update_sidecar(file: &Path, stdout: &str, stderr: &str) -> Result<(bool, bool)> {
    let path = sidecar_path(file);
    let existed = path.exists();
    let mut doc: Value = if existed {
        let text =
            fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?
    } else {
        json!({ "expect": { "status": 0 } })
    };
    let root = doc
        .as_object_mut()
        .ok_or_else(|| anyhow!("sidecar {} must be a JSON object", path.display()))?;
    let expect_value = root.entry("expect").or_insert_with(|| json!({}));
    let expect = expect_value.as_object_mut().ok_or_else(|| {
        anyhow!(
            "sidecar {} expect field must be a JSON object",
            path.display()
        )
    })?;
    let has_stdout = expect.contains_key("stdout");
    let has_stderr = expect.contains_key("stderr");
    let has_other_expect = expect.contains_key("stdout_bytes")
        || expect.contains_key("stderr_contains")
        || expect.contains_key("files")
        || expect.contains_key("calls")
        || expect.contains_key("no_other_calls");
    let mut updated_stdout = false;
    let mut updated_stderr = false;
    if has_stdout {
        expect.insert("stdout".to_owned(), Value::String(stdout.to_owned()));
        updated_stdout = true;
    }
    if has_stderr {
        expect.insert("stderr".to_owned(), Value::String(stderr.to_owned()));
        updated_stderr = true;
    }
    if !has_stdout && !has_stderr && !has_other_expect {
        if !stdout.is_empty() {
            expect.insert("stdout".to_owned(), Value::String(stdout.to_owned()));
            updated_stdout = true;
        }
        if !stderr.is_empty() {
            expect.insert("stderr".to_owned(), Value::String(stderr.to_owned()));
            updated_stderr = true;
        }
    }
    if updated_stdout || updated_stderr || !existed {
        let mut rendered = serde_json::to_string_pretty(&doc)?;
        rendered.push('\n');
        write_sidecar_file(&path, rendered.as_bytes())?;
    }
    Ok((updated_stdout, updated_stderr))
}

fn write_sidecar_file(path: &Path, bytes: &[u8]) -> Result<()> {
    #[cfg(unix)]
    {
        let mut random = [0u8; 8];
        getrandom::fill(&mut random).map_err(|error| anyhow!("random temp file name: {error}"))?;
        let suffix: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
        let temp_name = format!(
            ".{}.tmp-{suffix}",
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "sidecar".to_owned())
        );
        let temp_path = path.with_file_name(temp_name);
        fs::write(&temp_path, bytes).with_context(|| format!("writing {}", temp_path.display()))?;
        if let Err(error) = fs::rename(&temp_path, path) {
            let _ = fs::remove_file(&temp_path);
            return Err(error).with_context(|| format!("replacing {}", path.display()));
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        fs::write(path, bytes).with_context(|| format!("writing {}", path.display()))
    }
}

/// Checks one captured stream against its expectations and returns one message per failed
/// check. `exact`, when set, must equal `actual` byte for byte; each entry of `contains`
/// must occur somewhere in `actual`. Pure, so it is tested without starting a program.
fn stream_failures(
    label: &str,
    actual: &str,
    exact: Option<&str>,
    contains: &[String],
) -> Vec<String> {
    let mut failures = Vec::new();
    if let Some(expected) = exact {
        if actual != expected {
            failures.push(format!("{label} {actual:?} but expected {expected:?}"));
        }
    }
    for needle in contains {
        if !actual.contains(needle.as_str()) {
            failures.push(format!("{label} {actual:?} does not contain {needle:?}"));
        }
    }
    failures
}

/// A private working directory for one test. Its name carries 16 random bytes, and it is
/// created with `DirBuilder` rather than `create_dir_all`, so an existing path (or a
/// planted symbolic link) is an error rather than a directory the test would reuse. On Unix
/// the directory is mode 0700. The guard removes the tree when dropped.
pub struct WorkDir {
    path: PathBuf,
}

const WORK_DIR_ATTEMPTS: usize = 8;

impl WorkDir {
    pub fn create() -> Result<Self> {
        Self::create_in(&std::env::temp_dir())
    }

    fn create_in(parent: &Path) -> Result<Self> {
        for _ in 0..WORK_DIR_ATTEMPTS {
            let mut random = [0u8; 16];
            getrandom::fill(&mut random)
                .map_err(|error| anyhow!("random directory name: {error}"))?;
            let name: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
            let path = parent.join(format!("execute-test-{name}"));
            // `mut` is needed only where the Unix mode is set below.
            #[allow(unused_mut)]
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(error).with_context(|| format!("creating {}", path.display()))
                }
            }
        }
        bail!("could not create a unique test directory after {WORK_DIR_ATTEMPTS} attempts")
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        // A failure here leaves files behind but cannot change the test result.
        let _ = remove_tree(&self.path);
    }
}

/// Remove a directory tree without following symbolic links: a link is removed as a
/// link, and its target is left alone.
pub fn remove_tree(path: &Path) -> std::io::Result<()> {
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

/// TAP 13. Strings in diagnostics are JSON-quoted, which is valid YAML. Tests named in
/// `not_run` follow the run tests as skipped.
pub fn tap_report(outcomes: &[Outcome], not_run: &[String]) -> String {
    let mut lines = vec![
        "TAP version 13".to_owned(),
        format!("1..{}", outcomes.len() + not_run.len()),
    ];
    for (index, outcome) in outcomes.iter().enumerate() {
        let number = index + 1;
        if outcome.passed() {
            lines.push(format!("ok {number} - {}", outcome.name));
        } else {
            lines.push(format!("not ok {number} - {}", outcome.name));
            lines.push("  ---".to_owned());
            lines.push(format!(
                "  file: {}",
                json!(outcome.file.display().to_string())
            ));
            lines.push("  failures:".to_owned());
            for failure in &outcome.failures {
                lines.push(format!("    - {}", json!(failure)));
            }
            if !outcome.stderr.is_empty() {
                lines.push(format!("  stderr: {}", json!(outcome.stderr)));
            }
            lines.push("  ...".to_owned());
        }
    }
    for (offset, name) in not_run.iter().enumerate() {
        let number = outcomes.len() + offset + 1;
        lines.push(format!(
            "ok {number} - {name} # SKIP not selected by --filter"
        ));
    }
    lines.join("\n")
}

/// The JSON document: one entry per test, the names `--filter` left out, and a summary.
pub fn json_report(outcomes: &[Outcome], not_run: &[String]) -> Value {
    let passed = outcomes.iter().filter(|outcome| outcome.passed()).count();
    json!({
        "protocol": "execute.test/1",
        "summary": {
            "total": outcomes.len(),
            "passed": passed,
            "failed": outcomes.len() - passed,
        },
        "tests": outcomes.iter().map(|outcome| json!({
            "name": outcome.name,
            "file": outcome.file.display().to_string(),
            "status": if outcome.passed() { "pass" } else { "fail" },
            "exit": outcome.exit,
            "stdout": outcome.stdout,
            "failures": outcome.failures,
        })).collect::<Vec<_>>(),
        "not_run": not_run,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_directory_is_created_private_and_removed() {
        let parent = tempfile::tempdir().unwrap();
        let path;
        {
            let work = WorkDir::create_in(parent.path()).unwrap();
            path = work.path().to_path_buf();
            assert!(path.is_dir());
            assert!(path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("execute-test-"));
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(
                    fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                    0o700
                );
            }
            fs::write(path.join("file.txt"), "x").unwrap();
            fs::create_dir(path.join("nested")).unwrap();
            fs::write(path.join("nested/inner.txt"), "y").unwrap();
        }
        assert!(!path.exists(), "the guard removes the tree on drop");
    }

    #[cfg(unix)]
    #[test]
    fn removing_a_work_directory_does_not_follow_symlinks() {
        use std::os::unix::fs::symlink;
        let parent = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("keep.txt"), "keep").unwrap();
        let path;
        {
            let work = WorkDir::create_in(parent.path()).unwrap();
            path = work.path().to_path_buf();
            symlink(outside.path(), path.join("link")).unwrap();
        }
        assert!(!path.exists());
        assert_eq!(
            fs::read_to_string(outside.path().join("keep.txt")).unwrap(),
            "keep"
        );
    }

    #[test]
    fn names_and_sidecars_follow_the_test_file() {
        let file = Path::new("tests/login.test.program");
        assert_eq!(test_name(file), "login");
        assert_eq!(sidecar_path(file), PathBuf::from("tests/login.test.json"));
    }

    #[test]
    fn sidecar_rejects_unknown_fields_and_defaults_to_success() {
        let parsed: Sidecar = serde_json::from_str(r#"{"inputs": {"a": "b"}}"#).unwrap();
        assert_eq!(parsed.expect.status, 0);
        assert_eq!(parsed.inputs["a"], "b");
        assert!(serde_json::from_str::<Sidecar>(r#"{"expected": 1}"#).is_err());
        assert!(serde_json::from_str::<Sidecar>(r#"{"expect": {"stdot": "x"}}"#).is_err());
    }

    #[test]
    fn sidecar_accepts_stderr_expectations_and_rejects_near_misses() {
        let parsed: Sidecar = serde_json::from_str(
            r#"{"expect": {"stderr": "warn\n", "stderr_contains": ["disk", "full"]}}"#,
        )
        .unwrap();
        assert_eq!(parsed.expect.stderr.as_deref(), Some("warn\n"));
        assert_eq!(parsed.expect.stderr_contains, vec!["disk", "full"]);
        let misspelt = r#"{"expect": {"stderr_contain": ["x"]}}"#;
        assert!(serde_json::from_str::<Sidecar>(misspelt).is_err());
        let wrong_type = r#"{"expect": {"stderr": ["x"]}}"#;
        assert!(serde_json::from_str::<Sidecar>(wrong_type).is_err());
    }

    #[test]
    fn sidecar_accepts_parity_fields_and_fakes() {
        let parsed: Sidecar = serde_json::from_str(
            r#"{
                "stdin": "hello\n",
                "env": {"FOO": "bar"},
                "now": 1791970860,
                "timeout_ms": 500,
                "fakes": {"hyprctl": {"stdout": "ok", "stderr": "warn", "exit": 2}},
                "expect": {
                    "stdout_bytes": "0xff 00 0a",
                    "calls": [{"tool": "hyprctl", "args": ["dispatch", "exec"]}],
                    "no_other_calls": true
                }
            }"#,
        )
        .unwrap();
        assert_eq!(parsed.stdin.as_deref(), Some("hello\n"));
        assert_eq!(parsed.env.get("FOO").map(String::as_str), Some("bar"));
        assert_eq!(parsed.now, Some(1_791_970_860));
        assert_eq!(parsed.timeout_ms, Some(500));
        assert_eq!(parsed.fakes["hyprctl"].exit, 2);
        assert_eq!(
            parsed.expect.stdout_bytes,
            Some(BytesExpectation::Hex("0xff 00 0a".to_owned()))
        );
        assert!(parsed.expect.no_other_calls);
        assert_eq!(parsed.expect.calls.as_ref().unwrap().len(), 1);
    }

    #[test]
    fn stdout_bytes_supports_hex_and_arrays() {
        let hex = BytesExpectation::Hex("0xFF 00 0a".to_owned());
        assert!(stdout_bytes_failures(&[0xff, 0x00, 0x0a], Some(&hex))
            .unwrap()
            .is_empty());
        assert_eq!(
            stdout_bytes_failures(&[0xff, 0x01], Some(&hex))
                .unwrap()
                .len(),
            1
        );
        let arr = BytesExpectation::Array(vec![0xff, 0x00, 0x0a]);
        assert!(stdout_bytes_failures(&[0xff, 0x00, 0x0a], Some(&arr))
            .unwrap()
            .is_empty());
        assert!(decode_hex_bytes("abc").is_err());
        assert!(decode_hex_bytes("zz").is_err());
        assert_eq!(decode_hex_bytes("").unwrap(), Vec::<u8>::new());
    }

    #[test]
    fn call_matching_respects_no_other_calls_and_order() {
        let a = ExpectedCall {
            tool: "a".into(),
            args: vec!["1".into()],
        };
        let b = ExpectedCall {
            tool: "b".into(),
            args: vec!["2".into()],
        };
        let x = ExpectedCall {
            tool: "x".into(),
            args: vec![],
        };
        let actual = vec![a.clone(), x, b.clone()];
        let expected = vec![a.clone(), b.clone()];
        assert!(call_failures(&actual, Some(&expected), false).is_empty());
        assert!(!call_failures(&actual, Some(&expected), true).is_empty());
        assert!(!call_failures(&[b, a], Some(&expected), false).is_empty());
        assert!(call_failures(&[], None, true).is_empty());
        assert!(!call_failures(&actual, None, true).is_empty());
    }

    #[test]
    fn stderr_exact_match_is_byte_for_byte() {
        assert!(stream_failures("stderr", "warn\n", Some("warn\n"), &[]).is_empty());
        assert_eq!(
            stream_failures("stderr", "warn\n", Some("warn"), &[]),
            vec![r#"stderr "warn\n" but expected "warn""#.to_string()]
        );
        assert_eq!(
            stream_failures("stderr", "", Some("warn\n"), &[]),
            vec![r#"stderr "" but expected "warn\n""#.to_string()]
        );
    }

    #[test]
    fn stderr_contains_checks_each_substring() {
        let needles = vec!["disk".to_string(), "full".to_string()];
        assert!(stream_failures("stderr", "disk is full", None, &needles).is_empty());
        assert_eq!(
            stream_failures("stderr", "disk is low", None, &needles),
            vec![r#"stderr "disk is low" does not contain "full""#.to_string()]
        );
        // Both substrings missing gives two messages, one per failed check.
        assert_eq!(stream_failures("stderr", "", None, &needles).len(), 2);
    }

    #[test]
    fn stream_checks_are_skipped_when_nothing_is_expected() {
        assert!(stream_failures("stdout", "anything", None, &[]).is_empty());
    }

    #[test]
    fn tap_marks_failures_and_keeps_order() {
        let outcomes = vec![
            Outcome {
                name: "a".into(),
                file: PathBuf::from("a.test.program"),
                failures: vec![],
                exit: Some(0),
                stdout: "ok".into(),
                stderr: String::new(),
            },
            Outcome {
                name: "b".into(),
                file: PathBuf::from("b.test.program"),
                failures: vec!["exit status 1 but expected 0".into()],
                exit: Some(1),
                stdout: String::new(),
                stderr: "boom".into(),
            },
        ];
        let tap = tap_report(&outcomes, &[]);
        assert!(
            tap.starts_with("TAP version 13\n1..2\nok 1 - a\nnot ok 2 - b\n"),
            "{tap}"
        );
        assert!(tap.contains("stderr: \"boom\""), "{tap}");
        let json = json_report(&outcomes, &[]);
        assert_eq!(json["summary"]["failed"], 1);
        assert_eq!(json["tests"][1]["status"], "fail");
    }

    #[test]
    fn filter_selects_one_test_and_names_the_rest_as_not_run() {
        let files = vec![
            PathBuf::from("tests/a.test.program"),
            PathBuf::from("tests/b.test.program"),
            PathBuf::from("tests/c.test.program"),
        ];
        let (selected, not_run) = select_by_name(files.clone(), Some("b")).unwrap();
        assert_eq!(selected, vec![PathBuf::from("tests/b.test.program")]);
        assert_eq!(not_run, vec!["a", "c"]);
        let (all, none) = select_by_name(files.clone(), None).unwrap();
        assert_eq!(all, files);
        assert!(none.is_empty());
    }

    #[test]
    fn filter_naming_no_test_lists_the_tests_found() {
        let files = vec![
            PathBuf::from("a.test.program"),
            PathBuf::from("b.test.program"),
        ];
        let error = select_by_name(files, Some("zz")).unwrap_err().to_string();
        assert!(error.contains("matches no test"), "{error}");
        assert!(error.contains("a, b"), "{error}");
    }

    #[test]
    fn tap_numbers_not_run_tests_as_skipped_after_the_run_ones() {
        let outcomes = vec![Outcome {
            name: "b".into(),
            file: PathBuf::from("b.test.program"),
            failures: vec![],
            exit: Some(0),
            stdout: String::new(),
            stderr: String::new(),
        }];
        let not_run = vec!["a".to_string(), "c".to_string()];
        let tap = tap_report(&outcomes, &not_run);
        assert!(tap.starts_with("TAP version 13\n1..3\nok 1 - b\n"), "{tap}");
        assert!(
            tap.contains("ok 2 - a # SKIP not selected by --filter"),
            "{tap}"
        );
        assert!(
            tap.contains("ok 3 - c # SKIP not selected by --filter"),
            "{tap}"
        );
        assert_eq!(json_report(&outcomes, &not_run)["not_run"][1], "c");
    }

    #[test]
    fn discovery_finds_only_test_programs_in_sorted_order() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("b.test.program"), "").unwrap();
        fs::write(directory.path().join("a.test.program"), "").unwrap();
        fs::write(directory.path().join("plain.program"), "").unwrap();
        fs::write(directory.path().join("b.test.json"), "{}").unwrap();
        let found = discover(&[directory.path().to_path_buf()]).unwrap();
        let names: Vec<String> = found.iter().map(|path| test_name(path)).collect();
        assert_eq!(names, vec!["a", "b"]);
    }

    #[test]
    fn parse_jobs_rejects_zero_and_non_numbers() {
        assert_eq!(parse_jobs("4").unwrap(), 4);
        assert!(parse_jobs("0").is_err());
        assert!(parse_jobs("abc").is_err());
    }

    #[test]
    fn fake_tool_names_reject_path_traversal() {
        assert!(validate_fake_tool_name("hyprctl").is_ok());
        assert!(validate_fake_tool_name("").is_err());
        assert!(validate_fake_tool_name(".").is_err());
        assert!(validate_fake_tool_name("..").is_err());
        assert!(validate_fake_tool_name("bin/tool").is_err());
        assert!(validate_fake_tool_name("bin\\tool").is_err());
    }
}
