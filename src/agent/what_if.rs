//! `execute run FILE --what-if` and `--confirm FINGERPRINT`: confirm the plan you
//! reviewed. `--what-if` prints the plan with its fingerprint and runs nothing.
//! `--confirm` runs only when the current fingerprint equals the one given.
//!
//! The fingerprint covers everything that decides what the run does: the explain
//! plan; the resolved input names, types, and values; the working directory; the
//! capability and data-flow policy file contents; the manifest files; and the
//! program's version. A sensitive input (an environment value or a secret prompt
//! answer, see `ast::is_sensitive`) is a candidate secret. The review shows it as an
//! HMAC-SHA256 under a per-user key (see `what_if_key`), so a changed secret still
//! changes the fingerprint, and an offline guess needs the key.

use crate::agent::what_if_key::{self, hmac_sha256};
use crate::ast::{InputDeclaration, InputSource, Value as ProgramValue};
use anyhow::{bail, Context, Result};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Protocol identifier of the `--what-if` object.
pub const PROTOCOL: &str = "execute.what_if/2";
/// Protocol identifier of the offline `execute plan diff` JSON object.
pub const DIFF_PROTOCOL: &str = "execute.plan_diff/1";
/// Maximum size in bytes accepted when writing or reading a saved `--what-if` report.
pub const MAX_PLAN_REPORT_BYTES: u64 = 64 * 1024 * 1024;
const LEGACY_PROTOCOL: &str = "execute.what_if/1";
static TEMP_REPORT_COUNTER: AtomicU64 = AtomicU64::new(0);

/// What a review covers besides the explain plan: the settings the run would use.
pub struct RunSettings<'a> {
    pub declarations: &'a [InputDeclaration],
    /// The supplied input values, as the run would receive them.
    pub inputs: &'a BTreeMap<String, ProgramValue>,
    pub cwd: &'a Path,
    pub capability_policy: Option<&'a Path>,
    pub data_flow_policy: Option<&'a Path>,
    pub manifest_dir: Option<&'a Path>,
    pub manifest_catalog: Option<&'a Path>,
    pub max_loop_iterations: usize,
    pub loop_budget_scope: crate::runtime::LoopBudgetScope,
}

/// SHA-256 as lowercase hex.
fn digest(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A file's digest, or null when no file is named.
fn file_digest(path: Option<&Path>) -> Result<Value> {
    let Some(path) = path else {
        return Ok(Value::Null);
    };
    let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    Ok(json!({
        "path": path.to_string_lossy(),
        "sha256": digest(&bytes),
    }))
}

/// The manifest files a run loads: the `.json` files of a directory, as the loader
/// reads them, or one file or catalog.
fn manifest_digests(context: &RunSettings<'_>) -> Result<Value> {
    let mut files: Vec<Value> = Vec::new();
    let mut module_paths = BTreeSet::new();
    if let Some(dir) = context.manifest_dir {
        if dir.is_dir() {
            let mut paths: Vec<PathBuf> = fs::read_dir(dir)
                .with_context(|| format!("reading manifest directory {}", dir.display()))?
                .map(|entry| entry.map(|entry| entry.path()))
                .collect::<std::io::Result<_>>()?;
            paths.retain(|path| path.extension().is_some_and(|ext| ext == "json"));
            paths.sort();
            for path in paths {
                let bytes = fs::read(&path)
                    .with_context(|| format!("reading manifest {}", path.display()))?;
                collect_module_paths(&path, &bytes, &mut module_paths)?;
                files.push(json!({
                    "file": path.file_name().map(|name| name.to_string_lossy().into_owned()),
                    "sha256": digest(&bytes),
                }));
            }
        } else {
            let bytes =
                fs::read(dir).with_context(|| format!("reading manifest {}", dir.display()))?;
            collect_module_paths(dir, &bytes, &mut module_paths)?;
            files.push(file_digest(Some(dir))?);
        }
    }
    if let Some(catalog) = context.manifest_catalog {
        let bytes = fs::read(catalog)
            .with_context(|| format!("reading manifest catalog {}", catalog.display()))?;
        collect_module_paths(catalog, &bytes, &mut module_paths)?;
        files.push(json!({ "catalog": file_digest(Some(catalog))? }));
    }
    for path in module_paths {
        files.push(file_digest(Some(&path))?);
    }
    Ok(Value::Array(files))
}

fn collect_module_paths(
    manifest_path: &Path,
    bytes: &[u8],
    paths: &mut BTreeSet<PathBuf>,
) -> Result<()> {
    let value: Value = serde_json::from_slice(bytes)
        .with_context(|| format!("parsing manifest {}", manifest_path.display()))?;
    let manifests = value
        .get("manifests")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(std::slice::from_ref(&value));
    for manifest in manifests {
        let Some(program) = manifest
            .pointer("/contract/program")
            .and_then(Value::as_object)
        else {
            continue;
        };
        let parent = manifest_path.parent().unwrap_or_else(|| Path::new("."));
        for key in ["source", "package_manifest", "package_lock"] {
            if let Some(path) = program.get(key).and_then(Value::as_str) {
                // A package manifest is inserted by the walk itself, which also hashes
                // its source and dependencies; inserting it here first would stop that
                // walk before it starts.
                if key == "package_manifest" {
                    collect_package_paths(&parent.join(path), paths, &mut BTreeSet::new())?;
                } else {
                    paths.insert(parent.join(path));
                }
            }
        }
    }
    Ok(())
}

/// Add a package manifest, its source and its dependencies, recursively. `visited`
/// only breaks dependency cycles; a manifest already in `paths` for another reason is
/// still walked.
fn collect_package_paths(
    path: &Path,
    paths: &mut BTreeSet<PathBuf>,
    visited: &mut BTreeSet<PathBuf>,
) -> Result<()> {
    if !visited.insert(path.to_path_buf()) {
        return Ok(());
    }
    paths.insert(path.to_path_buf());
    let bytes =
        fs::read(path).with_context(|| format!("reading package manifest {}", path.display()))?;
    let package: Value = serde_json::from_slice(&bytes)
        .with_context(|| format!("parsing package manifest {}", path.display()))?;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    if let Some(source) = package.get("source").and_then(Value::as_str) {
        paths.insert(parent.join(source));
    }
    if let Some(dependencies) = package.get("dependencies").and_then(Value::as_object) {
        for dependency in dependencies.values() {
            if let Some(manifest) = dependency.get("manifest").and_then(Value::as_str) {
                collect_package_paths(&parent.join(manifest), paths, visited)?;
            }
        }
    }
    Ok(())
}

/// The resolved input values. A sensitive input (an environment value or a secret
/// prompt answer; see `ast::is_sensitive`) is shown as an HMAC under the per-user
/// key, bound to the input's name. Without the key, the digest cannot be checked
/// against a guess. With a sensitive input present and no usable key, the review
/// fails rather than falling back to an unkeyed value.
fn input_covered(context: &RunSettings<'_>) -> Result<Value> {
    let values = crate::inputs::resolve(context.declarations, context.inputs, false)?;
    let key = if context.declarations.iter().any(crate::ast::is_sensitive) {
        Some(what_if_key::load_or_create().context(
            "an environment input is sensitive, so the what-if review needs its private key",
        )?)
    } else {
        None
    };
    let mut inputs = Vec::new();
    for declaration in context.declarations {
        let value = values
            .get(&declaration.name)
            .context("a declared input has no resolved value")?;
        let literal = crate::inputs::literal_json(value)?;
        let sensitive = crate::ast::is_sensitive(declaration);
        let shown = match (&key, sensitive) {
            (Some(key), true) => {
                let mut message = declaration.name.as_bytes().to_vec();
                message.push(0);
                message.extend(serde_json::to_vec(&literal)?);
                json!({ "sensitive": true, "hmac_sha256": hex(&hmac_sha256(key, &message)) })
            }
            _ => literal,
        };
        let source = match &declaration.source {
            Some(InputSource::Environment(_))
            | Some(
                InputSource::Flag { env: Some(_), .. } | InputSource::Option { env: Some(_), .. },
            ) => "environment",
            Some(InputSource::Prompt { secret: true, .. }) => "secret_prompt",
            _ => "other",
        };
        inputs.push(json!({
            "name": declaration.name,
            "type": declaration.kind.to_string(),
            "source": source,
            "value": shown,
        }));
    }
    Ok(Value::Array(inputs))
}

/// The settings a review covers, without the plan. Their digests stand in for file
/// contents, so the report stays small.
fn resolved_executables(plan: &Value, cwd: &Path) -> Result<Value> {
    let mut executables = BTreeMap::<String, Value>::new();
    // A relative executable path, or a PATH lookup through a relative PATH entry,
    // resolves against the folder current at that step. After a folder change the
    // review cannot know that folder, so it refuses to bind such an executable.
    let relative_path_entry = std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|entry| !entry.is_absolute()));
    let mut folder_changed = false;
    for row in plan["steps"].as_array().into_iter().flatten() {
        if row["cwd_change"] == true {
            folder_changed = true;
        }
        if row["process"] == false {
            continue;
        }
        if row["builtin"] == true {
            continue;
        }
        let Some(binary) = row["binary"].as_str() else {
            continue;
        };
        if row["environment_tainted"] == true && row["environment_path_only"] != true {
            bail!(
                "cannot bind the executable for line {} after a run-time environment change",
                row["line"].as_u64().unwrap_or(0)
            );
        }
        let resolved = if let Some(resolved) = row["resolved_path"].as_str() {
            PathBuf::from(resolved)
        } else {
            if row["environment_tainted"] == true {
                bail!(
                    "cannot bind the executable for line {} after a run-time environment change",
                    row["line"].as_u64().unwrap_or(0)
                );
            }
            let has_separator = binary.contains('/') || binary.contains('\\');
            if folder_changed
                && !Path::new(binary).is_absolute()
                && (has_separator || relative_path_entry)
            {
                bail!(
                    "cannot bind the executable {binary:?} for line {} after a folder change: it resolves relative to a folder the review cannot know",
                    row["line"].as_u64().unwrap_or(0)
                );
            }
            // Without the explain plan's manifest-anchored `resolved_path`,
            // this review cannot reproduce the manifest-directory anchor a
            // launch uses for separator-bearing applet binaries; resolving
            // them against the review cwd instead would bind (and
            // fingerprint) a different file than execution runs. Refuse that
            // rather than reviewing the wrong executable. Absolute paths name
            // their file outright — launch resolves them without any anchor —
            // so review binds the identical file by resolving them the same
            // way. Bare names keep the hardened PATH lookup, which matches
            // launch.
            if !Path::new(binary).is_absolute()
                && (binary.contains('/') || (cfg!(windows) && binary.contains('\\')))
            {
                bail!(
                    "cannot bind the executable {binary:?} for line {} without its manifest-anchored resolved path",
                    row["line"].as_u64().unwrap_or(0)
                );
            }
            crate::runtime::binary_path(binary, cwd)
                .with_context(|| format!("resolving executable {binary:?} for review"))?
        };
        let canonical = fs::canonicalize(&resolved)
            .with_context(|| format!("canonicalizing executable {}", resolved.display()))?;
        let effective_path_hmac_sha256 = row["effective_path_hmac_sha256"]
            .as_str()
            .context("what-if plan is missing its effective PATH identity")?;
        let mut file = fs::File::open(&canonical)
            .with_context(|| format!("reading executable {}", canonical.display()))?;
        let mut hasher = Sha256::new();
        let mut buffer = [0_u8; 64 * 1024];
        loop {
            let count = file
                .read(&mut buffer)
                .with_context(|| format!("hashing executable {}", canonical.display()))?;
            if count == 0 {
                break;
            }
            hasher.update(&buffer[..count]);
        }
        executables.insert(
            format!("{binary}@line:{}", row["line"].as_u64().unwrap_or(0)),
            json!({
                "path": canonical.to_string_lossy(),
                "sha256": hex(&hasher.finalize()),
                "effective_path_hmac_sha256": effective_path_hmac_sha256,
            }),
        );
    }
    Ok(Value::Object(executables.into_iter().collect()))
}

fn settings_covered(plan: &Value, context: &RunSettings<'_>) -> Result<Value> {
    let cwd = fs::canonicalize(context.cwd)
        .with_context(|| format!("resolving {}", context.cwd.display()))?;
    Ok(json!({
        "inputs": input_covered(context)?,
        "cwd": cwd.to_string_lossy(),
        "executables": resolved_executables(plan, context.cwd)?,
        "capability_policy": file_digest(context.capability_policy)?,
        "data_flow_policy": file_digest(context.data_flow_policy)?,
        "manifests": manifest_digests(context)?,
        "max_loop_iterations": context.max_loop_iterations,
        "loop_budget_scope": match context.loop_budget_scope {
            crate::runtime::LoopBudgetScope::PerLoop => "per_loop",
            crate::runtime::LoopBudgetScope::LegacySharedRun => "legacy_shared_run",
        },
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

/// The fingerprint of a plan and the settings it runs under, and the settings that
/// the fingerprint covers.
pub fn fingerprint(plan: &Value, context: &RunSettings<'_>) -> Result<(String, Value)> {
    let settings = settings_covered(plan, context)?;
    let covered = json!({ "plan": strip_path_review_tokens(plan.clone()), "settings": settings });
    Ok((digest(&serde_json::to_vec(&covered)?), settings))
}

fn strip_path_review_tokens(mut plan: Value) -> Value {
    if let Some(rows) = plan["steps"].as_array_mut() {
        for row in rows {
            if let Some(object) = row.as_object_mut() {
                object.remove("effective_path_hmac_sha256");
            }
        }
    }
    plan
}

/// The `--what-if` report: the fingerprint to confirm, the plan it covers, and the
/// settings it covers.
pub fn report(program_path: &str, fingerprint: &str, plan: Value, settings: Value) -> Value {
    let plan = strip_path_review_tokens(plan);
    json!({
        "protocol": if plan["protocol"] == crate::agent::explain::LEGACY_PROTOCOL { LEGACY_PROTOCOL } else { PROTOCOL },
        "program": program_path,
        "fingerprint": fingerprint,
        "plan": plan,
        "settings": settings,
    })
}

/// The resolved target of `--confirm <FINGERPRINT_OR_REPORT_FILE>`.
#[derive(Debug, Clone, PartialEq)]
pub struct ConfirmTarget {
    /// Expected plan fingerprint, either supplied directly or read from the report file.
    pub fingerprint: String,
    /// Baseline report to diff against on mismatch when `--confirm` named a report file.
    pub report: Option<Value>,
}

fn confirm_error(message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(crate::agent::errors::GateFailure::new(
        crate::agent::errors::CODE_CONFIRM_MISMATCH,
        "policy",
        message,
    ))
}

fn is_link_or_reparse(metadata: &fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        crate::platform::windows::is_reparse(metadata)
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn is_supported_protocol(protocol: &str) -> bool {
    protocol == LEGACY_PROTOCOL || protocol == PROTOCOL
}

fn has_trailing_separator(path: &Path) -> bool {
    let text = path.to_string_lossy();
    text.ends_with('/') || (cfg!(windows) && text.ends_with('\\'))
}

fn validate_plan_report(report: &Value, path: &Path) -> Result<()> {
    if !report.is_object() {
        return Err(confirm_error(format!(
            "plan report {} is not a JSON what-if report object",
            path.display()
        )));
    }
    if !report["protocol"]
        .as_str()
        .is_some_and(is_supported_protocol)
    {
        return Err(confirm_error(format!(
            "plan report {} is not a what-if report: unsupported or missing protocol (expected {LEGACY_PROTOCOL} or {PROTOCOL})",
            path.display()
        )));
    }
    if !report["fingerprint"]
        .as_str()
        .is_some_and(|fp| !fp.trim().is_empty())
    {
        return Err(confirm_error(format!(
            "plan report {} is missing a valid fingerprint",
            path.display()
        )));
    }
    if !report["plan"].is_object() || !report["settings"].is_object() {
        return Err(confirm_error(format!(
            "plan report {} is not a what-if report (run FILE --what-if --plan-out FILE writes one)",
            path.display()
        )));
    }
    Ok(())
}

fn temp_report_path(path: &Path) -> PathBuf {
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let seq = TEMP_REPORT_COUNTER.fetch_add(1, Ordering::Relaxed);
    parent.join(format!(".plan-report.{pid}.{nanos}.{seq}.tmp"))
}

/// Write a `--what-if --plan-out FILE` report atomically, validating its shape,
/// enforcing [`MAX_PLAN_REPORT_BYTES`], and refusing symlinks or non-regular files.
pub fn write_plan_report(path: &Path, report: &Value) -> Result<()> {
    if path.as_os_str().is_empty() || has_trailing_separator(path) || path.file_name().is_none() {
        bail!("plan report path must name a file: {}", path.display());
    }
    validate_plan_report(report, path)?;
    let mut bytes = serde_json::to_vec_pretty(report).context("serializing plan report")?;
    bytes.push(b'\n');
    if bytes.len() as u64 > MAX_PLAN_REPORT_BYTES {
        bail!(
            "plan report {} exceeds {MAX_PLAN_REPORT_BYTES} bytes",
            path.display()
        );
    }
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if is_link_or_reparse(&metadata) {
                bail!(
                    "refusing to write plan report through a symbolic link or reparse point: {}",
                    path.display()
                );
            }
            if !metadata.is_file() {
                bail!("plan report path is not a regular file: {}", path.display());
            }
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error)
                .with_context(|| format!("inspecting plan report destination {}", path.display()));
        }
    }
    let mut temp_path = None;
    let mut file = None;
    for _ in 0..16 {
        let candidate = temp_report_path(path);
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
            options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
            options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
        match options.open(&candidate) {
            Ok(opened) => {
                temp_path = Some(candidate);
                file = Some(opened);
                break;
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("creating plan report {}", path.display()));
            }
        }
    }
    let (Some(temp_path), Some(mut file)) = (temp_path, file) else {
        bail!(
            "could not allocate a temporary file for plan report {}",
            path.display()
        );
    };
    let write_result = (|| -> Result<()> {
        file.write_all(&bytes)
            .with_context(|| format!("writing plan report {}", path.display()))?;
        file.sync_all()
            .with_context(|| format!("syncing plan report {}", path.display()))?;
        Ok(())
    })();
    drop(file);
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temp_path);
        return Err(error);
    }
    if let Ok(metadata) = fs::symlink_metadata(path) {
        if is_link_or_reparse(&metadata) {
            let _ = fs::remove_file(&temp_path);
            bail!(
                "refusing to write plan report through a symbolic link or reparse point: {}",
                path.display()
            );
        }
        if !metadata.is_file() {
            let _ = fs::remove_file(&temp_path);
            bail!("plan report path is not a regular file: {}", path.display());
        }
    }
    if let Err(error) = fs::rename(&temp_path, path) {
        let _ = fs::remove_file(&temp_path);
        return Err(error).with_context(|| format!("replacing plan report {}", path.display()));
    }
    Ok(())
}

/// Read and validate a saved `--what-if` report, refusing symlinks, reparse points,
/// non-regular files, oversized files, unsupported protocols, and missing fingerprints.
pub fn read_plan_report(path: &Path) -> Result<Value> {
    if has_trailing_separator(path) {
        return Err(confirm_error(format!(
            "plan report {} is not a regular file",
            path.display()
        )));
    }
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("could not open plan report {}", path.display()))?;
    if is_link_or_reparse(&metadata) {
        return Err(confirm_error(format!(
            "refusing to read plan report through a symbolic link or reparse point: {}",
            path.display()
        )));
    }
    if !metadata.is_file() {
        return Err(confirm_error(format!(
            "plan report {} is not a regular file",
            path.display()
        )));
    }
    if metadata.len() > MAX_PLAN_REPORT_BYTES {
        return Err(confirm_error(format!(
            "plan report {} is larger than {MAX_PLAN_REPORT_BYTES} bytes",
            path.display()
        )));
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_CLOEXEC);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options
        .open(path)
        .with_context(|| format!("could not open plan report {}", path.display()))?;
    let opened = file
        .metadata()
        .with_context(|| format!("could not inspect plan report {}", path.display()))?;
    if is_link_or_reparse(&opened) {
        return Err(confirm_error(format!(
            "refusing to read plan report through a symbolic link or reparse point: {}",
            path.display()
        )));
    }
    if !opened.is_file() {
        return Err(confirm_error(format!(
            "plan report {} is not a regular file",
            path.display()
        )));
    }
    if opened.len() > MAX_PLAN_REPORT_BYTES {
        return Err(confirm_error(format!(
            "plan report {} is larger than {MAX_PLAN_REPORT_BYTES} bytes",
            path.display()
        )));
    }
    let mut bytes = Vec::new();
    file.take(MAX_PLAN_REPORT_BYTES + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("could not read plan report {}", path.display()))?;
    if bytes.len() as u64 > MAX_PLAN_REPORT_BYTES {
        return Err(confirm_error(format!(
            "plan report {} is larger than {MAX_PLAN_REPORT_BYTES} bytes",
            path.display()
        )));
    }
    let report: Value = serde_json::from_slice(&bytes).map_err(|error| {
        confirm_error(format!(
            "plan report {} is not a JSON what-if report: {error}",
            path.display()
        ))
    })?;
    validate_plan_report(&report, path)?;
    Ok(report)
}

fn looks_like_report_path(target: &str) -> bool {
    let lower = target.to_ascii_lowercase();
    lower.ends_with(".json") || target.contains('/') || target.contains('\\')
}

/// Resolve `--confirm <FINGERPRINT_OR_REPORT_FILE>`.
///
/// If `target` names an existing filesystem entry (including a symlink, which
/// [`read_plan_report`] refuses) or looks like a report file path (contains a path
/// separator or ends in `.json`), it is loaded as a saved `--what-if` report and
/// returns both its expected fingerprint and the baseline report for diffing on
/// mismatch. Otherwise `target` is treated as a bare fingerprint.
pub fn resolve_confirm_target(target: &str) -> Result<ConfirmTarget> {
    if target.trim().is_empty() {
        return Err(confirm_error(
            "--confirm requires a plan fingerprint or what-if report file",
        ));
    }
    let path = Path::new(target);
    let entry_exists = match fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(error) if error.kind() == ErrorKind::NotFound => false,
        Err(error) => {
            return Err(error)
                .with_context(|| format!("inspecting --confirm target {}", path.display()));
        }
    };
    if entry_exists || looks_like_report_path(target) {
        let report = read_plan_report(path)?;
        let fingerprint = report["fingerprint"]
            .as_str()
            .ok_or_else(|| {
                confirm_error(format!(
                    "plan report {} is missing a valid fingerprint",
                    path.display()
                ))
            })?
            .to_owned();
        return Ok(ConfirmTarget {
            fingerprint,
            report: Some(report),
        });
    }
    Ok(ConfirmTarget {
        fingerprint: target.to_owned(),
        report: None,
    })
}

/// Compare two saved `--what-if` reports offline (`execute plan diff A.json B.json`).
///
/// Returns pretty-printed JSON with protocol [`DIFF_PROTOCOL`] when `json_output` is
/// true, or human-readable text otherwise. Sensitive values are always redacted as
/// `[sensitive]`.
pub fn plan_diff(path_a: &Path, path_b: &Path, json_output: bool) -> Result<String> {
    let report_a = read_plan_report(path_a)?;
    let report_b = read_plan_report(path_b)?;
    let changes = diff_reports(&report_a, &report_b);
    let descriptions = describe_changes(&changes);
    let fingerprint_a = report_a["fingerprint"].as_str().unwrap_or("");
    let fingerprint_b = report_b["fingerprint"].as_str().unwrap_or("");
    let identical = changes.is_empty() && fingerprint_a == fingerprint_b;
    if json_output {
        let payload = json!({
            "protocol": DIFF_PROTOCOL,
            "identical": identical,
            "fingerprint_a": fingerprint_a,
            "fingerprint_b": fingerprint_b,
            "changes": changes,
            "descriptions": descriptions,
        });
        return serde_json::to_string_pretty(&payload).context("serializing plan diff JSON");
    }
    if identical {
        return Ok(format!("plans are identical ({fingerprint_a})"));
    }
    let mut out = format!("plans differ ({fingerprint_a} -> {fingerprint_b}):");
    if descriptions.is_empty() {
        out.push_str("\n  no difference in the plan or settings recorded");
    } else {
        for description in descriptions {
            out.push_str("\n  ");
            out.push_str(&description);
        }
    }
    Ok(out)
}

/// Stable code of the `--confirm` refusal that carries a plan diff.
pub const CHANGED_CODE: &str = "plan.changed";

/// One difference between the confirmed plan and the current plan. Values are
/// already redacted: a sensitive value is shown as `[sensitive]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PlanChange {
    StepAdded {
        label: String,
        line: u64,
        call: String,
    },
    StepRemoved {
        label: String,
        line: u64,
        call: String,
    },
    ArgumentChanged {
        label: String,
        old: String,
        new: String,
    },
    TargetChanged {
        label: String,
        old: String,
        new: String,
    },
    StepChanged {
        label: String,
        field: String,
    },
    InputChanged {
        name: String,
        old: String,
        new: String,
    },
    CwdChanged {
        old: String,
        new: String,
    },
    SettingChanged {
        name: String,
    },
}

/// Compare two `--what-if` reports, each as `report` writes it (`plan` and
/// `settings`). Pure: reads nothing but its arguments. The order is fixed: the
/// program, plan fields, steps in the current plan's order followed by removed
/// steps, inputs, the working directory, executables, then other settings by name.
pub fn diff_reports(confirmed: &Value, current: &Value) -> Vec<PlanChange> {
    let mut changes = Vec::new();
    if confirmed["program"] != current["program"] {
        changes.push(PlanChange::SettingChanged {
            name: "program".to_owned(),
        });
    }
    diff_plan_fields(&confirmed["plan"], &current["plan"], &mut changes);
    diff_steps(&confirmed["plan"], &current["plan"], &mut changes);
    diff_settings(&confirmed["settings"], &current["settings"], &mut changes);
    changes
}

/// One line per change, in the order `diff_reports` gives them.
pub fn describe_changes(changes: &[PlanChange]) -> Vec<String> {
    changes
        .iter()
        .map(|change| match change {
            PlanChange::StepAdded { label, line, call } => {
                format!("{label} added (line {line}): {call}")
            }
            PlanChange::StepRemoved { label, line, call } => {
                format!("{label} removed (line {line}): {call}")
            }
            PlanChange::ArgumentChanged { label, old, new } => {
                format!("{label}: argument changed: {old} -> {new}")
            }
            PlanChange::TargetChanged { label, old, new } => {
                format!("{label}: target changed: {old} -> {new}")
            }
            PlanChange::StepChanged { label, field } => format!("{label}: {field} changed"),
            PlanChange::InputChanged { name, old, new } => {
                format!("input {name} changed: {old} -> {new}")
            }
            PlanChange::CwdChanged { old, new } => format!("cwd changed: {old} -> {new}"),
            PlanChange::SettingChanged { name } => format!("{name} changed"),
        })
        .collect()
}

fn union_keys(old: &Value, new: &Value) -> BTreeSet<String> {
    old.as_object()
        .into_iter()
        .chain(new.as_object())
        .flat_map(|map| map.keys().cloned())
        .collect()
}

/// True when a value carries a sensitive input, an HMAC of one, or a withheld
/// marker anywhere inside it.
fn is_withheld(value: &Value) -> bool {
    match value {
        Value::Object(map) => {
            map.get("sensitive") == Some(&Value::Bool(true))
                || map.contains_key("withheld")
                || map.contains_key("hmac_sha256")
                || map.values().any(is_withheld)
        }
        Value::Array(items) => items.iter().any(is_withheld),
        _ => false,
    }
}

/// A value as a diff line shows it. Arrays are shown element by element, so one
/// sensitive argument does not hide its neighbours.
fn shown(value: &Value) -> String {
    match value {
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(shown).collect::<Vec<_>>().join(", ")
        ),
        _ if is_withheld(value) => "[sensitive]".to_owned(),
        _ => serde_json::to_string(value).unwrap_or_else(|_| "null".to_owned()),
    }
}

/// A string as itself, anything else as `shown`.
fn plain(value: &Value) -> String {
    value.as_str().map_or_else(|| shown(value), str::to_owned)
}

fn step_key(row: &Value) -> String {
    match row["id"].as_str() {
        Some(id) => id.to_owned(),
        None => format!("line {}", row["line"].as_u64().unwrap_or(0)),
    }
}

/// The steps of a plan, keyed by id and by how many earlier steps had that id.
fn keyed_steps(plan: &Value) -> Vec<((String, usize), &Value)> {
    let mut seen = BTreeMap::<String, usize>::new();
    plan["steps"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|row| {
            let id = step_key(row);
            let count = seen.entry(id.clone()).or_insert(0);
            let occurrence = *count;
            *count += 1;
            ((id, occurrence), row)
        })
        .collect()
}

/// The arguments a step runs with: its argv for a direct call, else its parameters.
fn call_of(row: &Value) -> String {
    let arguments = if row["argv"]
        .as_array()
        .is_some_and(|items| !items.is_empty())
    {
        &row["argv"]
    } else {
        &row["parameters"]
    };
    let binary = row["binary"].as_str().unwrap_or("");
    format!("{binary} {}", shown(arguments))
        .trim_end()
        .to_owned()
}

fn target_of(row: &Value) -> String {
    format!(
        "{} ({})",
        row["binary"].as_str().unwrap_or(""),
        row["resolved_path"].as_str().unwrap_or("unresolved")
    )
}

fn diff_plan_fields(old: &Value, new: &Value, changes: &mut Vec<PlanChange>) {
    for key in union_keys(old, new) {
        if key == "steps" || key == "inputs" {
            continue;
        }
        if old.get(key.as_str()) != new.get(key.as_str()) {
            changes.push(PlanChange::SettingChanged {
                name: format!("plan {key}"),
            });
        }
    }
}

fn diff_steps(old: &Value, new: &Value, changes: &mut Vec<PlanChange>) {
    let old_rows = keyed_steps(old);
    let new_rows = keyed_steps(new);
    let old_map: BTreeMap<(String, usize), &Value> = old_rows.iter().cloned().collect();
    let mut matched = BTreeSet::new();
    for (key, row) in &new_rows {
        let label = format!("step {}", key.0);
        match old_map.get(key) {
            None => changes.push(PlanChange::StepAdded {
                label,
                line: row["line"].as_u64().unwrap_or(0),
                call: call_of(row),
            }),
            Some(before) => {
                matched.insert(key.clone());
                compare_step(&label, before, row, changes);
            }
        }
    }
    for (key, row) in &old_rows {
        if !matched.contains(key) {
            changes.push(PlanChange::StepRemoved {
                label: format!("step {}", key.0),
                line: row["line"].as_u64().unwrap_or(0),
                call: call_of(row),
            });
        }
    }
}

/// Fields compared by `compare_step` itself. `line` is left out so that adding a
/// step above a reviewed one does not report every later step as changed.
const STEP_FIELDS_HANDLED: [&str; 6] = [
    "id",
    "line",
    "argv",
    "parameters",
    "binary",
    "resolved_path",
];

fn compare_step(label: &str, before: &Value, after: &Value, changes: &mut Vec<PlanChange>) {
    if before["argv"] != after["argv"] {
        changes.push(PlanChange::ArgumentChanged {
            label: label.to_owned(),
            old: shown(&before["argv"]),
            new: shown(&after["argv"]),
        });
    } else if before["parameters"] != after["parameters"] {
        changes.push(PlanChange::ArgumentChanged {
            label: label.to_owned(),
            old: shown(&before["parameters"]),
            new: shown(&after["parameters"]),
        });
    }
    if before["binary"] != after["binary"] || before["resolved_path"] != after["resolved_path"] {
        changes.push(PlanChange::TargetChanged {
            label: label.to_owned(),
            old: target_of(before),
            new: target_of(after),
        });
    }
    if let (Some(old), Some(new)) = (before.as_object(), after.as_object()) {
        for key in old.keys().chain(new.keys()).collect::<BTreeSet<_>>() {
            if STEP_FIELDS_HANDLED.contains(&key.as_str()) {
                continue;
            }
            if old.get(key) != new.get(key) {
                changes.push(PlanChange::StepChanged {
                    label: label.to_owned(),
                    field: key.clone(),
                });
            }
        }
    }
}

fn diff_settings(old: &Value, new: &Value, changes: &mut Vec<PlanChange>) {
    diff_inputs(&old["inputs"], &new["inputs"], changes);
    if old["cwd"] != new["cwd"] {
        changes.push(PlanChange::CwdChanged {
            old: plain(&old["cwd"]),
            new: plain(&new["cwd"]),
        });
    }
    diff_executables(&old["executables"], &new["executables"], changes);
    for key in union_keys(old, new) {
        if matches!(key.as_str(), "inputs" | "cwd" | "executables") {
            continue;
        }
        if old.get(key.as_str()) != new.get(key.as_str()) {
            changes.push(PlanChange::SettingChanged { name: key });
        }
    }
}

fn named_inputs(value: &Value) -> BTreeMap<String, &Value> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|input| Some((input["name"].as_str()?.to_owned(), input)))
        .collect()
}

fn is_sensitive_input_entry(input: &Value) -> bool {
    matches!(
        input["source"].as_str(),
        Some("environment" | "secret_prompt")
    ) || is_withheld(&input["value"])
}

fn diff_inputs(old: &Value, new: &Value, changes: &mut Vec<PlanChange>) {
    let (old, new) = (named_inputs(old), named_inputs(new));
    let names: BTreeSet<&String> = old.keys().chain(new.keys()).collect();
    for name in names {
        let (before, after) = (old.get(name).copied(), new.get(name).copied());
        if before == after {
            continue;
        }
        if before.map(|input| &input["value"]) == after.map(|input| &input["value"]) {
            changes.push(PlanChange::SettingChanged {
                name: format!("input {name}"),
            });
            continue;
        }
        let shown_value = |input: Option<&Value>| match input {
            None => "(absent)".to_owned(),
            Some(input) if is_sensitive_input_entry(input) => "[sensitive]".to_owned(),
            Some(input) => shown(&input["value"]),
        };
        changes.push(PlanChange::InputChanged {
            name: name.clone(),
            old: shown_value(before),
            new: shown_value(after),
        });
    }
}

fn diff_executables(old: &Value, new: &Value, changes: &mut Vec<PlanChange>) {
    for key in union_keys(old, new) {
        let label = format!("executable {key}");
        match (old.get(key.as_str()), new.get(key.as_str())) {
            (Some(before), Some(after)) => {
                if before == after {
                    continue;
                }
                if before["path"] != after["path"] {
                    changes.push(PlanChange::TargetChanged {
                        label: label.clone(),
                        old: plain(&before["path"]),
                        new: plain(&after["path"]),
                    });
                }
                if before["sha256"] != after["sha256"]
                    || before["effective_path_hmac_sha256"] != after["effective_path_hmac_sha256"]
                {
                    changes.push(PlanChange::SettingChanged {
                        name: format!("{label} contents"),
                    });
                }
            }
            _ => changes.push(PlanChange::SettingChanged { name: label }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn module_source_changes_the_review_fingerprint() {
        let directory = tempfile::tempdir().unwrap();
        let manifests = directory.path().join("manifests");
        fs::create_dir(&manifests).unwrap();
        let module_manifest =
            json!({"contract":{"backend":"program_module","program":{"source":"body.program"}}});
        fs::write(manifests.join("module.json"), module_manifest.to_string()).unwrap();
        let source = manifests.join("body.program");
        fs::write(&source, "reviewed body").unwrap();
        let declarations = [];
        let inputs = BTreeMap::new();
        let context = RunSettings {
            declarations: &declarations,
            inputs: &inputs,
            cwd: directory.path(),
            capability_policy: None,
            data_flow_policy: None,
            manifest_dir: Some(&manifests),
            manifest_catalog: None,
            max_loop_iterations: crate::runtime::DEFAULT_MAX_LOOP_ITERATIONS,
            loop_budget_scope: crate::runtime::LoopBudgetScope::PerLoop,
        };
        let plan = json!({"steps": []});
        let before = fingerprint(&plan, &context).unwrap().0;
        fs::write(&source, "changed body").unwrap();
        let after = fingerprint(&plan, &context).unwrap().0;
        assert_ne!(before, after);
    }

    #[test]
    fn package_source_and_dependency_changes_change_the_review_fingerprint() {
        let directory = tempfile::tempdir().unwrap();
        let manifests = directory.path().join("manifests");
        let dependency = directory.path().join("dep");
        fs::create_dir(&manifests).unwrap();
        fs::create_dir(&dependency).unwrap();
        let module_manifest = json!({"contract":{"backend":"program_module","program":{"source":"body.program","package_manifest":"package.json"}}});
        fs::write(manifests.join("module.json"), module_manifest.to_string()).unwrap();
        fs::write(manifests.join("body.program"), "body").unwrap();
        fs::write(
            manifests.join("package.json"),
            json!({"source":"package.program","dependencies":{"dep":{"manifest":"../dep/package.json"}}}).to_string(),
        )
        .unwrap();
        fs::write(manifests.join("package.program"), "package source").unwrap();
        fs::write(
            dependency.join("package.json"),
            json!({"source":"dep.program"}).to_string(),
        )
        .unwrap();
        fs::write(dependency.join("dep.program"), "dependency source").unwrap();
        let declarations = [];
        let inputs = BTreeMap::new();
        let context = RunSettings {
            declarations: &declarations,
            inputs: &inputs,
            cwd: directory.path(),
            capability_policy: None,
            data_flow_policy: None,
            manifest_dir: Some(&manifests),
            manifest_catalog: None,
            max_loop_iterations: crate::runtime::DEFAULT_MAX_LOOP_ITERATIONS,
            loop_budget_scope: crate::runtime::LoopBudgetScope::PerLoop,
        };
        let plan = json!({"steps": []});
        let first = fingerprint(&plan, &context).unwrap().0;
        fs::write(manifests.join("package.program"), "changed package source").unwrap();
        let second = fingerprint(&plan, &context).unwrap().0;
        assert_ne!(first, second, "package source");
        fs::write(dependency.join("dep.program"), "changed dependency source").unwrap();
        let third = fingerprint(&plan, &context).unwrap().0;
        assert_ne!(second, third, "dependency source");
    }

    #[test]
    fn resolved_executable_path_and_digest_are_part_of_review_settings() {
        let directory = tempfile::tempdir().unwrap();
        let first = directory
            .path()
            .join(if cfg!(windows) { "first.exe" } else { "first" });
        let second = directory.path().join(if cfg!(windows) {
            "second.exe"
        } else {
            "second"
        });
        fs::write(&first, b"first executable").unwrap();
        fs::write(&second, b"second executable").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for path in [&first, &second] {
                fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
            }
        }
        let first_settings = resolved_executables(
            &json!({"steps":[{"binary":first.to_string_lossy(),"direct":true,"effective_path_hmac_sha256":"a"}]}),
            directory.path(),
        )
        .unwrap();
        let second_settings = resolved_executables(
            &json!({"steps":[{"binary":second.to_string_lossy(),"direct":true,"effective_path_hmac_sha256":"a"}]}),
            directory.path(),
        )
        .unwrap();
        assert_ne!(first_settings, second_settings);
        assert!(first_settings.to_string().contains("sha256"));
    }

    #[test]
    fn review_still_refuses_separator_relative_binary_without_resolved_path() {
        // A relative separator-bearing binary resolves against the manifest
        // directory at launch but against the review cwd here; without the
        // manifest-anchored `resolved_path` the review would fingerprint a
        // different file than execution runs, so it must stay refused even
        // though absolute paths are now anchor-independent.
        let directory = tempfile::tempdir().unwrap();
        let error = resolved_executables(
            &json!({"steps":[{"binary":"sub/tool","direct":true,"effective_path_hmac_sha256":"a"}]}),
            directory.path(),
        )
        .unwrap_err();
        assert!(error
            .to_string()
            .contains("without its manifest-anchored resolved path"));
    }

    #[test]
    fn review_refuses_executable_resolution_after_environment_taint() {
        let directory = tempfile::tempdir().unwrap();
        let error = resolved_executables(
            &json!({"steps":[{"binary":"tool","process":true,"environment_tainted":true,"line":2}]}),
            directory.path(),
        )
        .unwrap_err();
        assert!(error
            .to_string()
            .contains("after a run-time environment change"));
    }

    #[test]
    fn review_refuses_a_resolved_executable_after_environment_taint() {
        let directory = tempfile::tempdir().unwrap();
        let executable = directory
            .path()
            .join(if cfg!(windows) { "tool.exe" } else { "tool" });
        fs::write(&executable, b"review fixture").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let resolved_path = fs::canonicalize(executable).unwrap();
        let plan = json!({"steps":[{
            "binary":"tool",
            "process":true,
            "environment_tainted":true,
            "environment_path_only":false,
            "resolved_path":resolved_path,
            "line":2
        }]});
        let error = resolved_executables(&plan, directory.path()).unwrap_err();
        assert!(error
            .to_string()
            .contains("after a run-time environment change"));
    }

    fn step(id: &str, line: u64, argv: Value) -> Value {
        json!({
            "id": id,
            "line": line,
            "binary": "printf",
            "process": true,
            "argv": argv,
            "resolved_path": "/usr/bin/printf",
        })
    }

    fn report(steps: Vec<Value>, cwd: &str, inputs: Value) -> Value {
        json!({
            "program": "plan.program",
            "plan": {"steps": steps},
            "settings": {"cwd": cwd, "inputs": inputs, "executables": {}, "version": "1"},
        })
    }

    #[test]
    fn identical_plans_have_no_changes() {
        let before = report(vec![step("s1", 1, json!(["one"]))], "/work", json!([]));
        let after = before.clone();
        assert!(diff_reports(&before, &after).is_empty());
        assert!(describe_changes(&diff_reports(&before, &after)).is_empty());
    }

    #[test]
    fn one_changed_argument_names_the_step_and_both_argv() {
        let before = report(vec![step("s1", 1, json!(["one"]))], "/work", json!([]));
        let after = report(vec![step("s1", 1, json!(["two"]))], "/work", json!([]));
        let changes = diff_reports(&before, &after);
        assert_eq!(
            changes,
            vec![PlanChange::ArgumentChanged {
                label: "step s1".to_owned(),
                old: "[\"one\"]".to_owned(),
                new: "[\"two\"]".to_owned(),
            }]
        );
        assert_eq!(
            describe_changes(&changes),
            vec!["step s1: argument changed: [\"one\"] -> [\"two\"]".to_owned()]
        );
    }

    #[test]
    fn one_added_step_is_reported_once() {
        let before = report(vec![step("s1", 1, json!(["one"]))], "/work", json!([]));
        let after = report(
            vec![
                step("s1", 1, json!(["one"])),
                step("s2", 2, json!(["three"])),
            ],
            "/work",
            json!([]),
        );
        let changes = diff_reports(&before, &after);
        assert_eq!(
            changes,
            vec![PlanChange::StepAdded {
                label: "step s2".to_owned(),
                line: 2,
                call: "printf [\"three\"]".to_owned(),
            }]
        );
    }

    #[test]
    fn a_removed_step_and_a_moved_target_are_reported() {
        let before = report(
            vec![step("s1", 1, json!(["one"])), step("s2", 2, json!(["two"]))],
            "/work",
            json!([]),
        );
        let mut moved = step("s1", 1, json!(["one"]));
        moved["resolved_path"] = json!("/opt/printf");
        let after = report(vec![moved], "/work", json!([]));
        let lines = describe_changes(&diff_reports(&before, &after));
        assert_eq!(
            lines,
            vec![
                "step s1: target changed: printf (/usr/bin/printf) -> printf (/opt/printf)"
                    .to_owned(),
                "step s2 removed (line 2): printf [\"two\"]".to_owned(),
            ]
        );
    }

    #[test]
    fn changing_only_the_working_directory_yields_only_a_cwd_entry() {
        let before = report(vec![step("s1", 1, json!(["one"]))], "/work/a", json!([]));
        let after = report(vec![step("s1", 1, json!(["one"]))], "/work/b", json!([]));
        assert_eq!(
            describe_changes(&diff_reports(&before, &after)),
            vec!["cwd changed: /work/a -> /work/b".to_owned()]
        );
    }

    #[test]
    fn sensitive_values_are_never_printed() {
        let secret_before = json!({"sensitive": true, "hmac_sha256": "5ec2e7aa"});
        let secret_after = json!({"sensitive": true, "hmac_sha256": "c0ffee11"});
        let before = report(
            vec![step("s1", 1, json!(["x", secret_before.clone()]))],
            "/work",
            json!([{"name": "TOKEN", "type": "string", "source": "environment", "value": secret_before}]),
        );
        let after = report(
            vec![step("s1", 1, json!(["x", secret_after.clone()]))],
            "/work",
            json!([{"name": "TOKEN", "type": "string", "source": "environment", "value": secret_after}]),
        );
        let text = describe_changes(&diff_reports(&before, &after)).join("\n");
        assert!(text.contains("[sensitive]"), "{text}");
        assert!(!text.contains("5ec2e7aa"), "{text}");
        assert!(!text.contains("c0ffee11"), "{text}");
    }

    #[test]
    fn timeout_fields_change_fingerprint_and_report_step_diff() {
        let directory = tempfile::tempdir().unwrap();
        let executable = directory
            .path()
            .join(if cfg!(windows) { "tool.exe" } else { "tool" });
        fs::write(&executable, b"fixture").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let resolved_path = fs::canonicalize(&executable).unwrap();
        let declarations = [];
        let inputs = BTreeMap::new();
        let context = RunSettings {
            declarations: &declarations,
            inputs: &inputs,
            cwd: directory.path(),
            capability_policy: None,
            data_flow_policy: None,
            manifest_dir: None,
            manifest_catalog: None,
            max_loop_iterations: crate::runtime::DEFAULT_MAX_LOOP_ITERATIONS,
            loop_budget_scope: crate::runtime::LoopBudgetScope::PerLoop,
        };
        let make_plan = |timeout_ms: u64, kill_after_ms: Option<u64>, signal: Option<&str>| {
            let mut row = json!({
                "id": "s1",
                "line": 1,
                "binary": executable.to_string_lossy(),
                "process": true,
                "argv": ["5"],
                "resolved_path": resolved_path,
                "effective_path_hmac_sha256": "a",
                "timeout_ms": timeout_ms,
            });
            if let Some(kill_after_ms) = kill_after_ms {
                row["kill_after_ms"] = json!(kill_after_ms);
            }
            if let Some(signal) = signal {
                row["timeout_signal"] = json!(signal);
            }
            json!({ "steps": [row] })
        };
        let base_plan = make_plan(1000, None, None);
        let (base_fp, base_settings) = fingerprint(&base_plan, &context).unwrap();
        let base_report = super::report("plan.program", &base_fp, base_plan, base_settings);

        let longer_plan = make_plan(2000, None, None);
        let (longer_fp, longer_settings) = fingerprint(&longer_plan, &context).unwrap();
        let longer_report = super::report("plan.program", &longer_fp, longer_plan, longer_settings);
        assert_ne!(base_fp, longer_fp);
        assert_eq!(
            describe_changes(&diff_reports(&base_report, &longer_report)),
            vec!["step s1: timeout_ms changed".to_owned()]
        );

        let grace_plan = make_plan(1000, Some(250), None);
        let (grace_fp, grace_settings) = fingerprint(&grace_plan, &context).unwrap();
        let grace_report = super::report("plan.program", &grace_fp, grace_plan, grace_settings);
        assert_ne!(base_fp, grace_fp);
        assert_eq!(
            describe_changes(&diff_reports(&base_report, &grace_report)),
            vec!["step s1: kill_after_ms changed".to_owned()]
        );

        let signal_plan = make_plan(1000, Some(250), Some("INT"));
        let (signal_fp, signal_settings) = fingerprint(&signal_plan, &context).unwrap();
        let signal_report = super::report("plan.program", &signal_fp, signal_plan, signal_settings);
        assert_ne!(grace_fp, signal_fp);
        assert_eq!(
            describe_changes(&diff_reports(&grace_report, &signal_report)),
            vec!["step s1: timeout_signal changed".to_owned()]
        );
    }
}
