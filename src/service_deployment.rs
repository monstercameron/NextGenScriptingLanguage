//! Reviewable service definitions for foreground `.program` services.
//!
//! Rendering is pure with respect to the host service manager: this module
//! never writes a unit file, registers a job, or starts/stops a service.

use crate::ast::{InputSource, ListenSource, Trigger};
use anyhow::{anyhow, bail, Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Supported per-user service definition formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceFormat {
    Systemd,
    SystemdTimer,
    Launchd,
}

impl ServiceFormat {
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "systemd" => Ok(Self::Systemd),
            "systemd-timer" => Ok(Self::SystemdTimer),
            "launchd" => Ok(Self::Launchd),
            _ => bail!("service format must be `systemd`, `systemd-timer`, or `launchd`"),
        }
    }
}

/// Inputs used to render a reviewable user service definition.
///
/// `inputs` and `program_arguments` become separate literal argv entries. No
/// shell is involved in either generated format.
pub struct WorkflowServiceRequest<'a> {
    pub format: ServiceFormat,
    pub workflow_path: &'a Path,
    pub executable: &'a Path,
    pub working_directory: &'a Path,
    pub manifest_directory: Option<&'a Path>,
    pub execution_mode: Option<crate::capabilities::ExecutionMode>,
    pub capability_policy: Option<&'a Path>,
    pub data_flow_policy: Option<&'a Path>,
    /// Optional host child environment allowlist; an empty string clears it.
    pub child_environment_allowlist: Option<&'a str>,
    /// Private JSON answers file forwarded to `run` by path.
    pub answers_file: Option<&'a Path>,
    pub label: Option<&'a str>,
    pub inputs: &'a BTreeMap<String, String>,
    pub program_arguments: &'a [String],
    /// systemd-timer only: `Persistent=true` runs activations missed while the host was off.
    pub persistent: bool,
}

/// Render a service definition without installing or activating it.
pub fn render_for_workflow(request: &WorkflowServiceRequest<'_>) -> Result<String> {
    render_for_workflow_with_launchd_home(request, None)
}

/// Render a service definition with optional checkpoint, readiness
/// (`Type=notify`), and watchdog (`WatchdogSec=`) wiring.
pub fn render_for_workflow_with_reliability(
    request: &WorkflowServiceRequest<'_>,
    reliability: &SystemdReliabilityOptions,
) -> Result<String> {
    render_for_workflow_with_launchd_home_and_catalog(
        request,
        None,
        None,
        None,
        HardeningMode::Derived,
        reliability,
    )
}

/// Render a systemd unit with an explicit hardening mode. In `Derived` mode the
/// program's effect plan is computed with `registry`; any undeclared step makes
/// the unit get the baseline, with that step named in a comment.
pub fn render_for_workflow_with_hardening(
    request: &WorkflowServiceRequest<'_>,
    registry: &crate::manifest::Registry,
    hardening: HardeningMode,
) -> Result<String> {
    let reliability = SystemdReliabilityOptions::default();
    render_for_workflow_with_launchd_home_and_catalog(
        request,
        None,
        None,
        Some(registry),
        hardening,
        &reliability,
    )
}

/// Render a systemd unit with both an explicit hardening mode and optional
/// checkpoint, readiness (`Type=notify`), and watchdog (`WatchdogSec=`) wiring.
pub fn render_for_workflow_with_hardening_and_reliability(
    request: &WorkflowServiceRequest<'_>,
    registry: &crate::manifest::Registry,
    hardening: HardeningMode,
    reliability: &SystemdReliabilityOptions,
) -> Result<String> {
    render_for_workflow_with_launchd_home_and_catalog(
        request,
        None,
        None,
        Some(registry),
        hardening,
        reliability,
    )
}

/// Render a service that explicitly uses one packed manifest catalog.
///
/// The generated command stores the canonical catalog file path, so it does
/// not depend on the caller's working directory when the service starts.
pub fn render_for_workflow_with_manifest_catalog(
    request: &WorkflowServiceRequest<'_>,
    manifest_catalog: &Path,
) -> Result<String> {
    let reliability = SystemdReliabilityOptions::default();
    render_for_workflow_with_launchd_home_and_catalog(
        request,
        None,
        Some(manifest_catalog),
        None,
        HardeningMode::Derived,
        &reliability,
    )
}

fn render_for_workflow_with_launchd_home(
    request: &WorkflowServiceRequest<'_>,
    launchd_home: Option<&Path>,
) -> Result<String> {
    let reliability = SystemdReliabilityOptions::default();
    render_for_workflow_with_launchd_home_and_catalog(
        request,
        launchd_home,
        None,
        None,
        HardeningMode::Derived,
        &reliability,
    )
}

fn render_for_workflow_with_launchd_home_and_catalog(
    request: &WorkflowServiceRequest<'_>,
    launchd_home: Option<&Path>,
    manifest_catalog: Option<&Path>,
    registry: Option<&crate::manifest::Registry>,
    hardening_mode: HardeningMode,
    reliability: &SystemdReliabilityOptions,
) -> Result<String> {
    let validated_reliability = validate_reliability_options(request.format, reliability)?;
    if manifest_catalog.is_some() && request.manifest_directory.is_some() {
        bail!("manifest directory and packed manifest catalog are mutually exclusive");
    }
    let workflow = canonical_file(request.workflow_path, "workflow")?;
    let executable = canonical_file(request.executable, "execute binary")?;
    let working_directory = canonical_directory(request.working_directory, "working directory")?;
    let manifest_directory = request
        .manifest_directory
        .map(|path| canonical_directory(path, "manifest directory"))
        .transpose()?;
    let manifest_catalog = manifest_catalog
        .map(|path| canonical_file(path, "manifest catalog"))
        .transpose()?;
    let capability_policy = request
        .capability_policy
        .map(|path| canonical_file(path, "capability policy"))
        .transpose()?;
    let data_flow_policy = request
        .data_flow_policy
        .map(|path| canonical_file(path, "data-flow policy"))
        .transpose()?;
    let answers_file = request
        .answers_file
        .map(validate_private_answers_file)
        .transpose()?;
    let label = request
        .label
        .map(str::to_owned)
        .unwrap_or_else(|| default_label(&workflow));
    validate_label(&label)?;

    let source = fs::read_to_string(&workflow)
        .with_context(|| format!("reading workflow {}", workflow.display()))?;
    let program = crate::parser::parse(&source)
        .with_context(|| format!("parsing workflow {}", workflow.display()))?;
    let trigger = program
        .trigger
        .as_ref()
        .ok_or_else(|| anyhow!("service generation requires a triggered workflow"))?;
    if matches!(
        trigger,
        Trigger::Listen {
            source: ListenSource::Stdin,
            ..
        }
    ) {
        bail!(
            "cannot generate a managed service for a stdin listener; the service manager does not provide a durable event producer"
        );
    }

    if answers_file.is_none() {
        validate_explicit_environment_inputs(&program.inputs, request.inputs)?;
    }
    let supplied = crate::inputs::parse_cli_arguments(
        &program.inputs,
        request.inputs,
        request.program_arguments,
    )?;
    for declaration in &program.inputs {
        if answers_file.is_some() {
            continue;
        }
        if (crate::ast::is_sensitive(declaration)
            || declaration
                .source
                .as_ref()
                .and_then(InputSource::environment_name)
                .is_some())
            && request.inputs.contains_key(&declaration.name)
        {
            bail!(
                "service generation refuses to embed sensitive or environment input {:?} in the unit command line; secure --answers file support is required",
                declaration.name
            );
        }
    }
    validate_service_inputs(&program.inputs, &supplied, request.program_arguments.len())?;

    if request.persistent && request.format != ServiceFormat::SystemdTimer {
        bail!("persistent catch-up applies only to the systemd-timer format");
    }
    // A timer activation runs the handler once. `run --once` executes the body
    // immediately instead of waiting for the next calendar tick.
    let calendar = match request.format {
        ServiceFormat::SystemdTimer => match trigger {
            Trigger::Cron { expression, .. } => calendar_specs(expression)?,
            _ => bail!(
                "systemd-timer requires a workflow scheduled with `on schedule \"<cron expression>\"`"
            ),
        },
        ServiceFormat::Systemd | ServiceFormat::Launchd => Vec::new(),
    };
    // Computed before the policy path is moved into argv below.
    let hardening = match request.format {
        ServiceFormat::Systemd | ServiceFormat::SystemdTimer => match hardening_mode {
            HardeningMode::Off => String::new(),
            HardeningMode::Baseline => format!(
                "# baseline: always-safe directives requested for this unit\n{}",
                baseline_directives()
            ),
            HardeningMode::Derived => {
                let policy = capability_policy
                    .as_deref()
                    .map(read_policy_for_review)
                    .transpose()?;
                let plan_facts = match registry {
                    Some(registry) => Some(effect_plan_facts(
                        &program,
                        registry,
                        &workflow.display().to_string(),
                    )?),
                    None => None,
                };
                let undeclared = plan_facts
                    .as_ref()
                    .map(|facts| facts.undeclared_reasons.as_slice())
                    .unwrap_or(&[]);
                derived_hardening_with_plan(
                    policy.as_ref(),
                    &working_directory,
                    undeclared,
                    plan_facts.as_ref(),
                )?
            }
        },
        ServiceFormat::Launchd => String::new(),
    };
    let mut argv = vec![utf8_path(&executable, "execute binary")?, "run".into()];
    if request.format == ServiceFormat::SystemdTimer {
        argv.push("--once".into());
    }
    if let Some(path) = manifest_directory {
        argv.extend([
            "--manifest-dir".into(),
            utf8_path(&path, "manifest directory")?,
        ]);
    }
    if let Some(path) = manifest_catalog {
        argv.extend([
            "--manifest-catalog".into(),
            utf8_path(&path, "manifest catalog")?,
        ]);
    }
    if let Some(mode) = request.execution_mode {
        // Fail closed like the run path: an untrusted service without a policy
        // would refuse at startup, so the generator refuses instead of
        // emitting a unit that cannot start.
        if mode == crate::capabilities::ExecutionMode::Untrusted
            && request.capability_policy.is_none()
        {
            bail!("untrusted execution requires a capability policy");
        }
        argv.extend(["--execution-mode".into(), mode.as_str().into()]);
    }
    if let Some(path) = capability_policy {
        argv.extend([
            "--capability-policy".into(),
            utf8_path(&path, "capability policy")?,
        ]);
    }
    if let Some(path) = data_flow_policy {
        argv.extend([
            "--data-flow-policy".into(),
            utf8_path(&path, "data-flow policy")?,
        ]);
    }
    if let Some(value) = request.child_environment_allowlist {
        let names = crate::capabilities::parse_child_environment_allowlist(value)?;
        if names.is_empty() {
            argv.push("--clear-env".into());
        } else {
            argv.push("--env-allow".into());
            argv.push(names.join(","));
        }
    }
    if let Some(path) = answers_file {
        argv.extend(["--answers".into(), utf8_path(&path, "answers file")?]);
    } else {
        for (name, value) in request.inputs {
            argv.push("--input".into());
            argv.push(format!("{name}={value}"));
        }
    }
    if let Some(checkpoint_dir) = &validated_reliability.checkpoint_dir {
        argv.extend([
            "--checkpoint".into(),
            checkpoint_dir.clone(),
            "--resume".into(),
        ]);
    }
    argv.push(utf8_path(&workflow, "workflow")?);
    if !request.program_arguments.is_empty() {
        argv.push("--".into());
        argv.extend(request.program_arguments.iter().cloned());
    }
    validate_arguments(&argv)?;

    match request.format {
        ServiceFormat::Systemd => render_systemd(
            &label,
            &working_directory,
            &argv,
            &hardening,
            &validated_reliability,
        ),
        ServiceFormat::SystemdTimer => render_systemd_timer(
            &label,
            &working_directory,
            &argv,
            &calendar,
            request.persistent,
            &hardening,
            &validated_reliability,
        ),
        ServiceFormat::Launchd => render_launchd(&label, &working_directory, &argv, launchd_home),
    }
}

/// Resolve and verify that an unattended answers file is private to the caller.
pub fn validate_private_answers_file(path: &Path) -> Result<PathBuf> {
    let path = canonical_file(path, "answers file")?;
    let metadata = fs::metadata(&path)
        .with_context(|| format!("reading answers file metadata {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        // SAFETY: geteuid reads the effective user id and has no pointer arguments or side effects.
        if metadata.uid() != unsafe { libc::geteuid() }
            || metadata.permissions().mode() & 0o777 != 0o600
        {
            bail!(
                "answers file {} must be owned by the current user and have mode 0600",
                path.display()
            );
        }
    }
    #[cfg(windows)]
    {
        let _ = metadata;
        let file = crate::security::open_private_file(&path)
            .with_context(|| format!("opening answers file {}", path.display()))?;
        crate::security::validate_private_windows_acl(&file, &path)?;
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = metadata;
        bail!(
            "cannot verify that answers file {} is private on this platform",
            path.display()
        );
    }
    #[cfg(unix)]
    {
        Ok(path)
    }
    #[cfg(windows)]
    {
        Ok(path)
    }
}

fn validate_explicit_environment_inputs(
    declarations: &[crate::ast::InputDeclaration],
    explicit: &BTreeMap<String, String>,
) -> Result<()> {
    for declaration in declarations {
        if declaration
            .source
            .as_ref()
            .and_then(InputSource::environment_name)
            .is_some()
            && !explicit.contains_key(&declaration.name)
        {
            bail!(
                "workflow input {:?} is sourced from the caller environment; supply it explicitly with `--input {}=VALUE` so the generated service does not depend on an implicit login environment",
                declaration.name,
                declaration.name
            );
        }
    }
    Ok(())
}

fn validate_service_inputs(
    declarations: &[crate::ast::InputDeclaration],
    supplied: &BTreeMap<String, crate::ast::Value>,
    positional_count: usize,
) -> Result<()> {
    for declaration in declarations {
        if supplied.contains_key(&declaration.name) || declaration.default.is_some() {
            continue;
        }
        match declaration.source.as_ref() {
            Some(InputSource::Environment(_))
            | Some(
                InputSource::Flag { env: Some(_), .. } | InputSource::Option { env: Some(_), .. },
            ) => bail!(
                "workflow input {:?} is sourced from the caller environment; supply it explicitly with `--input {}=VALUE` so the generated service does not depend on an implicit login environment",
                declaration.name,
                declaration.name
            ),
            Some(InputSource::Arguments) => {}
            // The loader always supplies a location default, so this arm is unreachable
            // for loaded programs; a service reads its own program file's location.
            Some(InputSource::ProgramDirectory | InputSource::ProgramPath) => {}
            // An absent flag is false, so a service needs no value for it.
            Some(InputSource::Flag { .. }) => {}
            Some(InputSource::Option { .. }) => bail!(
                "workflow option {:?} has no value for the generated service; supply `--input {}=VALUE` or give the option a default",
                declaration.name,
                declaration.name
            ),
            Some(InputSource::Prompt { .. }) => bail!(
                "workflow input {:?} is asked on a terminal; supply it with `--input {}=VALUE` or a default so the generated service needs no terminal",
                declaration.name,
                declaration.name
            ),
            Some(InputSource::Argument(position)) if *position <= positional_count => {}
            Some(InputSource::Argument(position)) => bail!(
                "workflow needs positional input {:?} at argument {position}; supply it after `--`",
                declaration.name
            ),
            None => bail!(
                "workflow needs input {:?}; supply `--input {}=VALUE`",
                declaration.name,
                declaration.name
            ),
        }
    }
    Ok(())
}

fn validate_arguments(arguments: &[String]) -> Result<()> {
    for argument in arguments {
        if argument
            .bytes()
            .any(|byte| byte == 0 || byte.is_ascii_control())
        {
            bail!("service argv cannot contain NUL or control characters");
        }
    }
    Ok(())
}

fn canonical_existing(path: &Path, label: &str) -> Result<PathBuf> {
    let path =
        fs::canonicalize(path).with_context(|| format!("resolving {label} {}", path.display()))?;
    Ok(path)
}

fn canonical_file(path: &Path, label: &str) -> Result<PathBuf> {
    let path = canonical_existing(path, label)?;
    if !path.is_file() {
        bail!("{label} must be a file: {}", path.display());
    }
    Ok(path)
}

fn canonical_directory(path: &Path, label: &str) -> Result<PathBuf> {
    let path = canonical_existing(path, label)?;
    if !path.is_dir() {
        bail!("{label} must be a directory: {}", path.display());
    }
    Ok(path)
}

fn utf8_path(path: &Path, label: &str) -> Result<String> {
    path.to_str().map(str::to_owned).ok_or_else(|| {
        anyhow!("{label} path cannot be represented as UTF-8 for a service definition")
    })
}

fn default_label(workflow: &Path) -> String {
    let stem = workflow
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("workflow");
    let mut slug = String::with_capacity(stem.len());
    let mut separator = false;
    for character in stem.chars().flat_map(char::to_lowercase) {
        if character.is_ascii_alphanumeric() {
            if separator && !slug.is_empty() {
                slug.push('-');
            }
            slug.push(character);
            separator = false;
        } else {
            separator = true;
        }
    }
    if slug.is_empty() {
        slug.push_str("workflow");
    }
    format!("com.execute.{slug}")
}

fn validate_label(label: &str) -> Result<()> {
    let valid_chars = label
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'));
    if label.len() > 255
        || !valid_chars
        || !label.contains('.')
        || label.split('.').any(str::is_empty)
        || label.bytes().any(|byte| byte.is_ascii_control())
    {
        bail!(
            "service label must be a dotted identifier using only ASCII letters, digits, dots, and hyphens"
        );
    }
    Ok(())
}

/// Parse a capability policy to derive review text from it. This does not check
/// the owner-only privacy rule that `CapabilityPolicy::load` applies: the
/// generator grants nothing and installs nothing, and the service that runs
/// this policy still loads it with that check.
fn read_policy_for_review(path: &Path) -> Result<crate::capabilities::CapabilityPolicy> {
    let source = fs::read_to_string(path)
        .with_context(|| format!("reading capability policy {}", path.display()))?;
    crate::capabilities::CapabilityPolicy::from_json(&source)
        .with_context(|| format!("loading capability policy {}", path.display()))
}

/// Which sandbox directives a systemd unit receives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HardeningMode {
    /// Directives the capability policy states. A program with undeclared
    /// effects gets the baseline instead, with the steps that forced it named.
    Derived,
    /// The always-safe baseline, whether or not a policy is supplied.
    Baseline,
    /// No sandbox directives (`--hardening none`).
    Off,
}

impl HardeningMode {
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "derived" => Ok(Self::Derived),
            "baseline" => Ok(Self::Baseline),
            "none" => Ok(Self::Off),
            _ => bail!("hardening must be `derived`, `baseline`, or `none`"),
        }
    }
}

/// Directives used when the program's effects cannot all be stated. Each one
/// is safe for any program, so none of them claims more than the plan supports.
const BASELINE_DIRECTIVES: &[&str] = &[
    "PrivateTmp=yes",
    "ProtectKernelTunables=yes",
    "ProtectKernelModules=yes",
    "ProtectControlGroups=yes",
    "LockPersonality=yes",
];

fn baseline_directives() -> String {
    BASELINE_DIRECTIVES
        .iter()
        .map(|directive| format!("{directive}\n"))
        .collect()
}

/// Static summary of a program's effect plan, extracted from `explain_json`.
#[derive(Debug, Default)]
struct EffectPlanFacts {
    undeclared_reasons: Vec<String>,
    writes: bool,
    write_paths: Vec<String>,
    has_unresolved_write_paths: bool,
    read_paths: Vec<String>,
    has_unresolved_read_paths: bool,
    network: bool,
    cwd_changes: bool,
    privileged: bool,
}

/// Inspect the program's effect plan using the same registry the run path would
/// use, collecting undeclared steps and the declared effect facts needed to
/// derive systemd sandbox directives.
fn effect_plan_facts(
    program: &crate::ast::Program,
    registry: &crate::manifest::Registry,
    workflow: &str,
) -> Result<EffectPlanFacts> {
    let plan = crate::agent::explain::explain_json(program, registry, workflow)?;
    let mut facts = EffectPlanFacts::default();
    for row in plan["steps"].as_array().into_iter().flatten() {
        if row["undeclared"] == true {
            let line = row["line"]
                .as_u64()
                .map_or_else(|| "?".to_owned(), |line| line.to_string());
            let what = row["binary"]
                .as_str()
                .or_else(|| row["kind"].as_str())
                .unwrap_or("step");
            facts
                .undeclared_reasons
                .push(format!("line {line}: {what} has no declared effects"));
        }
        if row["writes"] == true {
            facts.writes = true;
            if matches!(row["kind"].as_str(), Some("save" | "append" | "redirect")) {
                if row["path_is_runtime"] == true {
                    facts.has_unresolved_write_paths = true;
                } else if let Some(path) = row["path"].as_str() {
                    facts.write_paths.push(path.to_owned());
                } else {
                    facts.has_unresolved_write_paths = true;
                }
            } else {
                facts.has_unresolved_write_paths = true;
            }
        }
        let effect_reads = row["effects"].as_array().is_some_and(|effects| {
            effects.iter().any(|effect| {
                effect.as_str().is_some_and(|effect| {
                    effect == "filesystem.read"
                        || effect.starts_with("fs.read")
                        || effect.starts_with("file.read")
                })
            })
        });
        if row["reads"] == true || effect_reads {
            if row["kind"].as_str() == Some("read") && row["path_is_runtime"] != true {
                if let Some(path) = row["path"].as_str() {
                    facts.read_paths.push(path.to_owned());
                } else {
                    facts.has_unresolved_read_paths = true;
                }
            } else {
                facts.has_unresolved_read_paths = true;
            }
        }
        if row["network"] == true {
            facts.network = true;
        }
        if row["cwd_change"] == true {
            facts.cwd_changes = true;
        }
        if row["privileged"] == true {
            facts.privileged = true;
        }
    }
    if let Some(summary) = plan["summary"].as_object() {
        facts.writes |= summary
            .get("writes")
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        facts.network |= summary
            .get("network")
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        facts.cwd_changes |= summary
            .get("cwd_changes")
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        facts.privileged |= summary
            .get("privileged")
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        if summary
            .get("runtime_write_paths")
            .and_then(|value| value.as_u64())
            .unwrap_or(0)
            > 0
        {
            facts.has_unresolved_write_paths = true;
        }
    }
    Ok(facts)
}

/// True when `path` lies inside a standard Linux home directory or `$HOME`.
fn is_home_path(path: &Path) -> bool {
    if path.starts_with("/home") || path.starts_with("/root") || path.starts_with("/run/user") {
        return true;
    }
    if let Some(home) = std::env::var_os("HOME").filter(|home| !home.is_empty()) {
        let home = Path::new(&home);
        if home != Path::new("/") && home.is_absolute() && path.starts_with(home) {
            return true;
        }
    }
    false
}

/// Sandbox directives derived from the capability policy (without an effect plan).
#[cfg(test)]
fn derived_hardening(
    policy: Option<&crate::capabilities::CapabilityPolicy>,
    working_directory: &Path,
    undeclared: &[String],
) -> Result<String> {
    derived_hardening_with_plan(policy, working_directory, undeclared, None)
}

/// Sandbox directives that the capability policy and/or effect plan state, each
/// preceded by a comment naming the fact that justifies it.
///
/// `undeclared` lists steps whose effects are not declared. When there are any,
/// the result is the baseline only, and each step is named in a comment.
fn derived_hardening_with_plan(
    policy: Option<&crate::capabilities::CapabilityPolicy>,
    working_directory: &Path,
    undeclared: &[String],
    plan: Option<&EffectPlanFacts>,
) -> Result<String> {
    if policy.is_none() && plan.is_none() {
        return Ok(String::new());
    }
    if !undeclared.is_empty() {
        let mut lines = String::from(
            "# baseline: the program has steps whose effects are not declared, so no more is claimed\n",
        );
        for reason in undeclared {
            // Keep each reason on one comment line, so it cannot inject a directive.
            let text: String = reason
                .chars()
                .map(|character| {
                    if character.is_control() {
                        ' '
                    } else {
                        character
                    }
                })
                .collect();
            lines.push_str(&format!("# baseline forced by: {text}\n"));
        }
        lines.push_str(&baseline_directives());
        return Ok(lines);
    }

    let mut lines = String::new();

    // Privilege boundary.
    let policy_denies_privileged = policy.is_some_and(|policy| policy.deny_privileged);
    let plan_non_privileged = plan.is_some_and(|facts| !facts.privileged);
    if policy_denies_privileged || plan_non_privileged {
        if policy_denies_privileged {
            lines.push_str("# derived: capability policy sets deny_privileged\n");
        } else {
            lines.push_str("# derived: effect plan has no privileged steps\n");
        }
        lines.push_str("NoNewPrivileges=yes\n");
        lines.push_str("# derived: no privilege or root effect required\n");
        lines.push_str("CapabilityBoundingSet=\n");
        lines.push_str("# derived: no setuid/setgid transitions required\n");
        lines.push_str("RestrictSUIDSGID=yes\n");
    }

    // Network boundary.
    let has_network = match policy {
        Some(policy) => policy.applets.values().any(|grant| grant.network),
        None => plan.is_some_and(|facts| facts.network),
    };
    if !has_network {
        if policy.is_some() {
            lines.push_str("# derived: no applet grants network access\n");
        } else {
            lines.push_str("# derived: effect plan has no network access\n");
        }
        lines.push_str("PrivateNetwork=yes\n");
        lines.push_str("# derived: no network access; restrict sockets to AF_UNIX\n");
        lines.push_str("RestrictAddressFamilies=AF_UNIX\n");
    } else {
        if policy.is_some() {
            lines.push_str(
                "# derived: capability policy grants network access; allow UNIX and IP sockets\n",
            );
        } else {
            lines.push_str("# derived: effect plan uses network; allow UNIX and IP sockets\n");
        }
        lines.push_str("RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6\n");
    }

    // Filesystem write and home-directory boundary.
    if let Some(policy) = policy {
        let mut writes: Vec<&Path> = policy
            .applets
            .values()
            .flat_map(|grant| grant.filesystem.write.iter().map(PathBuf::as_path))
            .collect();
        if let Some(host) = &policy.host {
            writes.extend(host.filesystem.write.iter().map(PathBuf::as_path));
        }
        if writes.iter().all(|path| path.is_absolute()) {
            let mut roots = BTreeSet::new();
            let mut home_write = false;
            for path in writes {
                let resolved =
                    crate::capabilities::canonicalize_for_grant(path, working_directory)?;
                home_write |= is_home_path(&resolved);
                roots.insert(utf8_path(&resolved, "filesystem write grant")?);
            }
            let mut reads: Vec<&Path> = policy
                .applets
                .values()
                .flat_map(|grant| grant.filesystem.read.iter().map(PathBuf::as_path))
                .collect();
            if let Some(host) = &policy.host {
                reads.extend(host.filesystem.read.iter().map(PathBuf::as_path));
            }
            let mut home_read = false;
            for path in reads {
                if path.is_absolute() {
                    let resolved =
                        crate::capabilities::canonicalize_for_grant(path, working_directory)?;
                    home_read |= is_home_path(&resolved);
                } else {
                    home_read |= is_home_path(working_directory);
                }
            }
            lines.push_str("# derived: writes are limited to the filesystem write grants\n");
            lines.push_str("ProtectSystem=strict\n");
            for root in roots {
                lines.push_str("# derived: filesystem write grant\n");
                lines.push_str(&format!("ReadWritePaths={}\n", unit_value(&root)?));
            }
            append_protect_home(
                &mut lines,
                home_write,
                home_read || is_home_path(working_directory),
                false,
            );
        } else {
            lines.push_str(
                "# not derived: a filesystem write grant is relative to the working directory\n",
            );
        }
    } else if let Some(facts) = plan {
        let relative_with_cwd_change = facts.cwd_changes
            && facts
                .write_paths
                .iter()
                .any(|path| !Path::new(path).is_absolute());
        if facts.writes && facts.has_unresolved_write_paths {
            lines.push_str(
                "# not derived: effect plan includes writes with paths not statically known\n",
            );
        } else if facts.writes && relative_with_cwd_change {
            lines.push_str(
                "# not derived: effect plan changes working directory with relative write paths\n",
            );
        } else {
            let mut roots = BTreeSet::new();
            let mut home_write = false;
            for raw_path in &facts.write_paths {
                let resolved = crate::capabilities::canonicalize_for_grant(
                    Path::new(raw_path),
                    working_directory,
                )?;
                home_write |= is_home_path(&resolved);
                roots.insert(utf8_path(&resolved, "effect plan write path")?);
            }
            let mut home_read = false;
            let mut unresolved_reads = facts.has_unresolved_read_paths;
            for raw_path in &facts.read_paths {
                let path = Path::new(raw_path);
                if !path.is_absolute() && facts.cwd_changes {
                    unresolved_reads = true;
                } else {
                    let resolved =
                        crate::capabilities::canonicalize_for_grant(path, working_directory)?;
                    home_read |= is_home_path(&resolved);
                }
            }
            if roots.is_empty() {
                lines.push_str("# derived: effect plan declares no filesystem writes\n");
            } else {
                lines.push_str("# derived: writes are limited to static effect-plan write paths\n");
            }
            lines.push_str("ProtectSystem=strict\n");
            for root in roots {
                lines.push_str("# derived: static effect-plan write path\n");
                lines.push_str(&format!("ReadWritePaths={}\n", unit_value(&root)?));
            }
            append_protect_home(
                &mut lines,
                home_write,
                home_read || is_home_path(working_directory),
                unresolved_reads,
            );
        }
    }

    // Derived sandbox defaults valid for both --user and --system units.
    lines.push_str("# derived: isolate temporary directory from the host\n");
    lines.push_str("PrivateTmp=yes\n");
    lines.push_str("# derived: program requires no direct hardware device access\n");
    lines.push_str("PrivateDevices=yes\n");
    lines.push_str("# derived: program requires no kernel sysctl or procfs writes\n");
    lines.push_str("ProtectKernelTunables=yes\n");
    lines.push_str("# derived: program requires no kernel module loading\n");
    lines.push_str("ProtectKernelModules=yes\n");
    lines.push_str("# derived: program requires no control group modifications\n");
    lines.push_str("ProtectControlGroups=yes\n");
    lines.push_str("# derived: program requires no namespace creation\n");
    lines.push_str("RestrictNamespaces=yes\n");
    lines.push_str("# derived: prevent execution domain changes\n");
    lines.push_str("LockPersonality=yes\n");
    lines.push_str("# derived: program requires no realtime scheduling\n");
    lines.push_str("RestrictRealtime=yes\n");
    lines.push_str("# derived: restrict syscalls to the native architecture\n");
    lines.push_str("SystemCallArchitectures=native\n");
    lines.push_str("# derived: create files private to the service owner\n");
    lines.push_str("UMask=0077\n");

    Ok(lines)
}

fn append_protect_home(
    lines: &mut String,
    home_write: bool,
    home_read: bool,
    unresolved_reads: bool,
) {
    if home_write {
        lines.push_str(
            "# derived: write path is under a home directory; restrict other home access to read-only\n",
        );
        lines.push_str("ProtectHome=read-only\n");
    } else if home_read || unresolved_reads {
        lines.push_str("# derived: reads or working directory may access a home directory\n");
        lines.push_str("ProtectHome=read-only\n");
    } else {
        lines.push_str("# derived: no home-directory reads or writes declared\n");
        lines.push_str("ProtectHome=yes\n");
    }
}

fn working_directory_value(path: &str) -> Result<String> {
    validate_arguments(&[path.to_owned()])?;
    let mut escaped = String::with_capacity(path.len());
    for character in path.chars() {
        match character {
            '%' => escaped.push_str("%%"),
            '\\' => escaped.push_str("\\\\"),
            _ => escaped.push(character),
        }
    }
    Ok(escaped)
}

/// Maximum accepted `WatchdogSec=` duration in seconds (24 hours).
pub const MAX_WATCHDOG_SEC: u64 = 86_400;

/// Maximum accepted `StartLimitIntervalSec=` duration in seconds (24 hours).
pub const MAX_START_LIMIT_INTERVAL_SEC: u64 = 86_400;

/// Maximum accepted `StartLimitBurst=` count.
pub const MAX_START_LIMIT_BURST: u32 = 1_000;

/// Maximum accepted `sd_notify` datagram payload length in bytes.
const MAX_NOTIFY_PAYLOAD_BYTES: usize = 65_535;

/// Optional checkpoint, readiness (`Type=notify`), and watchdog wiring for
/// generated systemd service definitions.
///
/// The default value leaves rendered units identical to the legacy
/// `Type=simple` output.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SystemdReliabilityOptions {
    /// Durable checkpoint directory passed via `--checkpoint <dir> --resume` on
    /// `ExecStart` so restarts resume their prior checkpoint instead of
    /// starting blank.
    pub checkpoint_dir: Option<PathBuf>,
    /// Systemd `StateDirectory=` relative directory identifier.
    pub state_directory: Option<String>,
    /// Systemd `RuntimeDirectory=` relative directory identifier.
    pub runtime_directory: Option<String>,
    /// Emit `Type=notify` and `NotifyAccess=main` so systemd waits for
    /// `sd_notify` `READY=1`.
    pub notify_ready: bool,
    /// Emit `WatchdogSec=<n>s` (and `NotifyAccess=main`) alongside
    /// `Restart=on-failure`. Must be in `1..=MAX_WATCHDOG_SEC`.
    pub watchdog_sec: Option<u64>,
    /// Optional systemd `[Unit]` `StartLimitIntervalSec=<n>s` bound.
    /// Must be in `1..=MAX_START_LIMIT_INTERVAL_SEC`.
    pub start_limit_interval_sec: Option<u64>,
    /// Optional systemd `[Unit]` `StartLimitBurst=<n>` bound.
    /// Must be in `1..=MAX_START_LIMIT_BURST`.
    pub start_limit_burst: Option<u32>,
}

impl SystemdReliabilityOptions {
    fn is_default(&self) -> bool {
        self.checkpoint_dir.is_none()
            && self.state_directory.is_none()
            && self.runtime_directory.is_none()
            && !self.notify_ready
            && self.watchdog_sec.is_none()
            && self.start_limit_interval_sec.is_none()
            && self.start_limit_burst.is_none()
    }
}

#[derive(Debug, Default)]
struct ValidatedReliability {
    checkpoint_dir: Option<String>,
    state_directory: Option<String>,
    runtime_directory: Option<String>,
    notify_ready: bool,
    watchdog_sec: Option<u64>,
    start_limit_interval_sec: Option<u64>,
    start_limit_burst: Option<u32>,
}

fn validate_checkpoint_dir(path: &Path) -> Result<String> {
    let text = utf8_path(path, "checkpoint directory")?;
    if text.is_empty() {
        bail!("checkpoint directory must not be empty");
    }
    if text
        .bytes()
        .any(|byte| byte == 0 || byte.is_ascii_control())
    {
        bail!("checkpoint directory cannot contain NUL or control characters");
    }
    if !path.is_absolute() {
        bail!("checkpoint directory must be an absolute path: {text}");
    }
    if path
        .components()
        .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        bail!("checkpoint directory cannot contain '..' path traversal components: {text}");
    }
    Ok(text)
}

fn validate_systemd_directory_name(value: &str, directive: &str) -> Result<String> {
    if value.is_empty() || value.len() > 255 {
        bail!("{directive} must be between 1 and 255 bytes");
    }
    if value.starts_with('/') || value.ends_with('/') {
        bail!("{directive} must be a relative directory name without leading or trailing '/'");
    }
    if value
        .bytes()
        .any(|byte| byte == 0 || byte.is_ascii_control() || byte.is_ascii_whitespace())
    {
        bail!("{directive} cannot contain NUL, control characters, or whitespace");
    }
    if !value
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'/'))
    {
        bail!(
            "{directive} must use only ASCII letters, digits, '-', '_', '.', and '/' segment separators"
        );
    }
    for segment in value.split('/') {
        if segment.is_empty() {
            bail!("{directive} must not contain empty path segments");
        }
        if segment.starts_with('.') || segment.starts_with('-') {
            bail!("{directive} path segments must not start with '.' or '-'");
        }
    }
    Ok(value.to_owned())
}

fn validate_reliability_options(
    format: ServiceFormat,
    options: &SystemdReliabilityOptions,
) -> Result<ValidatedReliability> {
    match format {
        ServiceFormat::Launchd => {
            if !options.is_default() {
                bail!(
                    "systemd reliability options apply only to systemd service formats, not launchd"
                );
            }
            return Ok(ValidatedReliability::default());
        }
        ServiceFormat::SystemdTimer => {
            if options.checkpoint_dir.is_some() {
                bail!(
                    "checkpoint_dir cannot be combined with systemd-timer (--once cannot be combined with checkpoints)"
                );
            }
            if options.notify_ready {
                bail!("notify_ready (Type=notify) applies only to systemd, not systemd-timer");
            }
            if options.watchdog_sec.is_some() {
                bail!("watchdog_sec (WatchdogSec=) applies only to systemd, not systemd-timer");
            }
            if options.start_limit_interval_sec.is_some() || options.start_limit_burst.is_some() {
                bail!("start limit directives apply only to systemd, not systemd-timer");
            }
        }
        ServiceFormat::Systemd => {}
    }

    let checkpoint_dir = options
        .checkpoint_dir
        .as_deref()
        .map(validate_checkpoint_dir)
        .transpose()?;
    let state_directory = options
        .state_directory
        .as_deref()
        .map(|value| validate_systemd_directory_name(value, "StateDirectory"))
        .transpose()?;
    let runtime_directory = options
        .runtime_directory
        .as_deref()
        .map(|value| validate_systemd_directory_name(value, "RuntimeDirectory"))
        .transpose()?;
    if let Some(seconds) = options.watchdog_sec {
        if !(1..=MAX_WATCHDOG_SEC).contains(&seconds) {
            bail!("WatchdogSec must be between 1 and {MAX_WATCHDOG_SEC} seconds");
        }
    }
    if let Some(seconds) = options.start_limit_interval_sec {
        if !(1..=MAX_START_LIMIT_INTERVAL_SEC).contains(&seconds) {
            bail!(
                "StartLimitIntervalSec must be between 1 and {MAX_START_LIMIT_INTERVAL_SEC} seconds"
            );
        }
    }
    if let Some(burst) = options.start_limit_burst {
        if !(1..=MAX_START_LIMIT_BURST).contains(&burst) {
            bail!("StartLimitBurst must be between 1 and {MAX_START_LIMIT_BURST}");
        }
    }

    Ok(ValidatedReliability {
        checkpoint_dir,
        state_directory,
        runtime_directory,
        notify_ready: options.notify_ready,
        watchdog_sec: options.watchdog_sec,
        start_limit_interval_sec: options.start_limit_interval_sec,
        start_limit_burst: options.start_limit_burst,
    })
}

/// Well-known systemd notification states sent over `NOTIFY_SOCKET`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotifyState {
    /// Service finished startup and is ready to handle work (`READY=1`).
    Ready,
    /// Watchdog keepalive ping (`WATCHDOG=1`).
    Watchdog,
    /// Service is shutting down cleanly (`STOPPING=1`).
    Stopping,
}

impl NotifyState {
    /// Wire payload sent to systemd over `NOTIFY_SOCKET`.
    pub fn as_payload(self) -> &'static str {
        match self {
            Self::Ready => "READY=1",
            Self::Watchdog => "WATCHDOG=1",
            Self::Stopping => "STOPPING=1",
        }
    }
}

fn validate_notify_socket(socket_path: &str) -> Result<()> {
    if socket_path.is_empty() {
        bail!("NOTIFY_SOCKET must not be empty");
    }
    if socket_path
        .bytes()
        .any(|byte| byte == 0 || byte.is_ascii_control())
    {
        bail!("NOTIFY_SOCKET cannot contain NUL or control characters");
    }
    if let Some(abstract_name) = socket_path.strip_prefix('@') {
        if abstract_name.is_empty() {
            bail!("abstract NOTIFY_SOCKET name must not be empty");
        }
        return Ok(());
    }
    if !socket_path.starts_with('/') {
        bail!(
            "NOTIFY_SOCKET must be an absolute path starting with '/' or an abstract socket starting with '@'"
        );
    }
    Ok(())
}

fn validate_notify_payload(payload: &str) -> Result<()> {
    if payload.is_empty() {
        bail!("sd_notify payload must not be empty");
    }
    if payload.len() > MAX_NOTIFY_PAYLOAD_BYTES {
        bail!("sd_notify payload exceeds {MAX_NOTIFY_PAYLOAD_BYTES} bytes");
    }
    if payload.as_bytes().contains(&0) {
        bail!("sd_notify payload cannot contain NUL bytes");
    }
    Ok(())
}

/// Send a systemd readiness, watchdog, or shutdown notification over the socket
/// named by `NOTIFY_SOCKET`.
///
/// Returns `Ok(false)` when `NOTIFY_SOCKET` is unset or empty, matching
/// `sd_notify(3)` outside a systemd-managed service.
pub fn sd_notify(state: NotifyState) -> Result<bool> {
    let value = std::env::var_os("NOTIFY_SOCKET");
    sd_notify_from_env(value.as_deref(), state)
}

fn sd_notify_from_env(value: Option<&std::ffi::OsStr>, state: NotifyState) -> Result<bool> {
    let Some(raw) = value else {
        return Ok(false);
    };
    if raw.is_empty() {
        return Ok(false);
    }
    let socket_path = raw
        .to_str()
        .ok_or_else(|| anyhow!("NOTIFY_SOCKET path must be valid UTF-8"))?;
    sd_notify_socket(socket_path, state.as_payload())?;
    Ok(true)
}

/// Send a raw `sd_notify` datagram payload to an explicit Unix socket path (or
/// Linux `@abstract` namespace socket).
pub fn sd_notify_socket(socket_path: &str, payload: &str) -> Result<()> {
    validate_notify_socket(socket_path)?;
    validate_notify_payload(payload)?;
    #[cfg(unix)]
    {
        use std::os::unix::net::UnixDatagram;
        let socket =
            UnixDatagram::unbound().context("creating Unix datagram socket for sd_notify")?;
        let sent = if let Some(abstract_name) = socket_path.strip_prefix('@') {
            #[cfg(any(target_os = "linux", target_os = "android"))]
            {
                use std::os::linux::net::SocketAddrExt;
                let addr =
                    std::os::unix::net::SocketAddr::from_abstract_name(abstract_name.as_bytes())
                        .context("invalid abstract NOTIFY_SOCKET name")?;
                socket
                    .send_to_addr(payload.as_bytes(), &addr)
                    .with_context(|| format!("sending sd_notify payload to {socket_path}"))?
            }
            #[cfg(not(any(target_os = "linux", target_os = "android")))]
            {
                let _ = abstract_name;
                bail!("abstract NOTIFY_SOCKET addresses are only supported on Linux");
            }
        } else {
            socket
                .send_to(payload.as_bytes(), socket_path)
                .with_context(|| format!("sending sd_notify payload to {socket_path}"))?
        };
        if sent != payload.len() {
            bail!(
                "short sd_notify write to {socket_path}: sent {sent} of {} bytes",
                payload.len()
            );
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        bail!("sd_notify over NOTIFY_SOCKET is only supported on Unix platforms");
    }
}

fn render_systemd(
    label: &str,
    working_directory: &Path,
    argv: &[String],
    hardening: &str,
    reliability: &ValidatedReliability,
) -> Result<String> {
    let description = unit_value(&format!("Execute workflow {label}"))?;
    let working_directory =
        working_directory_value(&utf8_path(working_directory, "working directory")?)?;
    let command = argv
        .iter()
        .map(|argument| exec_argument(argument))
        .collect::<Result<Vec<_>>>()?
        .join(" ");
    let mut unit_limits = String::new();
    if let Some(seconds) = reliability.start_limit_interval_sec {
        unit_limits.push_str(&format!("StartLimitIntervalSec={seconds}s\n"));
    }
    if let Some(burst) = reliability.start_limit_burst {
        unit_limits.push_str(&format!("StartLimitBurst={burst}\n"));
    }
    let service_type = if reliability.notify_ready {
        "notify"
    } else {
        "simple"
    };
    let notify_access = if reliability.notify_ready || reliability.watchdog_sec.is_some() {
        "NotifyAccess=main\n"
    } else {
        ""
    };
    let mut directory_directives = String::new();
    if let Some(state_directory) = &reliability.state_directory {
        directory_directives.push_str(&format!("StateDirectory={state_directory}\n"));
    }
    if let Some(runtime_directory) = &reliability.runtime_directory {
        directory_directives.push_str(&format!("RuntimeDirectory={runtime_directory}\n"));
    }
    let watchdog_directive = reliability
        .watchdog_sec
        .map(|seconds| format!("WatchdogSec={seconds}s\n"))
        .unwrap_or_default();
    Ok(format!(
        "# Generated for review. Save as {label}.service and inspect before enabling.\n\
[Unit]\n\
Description={description}\n\
{unit_limits}\
\n\
[Service]\n\
Type={service_type}\n\
{notify_access}\
WorkingDirectory={working_directory}\n\
ExecStart={command}\n\
{directory_directives}\
Restart=on-failure\n\
RestartSec=5s\n\
{watchdog_directive}\
KillMode=control-group\n\
StandardOutput=journal\n\
StandardError=journal\n\
{hardening}\
\n\
[Install]\n\
WantedBy=default.target\n"
    ))
}

/// One `OnCalendar=` value. `None` selects every value of that component.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CalendarSpec {
    weekdays: Option<Vec<u32>>,
    days: Option<Vec<u32>>,
    months: Option<Vec<u32>>,
    hours: Option<Vec<u32>>,
    minutes: Option<Vec<u32>>,
}

const WEEKDAY_NAMES: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

impl CalendarSpec {
    fn render(&self) -> String {
        let mut text = String::new();
        if let Some(weekdays) = &self.weekdays {
            let names = weekdays
                .iter()
                .map(|day| WEEKDAY_NAMES[*day as usize])
                .collect::<Vec<_>>();
            text.push_str(&names.join(","));
            text.push(' ');
        }
        text.push_str(&format!(
            "*-{}-{} {}:{}:00",
            calendar_component(&self.months),
            calendar_component(&self.days),
            calendar_component(&self.hours),
            calendar_component(&self.minutes),
        ));
        text
    }
}

fn calendar_component(values: &Option<Vec<u32>>) -> String {
    match values {
        None => "*".into(),
        Some(values) => values
            .iter()
            .map(|value| format!("{value:02}"))
            .collect::<Vec<_>>()
            .join(","),
    }
}

/// Expand a validated five-field cron expression into systemd calendar specs.
///
/// Cron ANDs day-of-month and weekday when either field is a bare or stepped
/// `*`, and ORs them otherwise. Two specs express the OR case, because systemd
/// fires on the union of its `OnCalendar=` values.
fn calendar_specs(expression: &str) -> Result<Vec<CalendarSpec>> {
    crate::schedule::CronSchedule::parse(expression)
        .context("service generation needs a valid cron expression")?;
    let fields = expression.split_ascii_whitespace().collect::<Vec<_>>();
    let [minute, hour, day_of_month, month, day_of_week] = fields.as_slice() else {
        bail!("cron expression must contain exactly five fields");
    };
    let (minutes, _) = cron_values(minute, 0, 59, false)?;
    let (hours, _) = cron_values(hour, 0, 23, false)?;
    let (days, days_wildcard) = cron_values(day_of_month, 1, 31, false)?;
    let (months, _) = cron_values(month, 1, 12, false)?;
    let (weekdays, weekdays_wildcard) = cron_values(day_of_week, 0, 7, true)?;

    let minutes = keep_unless_full(minutes, 0, 59);
    let hours = keep_unless_full(hours, 0, 23);
    let months = keep_unless_full(months, 1, 12);
    let days = keep_unless_full(days, 1, 31);
    let weekdays = keep_unless_full(weekdays, 0, 6);
    let spec = |weekdays: Option<Vec<u32>>, days: Option<Vec<u32>>| CalendarSpec {
        weekdays,
        days,
        months: months.clone(),
        hours: hours.clone(),
        minutes: minutes.clone(),
    };
    if days_wildcard || weekdays_wildcard {
        Ok(vec![spec(weekdays, days)])
    } else {
        Ok(vec![spec(None, days), spec(weekdays, None)])
    }
}

fn keep_unless_full(bits: u64, min: u32, max: u32) -> Option<Vec<u32>> {
    let values = (min..=max)
        .filter(|value| bits & (1u64 << value) != 0)
        .collect::<Vec<_>>();
    (values.len() != (max - min + 1) as usize).then_some(values)
}

/// Mirrors the field grammar of `schedule::CronSchedule`, returning the
/// selected values as a bit set plus whether the field begins with `*`.
/// Weekday 7 is folded into Sunday (bit 0).
fn cron_values(raw: &str, min: u32, max: u32, sunday_alias: bool) -> Result<(u64, bool)> {
    let wildcard = raw.starts_with('*');
    let mut values = 0u64;
    for item in raw.split(',') {
        let mut parts = item.split('/');
        let base = parts.next().unwrap_or_default();
        let step = match parts.next() {
            Some(step) => step.parse::<u32>().context("cron step")?,
            None => 1,
        };
        let (start, end) = if base == "*" {
            (min, max)
        } else if let Some((from, to)) = base.split_once('-') {
            (from.parse::<u32>()?, to.parse::<u32>()?)
        } else {
            let value = base.parse::<u32>()?;
            (value, if item.contains('/') { max } else { value })
        };
        let mut value = start;
        while value <= end {
            let selected = if sunday_alias && value == 7 { 0 } else { value };
            values |= 1u64 << selected;
            value = match value.checked_add(step) {
                Some(next) => next,
                None => break,
            };
        }
    }
    Ok((values, wildcard))
}

fn render_systemd_timer(
    label: &str,
    working_directory: &Path,
    argv: &[String],
    calendar: &[CalendarSpec],
    persistent: bool,
    hardening: &str,
    reliability: &ValidatedReliability,
) -> Result<String> {
    let description = unit_value(&format!("Execute workflow {label}"))?;
    let working_directory =
        working_directory_value(&utf8_path(working_directory, "working directory")?)?;
    let command = argv
        .iter()
        .map(|argument| exec_argument(argument))
        .collect::<Result<Vec<_>>>()?
        .join(" ");
    let mut directory_directives = String::new();
    if let Some(state_directory) = &reliability.state_directory {
        directory_directives.push_str(&format!("StateDirectory={state_directory}\n"));
    }
    if let Some(runtime_directory) = &reliability.runtime_directory {
        directory_directives.push_str(&format!("RuntimeDirectory={runtime_directory}\n"));
    }
    let mut timer = format!(
        "# ---- timer unit: save as {label}.timer. Generated for review; nothing is installed.\n\
[Unit]\n\
Description={description}\n\
\n\
[Timer]\n"
    );
    for spec in calendar {
        timer.push_str(&format!("OnCalendar={}\n", spec.render()));
    }
    timer.push_str(&format!(
        "Persistent={}\n\
Unit={label}.service\n\
\n\
[Install]\n\
WantedBy=timers.target\n",
        if persistent { "true" } else { "false" }
    ));
    Ok(format!(
        "{timer}\n# ---- service unit: save as {label}.service\n\
[Unit]\n\
Description={description}\n\
\n\
[Service]\n\
Type=oneshot\n\
WorkingDirectory={working_directory}\n\
ExecStart={command}\n\
{directory_directives}\
StandardOutput=journal\n\
StandardError=journal\n\
{hardening}"
    ))
}

fn render_launchd(
    label: &str,
    working_directory: &Path,
    argv: &[String],
    home_override: Option<&Path>,
) -> Result<String> {
    let home = home_override
        .map(Path::to_path_buf)
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
        .ok_or_else(|| anyhow!("HOME is required to choose launchd log paths"))?;
    let log_directory = home.join("Library").join("Logs");
    let stdout_path = log_directory.join(format!("{label}.stdout.log"));
    let stderr_path = log_directory.join(format!("{label}.stderr.log"));
    let mut args_xml = String::new();
    for argument in argv {
        args_xml.push_str("\n        <string>");
        args_xml.push_str(&xml_text(argument));
        args_xml.push_str("</string>");
    }
    let working_directory = xml_text(&utf8_path(working_directory, "working directory")?);
    let stdout_path = xml_text(&utf8_path(&stdout_path, "launchd stdout log")?);
    let stderr_path = xml_text(&utf8_path(&stderr_path, "launchd stderr log")?);
    Ok(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
<!-- Generated for review only. Save as {label}.plist; this does not load the job. -->\n\
<plist version=\"1.0\">\n\
<dict>\n\
    <key>Label</key>\n\
    <string>{label}</string>\n\
    <key>ProgramArguments</key>\n\
    <array>{args_xml}\n\
    </array>\n\
    <key>WorkingDirectory</key>\n\
    <string>{working_directory}</string>\n\
    <key>RunAtLoad</key>\n\
    <true/>\n\
    <key>KeepAlive</key>\n\
    <dict>\n\
        <key>SuccessfulExit</key>\n\
        <false/>\n\
    </dict>\n\
    <key>StandardOutPath</key>\n\
    <string>{stdout_path}</string>\n\
    <key>StandardErrorPath</key>\n\
    <string>{stderr_path}</string>\n\
</dict>\n\
</plist>\n"
    ))
}

fn unit_value(value: &str) -> Result<String> {
    validate_arguments(&[value.to_owned()])?;
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '%' => escaped.push_str("%%"),
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            _ => escaped.push(character),
        }
    }
    Ok(format!("\"{escaped}\""))
}

fn exec_argument(argument: &str) -> Result<String> {
    validate_arguments(&[argument.to_owned()])?;
    let mut escaped = String::with_capacity(argument.len());
    for character in argument.chars() {
        match character {
            '%' => escaped.push_str("%%"),
            '$' => escaped.push_str("$$"),
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            _ => escaped.push(character),
        }
    }
    Ok(format!("\"{escaped}\""))
}

fn xml_text(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// First line of every file the install-side generators write. `is_generated`
/// keys on it, so uninstall can refuse to remove a file Execute did not create
/// and install can refuse to overwrite a foreign one.
pub const GENERATED_MARKER: &str = "# Generated by Execute. Do not edit by hand.";

/// Longest unit file name accepted, suffix included.
const MAX_UNIT_FILE_NAME: usize = 255;

/// True only when the first line of `contents` is exactly [`GENERATED_MARKER`].
pub fn is_generated(contents: &str) -> bool {
    contents.lines().next() == Some(GENERATED_MARKER)
}

/// One unit file: its name (for example `nightly-backup.timer`) and its text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnitFile {
    pub file_name: String,
    pub contents: String,
}

/// A trigger unit (`.timer` or `.path`) and the oneshot `.service` it starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnitPair {
    pub trigger: UnitFile,
    pub service: UnitFile,
}

/// What the service of a pair runs: `execute run <program>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunUnitSpec {
    /// Unit name without a suffix, such as `nightly-backup`.
    pub name: String,
    pub description: String,
    /// Absolute path of the `execute` binary.
    pub executable: String,
    /// Absolute path of the `.program` file.
    pub program: String,
}

/// When a timer activates its service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimerTrigger {
    /// `OnCalendar=`. The expression is only checked for newlines, control
    /// characters, NUL, `%`, `\` and `"`; `systemd-analyze calendar` is the
    /// real validator.
    Calendar(String),
    /// `OnBootSec=` and `OnUnitActiveSec=`, rendered in whole seconds or nanoseconds.
    Monotonic {
        on_boot_sec: Duration,
        on_unit_active_sec: Duration,
    },
}

/// What a path pair watches; the service runs when the condition holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathCondition {
    /// `PathExists=`
    Exists(String),
    /// `PathChanged=`
    Changed(String),
    /// `PathModified=`
    Modified(String),
}

/// Render a `.timer` and the `.service` it starts. Pure: writes nothing.
pub fn render_timer_pair(run: &RunUnitSpec, trigger: &TimerTrigger) -> Result<UnitPair> {
    validate_unit_name(&run.name)?;
    let description = description_value(&run.description)?;
    let trigger_lines = match trigger {
        TimerTrigger::Calendar(expression) => {
            format!("OnCalendar={}\n", calendar_value(expression)?)
        }
        TimerTrigger::Monotonic {
            on_boot_sec,
            on_unit_active_sec,
        } => format!(
            "OnBootSec={}\nOnUnitActiveSec={}\n",
            duration_value(*on_boot_sec, "OnBootSec")?,
            duration_value(*on_unit_active_sec, "OnUnitActiveSec")?,
        ),
    };
    let name = &run.name;
    let timer = format!(
        "{GENERATED_MARKER}\n\
[Unit]\n\
Description={description}\n\
\n\
[Timer]\n\
{trigger_lines}\
Unit={name}.service\n\
\n\
[Install]\n\
WantedBy=timers.target\n"
    );
    Ok(UnitPair {
        trigger: UnitFile {
            file_name: format!("{name}.timer"),
            contents: timer,
        },
        service: service_file(run)?,
    })
}

/// Render a `.path` unit watching one absolute path, and the `.service` it
/// starts. Pure: writes nothing.
pub fn render_path_pair(run: &RunUnitSpec, condition: &PathCondition) -> Result<UnitPair> {
    validate_unit_name(&run.name)?;
    let description = description_value(&run.description)?;
    let (key, watched) = match condition {
        PathCondition::Exists(path) => ("PathExists", path),
        PathCondition::Changed(path) => ("PathChanged", path),
        PathCondition::Modified(path) => ("PathModified", path),
    };
    let watched = unit_path_value(watched, "watched path")?;
    let name = &run.name;
    let path_unit = format!(
        "{GENERATED_MARKER}\n\
[Unit]\n\
Description={description}\n\
\n\
[Path]\n\
{key}={watched}\n\
Unit={name}.service\n\
\n\
[Install]\n\
WantedBy=paths.target\n"
    );
    Ok(UnitPair {
        trigger: UnitFile {
            file_name: format!("{name}.path"),
            contents: path_unit,
        },
        service: service_file(run)?,
    })
}

/// Check a unit name stem against systemd's unit-name characters: ASCII
/// letters, digits, `:`, `-`, `_` and `.`. Backslash is excluded because
/// systemd reads it as an escape. Names must not start with `.` or carry a
/// unit type suffix, because Execute adds the suffix.
pub fn validate_unit_name(name: &str) -> Result<()> {
    let valid_chars = name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b':' | b'-' | b'_' | b'.'));
    if name.is_empty()
        || !valid_chars
        || name.starts_with('.')
        || name.len() + ".service".len() > MAX_UNIT_FILE_NAME
    {
        bail!(
            "unit name must use only ASCII letters, digits, ':', '-', '_' and '.', must not start with '.', and must fit in {MAX_UNIT_FILE_NAME} bytes"
        );
    }
    if [".service", ".timer", ".path"]
        .iter()
        .any(|suffix| name.ends_with(suffix))
    {
        bail!("unit name must not include a unit type suffix; Execute adds it");
    }
    Ok(())
}

/// The `.service` of a pair: a oneshot that runs `execute run <program>`.
fn service_file(run: &RunUnitSpec) -> Result<UnitFile> {
    let description = description_value(&run.description)?;
    let command = run_command(&run.executable, &run.program)?;
    let name = &run.name;
    Ok(UnitFile {
        file_name: format!("{name}.service"),
        contents: format!(
            "{GENERATED_MARKER}\n\
[Unit]\n\
Description={description}\n\
\n\
[Service]\n\
Type=oneshot\n\
ExecStart={command}\n\
StandardOutput=journal\n\
StandardError=journal\n"
        ),
    })
}

/// `ExecStart=` line: both paths must be absolute POSIX paths. Each argument
/// goes through `exec_argument`, which quotes it and doubles `%` and `$`.
fn run_command(executable: &str, program: &str) -> Result<String> {
    if !executable.starts_with('/') {
        bail!("execute binary path must be absolute");
    }
    if !program.starts_with('/') {
        bail!("program path must be absolute");
    }
    Ok(format!(
        "{} {} {}",
        exec_argument(executable)?,
        exec_argument("run")?,
        exec_argument(program)?
    ))
}

/// Shared checks for a single-value setting (`Description=`, `OnCalendar=`,
/// `PathChanged=`). systemd does not unquote these, so a value is written
/// as-is. Newlines, control characters and NUL are refused, and so are `\`
/// (a trailing one continues the line) and `"`.
fn check_single_value(value: &str, label: &str) -> Result<()> {
    if value.is_empty() {
        bail!("{label} must not be empty");
    }
    if value
        .bytes()
        .any(|byte| byte == 0 || byte.is_ascii_control())
    {
        bail!("{label} cannot contain newlines, tabs, control characters or NUL");
    }
    if value.contains(['\\', '"']) {
        bail!("{label} cannot contain a backslash or double quote");
    }
    Ok(())
}

fn description_value(description: &str) -> Result<String> {
    check_single_value(description, "description")?;
    Ok(description.replace('%', "%%"))
}

fn calendar_value(expression: &str) -> Result<String> {
    check_single_value(expression, "calendar expression")?;
    if expression.contains('%') {
        bail!("calendar expression cannot contain '%'");
    }
    Ok(expression.to_owned())
}

fn unit_path_value(path: &str, label: &str) -> Result<String> {
    if !path.starts_with('/') {
        bail!("{label} must be an absolute path");
    }
    check_single_value(path, label)?;
    Ok(path.replace('%', "%%"))
}

fn duration_value(duration: Duration, label: &str) -> Result<String> {
    if duration.is_zero() {
        bail!("{label} must be greater than zero");
    }
    if duration.subsec_nanos() == 0 {
        Ok(format!("{}s", duration.as_secs()))
    } else {
        Ok(format!("{}ns", duration.as_nanos()))
    }
}

/// What a unit path holds right now, as far as install and uninstall care.
enum OnDisk {
    Absent,
    /// A regular file whose text begins with [`GENERATED_MARKER`].
    Generated(String),
    /// Anything else; the reason completes "<name> <reason>; refusing to ...".
    Foreign(&'static str),
}

/// Look at `path` without following a symbolic link.
fn inspect(path: &Path) -> Result<OnDisk> {
    inspect_with(path, is_generated)
}

/// [`inspect`] with the marker test supplied: unit files use [`is_generated`],
/// hook shims use [`is_generated_hook`].
fn inspect_with(path: &Path, is_marked: fn(&str) -> bool) -> Result<OnDisk> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(OnDisk::Absent);
        }
        Err(error) => {
            return Err(error).with_context(|| format!("inspecting {}", path.display()));
        }
    };
    if metadata.file_type().is_symlink() {
        return Ok(OnDisk::Foreign("is a symbolic link"));
    }
    if !metadata.is_file() {
        return Ok(OnDisk::Foreign("is not a regular file"));
    }
    let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    match String::from_utf8(bytes) {
        Ok(text) if is_marked(&text) => Ok(OnDisk::Generated(text)),
        _ => Ok(OnDisk::Foreign("was not generated by Execute")),
    }
}

/// Refuse anything but `<stem>.service|.timer|.path` with a valid stem, so a
/// name cannot leave the unit directory or start with an option dash.
fn check_unit_file_name(file_name: &str) -> Result<()> {
    if file_name.contains(['/', '\\', '\0']) {
        bail!("unit file name {file_name:?} must not contain path separators");
    }
    let stem = UNIT_SUFFIXES
        .iter()
        .find_map(|suffix| file_name.strip_suffix(suffix))
        .ok_or_else(|| {
            anyhow!("unit file name {file_name:?} must end in .service, .timer or .path")
        })?;
    if stem.starts_with('-') {
        bail!("unit file name {file_name:?} must not start with '-'");
    }
    validate_unit_name(stem)
}

const UNIT_SUFFIXES: [&str; 3] = [".service", ".timer", ".path"];

/// What `plan_install` decided for one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallAction {
    /// Absent now; will be written.
    Create,
    /// Present and byte-identical; left alone.
    Unchanged,
    /// Present, generated by Execute, different contents; rewritten.
    Replace,
    /// Present and not generated by Execute, or not a regular file, or a link.
    /// Nothing is written; the message says why.
    Refuse(String),
}

/// One file of an install plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedFile {
    pub file_name: String,
    pub contents: String,
    pub action: InstallAction,
}

/// What installing unit files would do. Pure data: a caller can print it
/// before calling [`apply_install`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallPlan {
    pub unit_dir: PathBuf,
    pub files: Vec<PlannedFile>,
}

impl InstallPlan {
    /// True when at least one file is refused; [`apply_install`] then writes nothing.
    pub fn has_refusal(&self) -> bool {
        self.files
            .iter()
            .any(|file| matches!(file.action, InstallAction::Refuse(_)))
    }
}

/// Result of [`apply_install`]. A write failure is an `Ok` value here, not an
/// error, so callers must match on it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub enum InstallOutcome {
    Installed {
        /// Files this call wrote.
        changed: Vec<String>,
        /// Files already identical on disk.
        unchanged: Vec<String>,
        /// Commands to run next, as argument vectors. Not run by this module.
        /// Always `systemctl --user daemon-reload` first, then `enable --now`
        /// for each `.timer` or `.path` file.
        commands: Vec<Vec<String>>,
    },
    /// A write failed. Files this call had written were put back to their
    /// previous contents, or removed when they did not exist before.
    RolledBack {
        failed_file: String,
        error: String,
        /// Files restored to the contents they had before this call.
        restored: Vec<String>,
        /// Files this call created, now removed.
        removed: Vec<String>,
        /// Files that could not be put back. They hold the new contents and
        /// need hand repair. Empty when the rollback worked.
        rollback_errors: Vec<String>,
    },
}

impl InstallOutcome {
    pub fn is_installed(&self) -> bool {
        matches!(self, Self::Installed { .. })
    }
}

/// Decide, for each generated unit file, whether to create, leave, replace or
/// refuse it. Writes nothing. `files` must come from a render function, so
/// every content begins with [`GENERATED_MARKER`].
pub fn plan_install(unit_dir: &Path, files: &[UnitFile]) -> Result<InstallPlan> {
    let mut seen = BTreeSet::new();
    let mut planned = Vec::with_capacity(files.len());
    for file in files {
        check_unit_file_name(&file.file_name)?;
        if !seen.insert(file.file_name.as_str()) {
            bail!("unit file {} is listed twice", file.file_name);
        }
        if !is_generated(&file.contents) {
            bail!(
                "unit file {} does not begin with the Execute marker",
                file.file_name
            );
        }
        let action = match inspect(&unit_dir.join(&file.file_name))? {
            OnDisk::Absent => InstallAction::Create,
            OnDisk::Generated(existing) if existing == file.contents => InstallAction::Unchanged,
            OnDisk::Generated(_) => InstallAction::Replace,
            OnDisk::Foreign(reason) => {
                InstallAction::Refuse(refusal(&file.file_name, reason, "overwrite"))
            }
        };
        planned.push(PlannedFile {
            file_name: file.file_name.clone(),
            contents: file.contents.clone(),
            action,
        });
    }
    Ok(InstallPlan {
        unit_dir: unit_dir.to_path_buf(),
        files: planned,
    })
}

fn refusal(file_name: &str, reason: &str, verb: &str) -> String {
    format!("{file_name} {reason}; refusing to {verb} it")
}

/// Write the plan. Refuses to run if the plan holds a refusal. The disk is
/// inspected again before the first write, so a file that turned foreign after
/// planning also stops the install with nothing written.
///
/// Each file goes to a temporary sibling, is flushed, then replaces the target
/// through the crate's atomic publish helper. If a write fails, files this call
/// already wrote are put back (see [`InstallOutcome::RolledBack`]).
pub fn apply_install(unit_dir: &Path, plan: &InstallPlan) -> Result<InstallOutcome> {
    apply_install_with(unit_dir, plan, &mut write_unit_file)
}

/// [`apply_install`] with the per-file writer injected, so tests can fail the
/// second write.
/// Writes one unit file: the real atomic writer, or a test double.
type UnitWriter<'a> = dyn FnMut(&Path, &[u8]) -> std::result::Result<(), UnitWriteError> + 'a;

fn apply_install_with(
    unit_dir: &Path,
    plan: &InstallPlan,
    write: &mut UnitWriter<'_>,
) -> Result<InstallOutcome> {
    if plan.unit_dir != unit_dir {
        bail!(
            "the plan was made for {} but install was asked to write to {}",
            plan.unit_dir.display(),
            unit_dir.display()
        );
    }
    if plan.has_refusal() {
        let reasons: Vec<&str> = plan
            .files
            .iter()
            .filter_map(|file| match &file.action {
                InstallAction::Refuse(reason) => Some(reason.as_str()),
                _ => None,
            })
            .collect();
        bail!("install refused, nothing written: {}", reasons.join("; "));
    }

    // Inspect again: the plan is data and the disk may have moved on since.
    let mut unchanged = Vec::new();
    let mut pending: Vec<(&PlannedFile, PathBuf, Option<String>)> = Vec::new();
    let mut refusals = Vec::new();
    for file in &plan.files {
        check_unit_file_name(&file.file_name)?;
        if !is_generated(&file.contents) {
            bail!(
                "unit file {} does not begin with the Execute marker",
                file.file_name
            );
        }
        let path = unit_dir.join(&file.file_name);
        match inspect(&path)? {
            OnDisk::Absent => pending.push((file, path, None)),
            OnDisk::Generated(existing) if existing == file.contents => {
                unchanged.push(file.file_name.clone());
            }
            OnDisk::Generated(existing) => pending.push((file, path, Some(existing))),
            OnDisk::Foreign(reason) => {
                refusals.push(refusal(&file.file_name, reason, "overwrite"));
            }
        }
    }
    if !refusals.is_empty() {
        bail!("install refused, nothing written: {}", refusals.join("; "));
    }

    if !pending.is_empty() {
        fs::create_dir_all(unit_dir).with_context(|| format!("creating {}", unit_dir.display()))?;
    }
    // Indices into `pending` for every file this call has put on disk.
    let mut written: Vec<usize> = Vec::new();
    for (index, (file, path, _)) in pending.iter().enumerate() {
        match write(path, file.contents.as_bytes()) {
            Ok(()) => written.push(index),
            Err(error) => {
                if error.published {
                    // The rename happened; the target holds the new bytes.
                    written.push(index);
                }
                let mut restored = Vec::new();
                let mut removed = Vec::new();
                let mut rollback_errors = Vec::new();
                for done in written.iter().rev() {
                    let (done_file, done_path, previous) = &pending[*done];
                    let name = done_file.file_name.clone();
                    match previous {
                        Some(text) => match write_unit_file(done_path, text.as_bytes()) {
                            Ok(()) => restored.push(name),
                            Err(restore) => {
                                rollback_errors.push(format!("{name}: {}", restore.error))
                            }
                        },
                        None => match fs::remove_file(done_path) {
                            Ok(()) => removed.push(name),
                            Err(remove) => rollback_errors.push(format!("{name}: {remove}")),
                        },
                    }
                }
                return Ok(InstallOutcome::RolledBack {
                    failed_file: file.file_name.clone(),
                    error: error.error.to_string(),
                    restored,
                    removed,
                    rollback_errors,
                });
            }
        }
    }

    let changed = pending
        .iter()
        .map(|(file, _, _)| file.file_name.clone())
        .collect();
    let mut commands = vec![argv(&["systemctl", "--user", "daemon-reload"])];
    for file in &plan.files {
        if file.file_name.ends_with(".timer") || file.file_name.ends_with(".path") {
            commands.push(argv(&[
                "systemctl",
                "--user",
                "enable",
                "--now",
                file.file_name.as_str(),
            ]));
        }
    }
    Ok(InstallOutcome::Installed {
        changed,
        unchanged,
        commands,
    })
}

fn argv(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|part| (*part).to_owned()).collect()
}

/// A failed atomic write. `published` is true when the rename succeeded and
/// only the durability flush failed, so the target already holds the new bytes.
#[derive(Debug)]
struct UnitWriteError {
    published: bool,
    error: anyhow::Error,
}

static UNIT_WRITE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Write `contents` to `path` atomically: a new temporary sibling, mode 0644 on
/// Unix, flushed, then renamed over the target through the crate's publish
/// helper. The temporary is removed on any failure that did not publish.
fn write_unit_file(path: &Path, contents: &[u8]) -> std::result::Result<(), UnitWriteError> {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| UnitWriteError {
            published: false,
            error: anyhow!("unit path {} must name a file", path.display()),
        })?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let sequence = UNIT_WRITE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let temporary = parent.join(format!(
        ".{file_name}.{}.{sequence}.tmp",
        std::process::id()
    ));
    let mut file = match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
    {
        Ok(file) => file,
        Err(error) => {
            return Err(UnitWriteError {
                published: false,
                error: anyhow::Error::new(error)
                    .context(format!("creating {}", temporary.display())),
            });
        }
    };
    let staged = (|| -> Result<()> {
        file.write_all(contents)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o644))?;
        }
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(error) = staged {
        let _ = fs::remove_file(&temporary);
        return Err(UnitWriteError {
            published: false,
            error: error.context(format!("writing {}", temporary.display())),
        });
    }
    match crate::platform::replace_file(&temporary, path) {
        Ok(()) => Ok(()),
        Err(error) => {
            let published = error.published;
            if !published {
                let _ = fs::remove_file(&temporary);
            }
            Err(UnitWriteError {
                published,
                error: anyhow::Error::new(error).context(format!("publishing {}", path.display())),
            })
        }
    }
}

/// What `plan_uninstall` decided for one name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UninstallAction {
    /// Generated by Execute; will be removed.
    Remove,
    /// Not there; reported as already absent.
    Absent,
    /// Foreign, a link, or not a regular file. Nothing is removed.
    Refuse(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UninstallEntry {
    pub file_name: String,
    pub action: UninstallAction,
}

/// What uninstalling named unit files would do. Pure data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UninstallPlan {
    pub unit_dir: PathBuf,
    pub entries: Vec<UninstallEntry>,
}

impl UninstallPlan {
    /// True when at least one name is refused; [`apply_uninstall`] then removes nothing.
    pub fn has_refusal(&self) -> bool {
        self.entries
            .iter()
            .any(|entry| matches!(entry.action, UninstallAction::Refuse(_)))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UninstallOutcome {
    pub removed: Vec<String>,
    pub absent: Vec<String>,
}

/// Decide what removing each named file would do. Only files that carry the
/// Execute marker and are regular files are removable; links and directories
/// are refused. Writes nothing.
pub fn plan_uninstall(unit_dir: &Path, names: &[&str]) -> Result<UninstallPlan> {
    let mut seen = BTreeSet::new();
    let mut entries = Vec::with_capacity(names.len());
    for name in names {
        check_unit_file_name(name)?;
        if !seen.insert(*name) {
            bail!("unit file {name} is named twice");
        }
        let action = match inspect(&unit_dir.join(name))? {
            OnDisk::Absent => UninstallAction::Absent,
            OnDisk::Generated(_) => UninstallAction::Remove,
            OnDisk::Foreign(reason) => UninstallAction::Refuse(refusal(name, reason, "remove")),
        };
        entries.push(UninstallEntry {
            file_name: (*name).to_owned(),
            action,
        });
    }
    Ok(UninstallPlan {
        unit_dir: unit_dir.to_path_buf(),
        entries,
    })
}

/// Remove the planned files. Refuses to run if the plan holds a refusal, and
/// inspects every file again before removing any, so a file that turned
/// foreign after planning stops the uninstall with nothing removed.
pub fn apply_uninstall(unit_dir: &Path, plan: &UninstallPlan) -> Result<UninstallOutcome> {
    if plan.unit_dir != unit_dir {
        bail!(
            "the plan was made for {} but uninstall was asked to act on {}",
            plan.unit_dir.display(),
            unit_dir.display()
        );
    }
    if plan.has_refusal() {
        let reasons: Vec<&str> = plan
            .entries
            .iter()
            .filter_map(|entry| match &entry.action {
                UninstallAction::Refuse(reason) => Some(reason.as_str()),
                _ => None,
            })
            .collect();
        bail!("uninstall refused, nothing removed: {}", reasons.join("; "));
    }

    let mut absent = Vec::new();
    let mut doomed = Vec::new();
    let mut refusals = Vec::new();
    for entry in &plan.entries {
        check_unit_file_name(&entry.file_name)?;
        match inspect(&unit_dir.join(&entry.file_name))? {
            OnDisk::Absent => absent.push(entry.file_name.clone()),
            OnDisk::Generated(_) => doomed.push(entry.file_name.clone()),
            OnDisk::Foreign(reason) => {
                refusals.push(refusal(&entry.file_name, reason, "remove"));
            }
        }
    }
    if !refusals.is_empty() {
        bail!(
            "uninstall refused, nothing removed: {}",
            refusals.join("; ")
        );
    }

    let mut removed = Vec::new();
    for name in doomed {
        if let Err(error) = fs::remove_file(unit_dir.join(&name)) {
            bail!(
                "removing {name} failed after removing [{}]: {error}",
                removed.join(", ")
            );
        }
        removed.push(name);
    }
    Ok(UninstallOutcome { removed, absent })
}

/// The systemd user unit directory from environment values the caller read.
/// `XDG_CONFIG_HOME` wins when set; otherwise `HOME/.config`. Then
/// `systemd/user` is appended. An empty or relative value is refused, and so
/// is a missing one with no fallback.
pub fn user_unit_directory(xdg_config_home: Option<&str>, home: Option<&str>) -> Result<PathBuf> {
    let base = match xdg_config_home {
        Some(value) => absolute_base("XDG_CONFIG_HOME", value)?,
        None => {
            let home = home.ok_or_else(|| {
                anyhow!("neither XDG_CONFIG_HOME nor HOME is set; cannot find the systemd user unit directory")
            })?;
            absolute_base("HOME", home)?.join(".config")
        }
    };
    Ok(base.join("systemd").join("user"))
}

fn absolute_base(label: &str, value: &str) -> Result<PathBuf> {
    if value.is_empty() {
        bail!("{label} is set but empty");
    }
    if !value.starts_with('/') {
        bail!("{label} must be an absolute path");
    }
    Ok(PathBuf::from(value))
}

/// First line of an Omarchy hook shim. `omarchy-hook` executes the file, so the
/// shebang must come first and the marker follows on line two.
pub const HOOK_SHEBANG: &str = "#!/bin/sh";

/// True only when the first two lines are [`HOOK_SHEBANG`] and [`GENERATED_MARKER`].
fn is_generated_hook(contents: &str) -> bool {
    let mut lines = contents.lines();
    lines.next() == Some(HOOK_SHEBANG) && lines.next() == Some(GENERATED_MARKER)
}

/// The Omarchy `theme-set.d` hook directory under the Omarchy config root.
pub fn omarchy_theme_set_directory(omarchy_config: &Path) -> PathBuf {
    omarchy_config.join("hooks").join("theme-set.d")
}

/// A hook shim name: ASCII letters, digits, `-` and `_` only. No dot, so the
/// name cannot carry a suffix that a run-parts style runner would skip.
fn check_hook_file_name(file_name: &str) -> Result<()> {
    let valid = !file_name.is_empty()
        && file_name.len() <= MAX_UNIT_FILE_NAME
        && file_name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
    if !valid {
        bail!("hook file name {file_name:?} must use only ASCII letters, digits, '-' and '_'");
    }
    Ok(())
}

/// Single-quote one argument for a POSIX shell. An embedded quote is closed,
/// escaped and reopened. Control characters are refused.
fn sh_quote(value: &str, label: &str) -> Result<String> {
    if value
        .bytes()
        .any(|byte| byte == 0 || byte.is_ascii_control())
    {
        bail!("{label} cannot contain newlines, tabs, control characters or NUL");
    }
    Ok(format!("'{}'", value.replace('\'', "'\\''")))
}

/// What a theme-set shim runs: `execute run <program> --confirm <fingerprint>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookRunSpec {
    /// Shim file name inside the hook directory, such as `execute-theme`.
    pub name: String,
    /// Absolute path of the `execute` binary.
    pub executable: String,
    /// Absolute path of the `.program` file.
    pub program: String,
    /// Fingerprint of the reviewed plan. `run --confirm` refuses on mismatch.
    pub fingerprint: String,
}

/// Render the shim for the theme-set hook. Its `exec` hands the program's exit
/// status to `omarchy-hook`, which prints a failure and runs the remaining hooks.
/// Pure: writes nothing.
pub fn render_theme_set_hook(spec: &HookRunSpec) -> Result<UnitFile> {
    render_hook_shim(
        spec,
        "# Runs one reviewed program on the Omarchy theme-set event. exec passes the\n\
# exit status back to omarchy-hook, which prints a failure and continues.\n",
    )
}

/// Render the shim for a NetworkManager dispatcher script. NetworkManager runs
/// every executable in `dispatcher.d` on each network event. The interface and
/// action arguments are not passed on: the program runs with its own inputs.
/// Pure: writes nothing.
pub fn render_network_dispatcher(spec: &HookRunSpec) -> Result<UnitFile> {
    render_hook_shim(
        spec,
        "# Runs one reviewed program on each NetworkManager dispatcher event. The\n\
# interface and action arguments are not passed to the program. exec passes its\n\
# exit status back to NetworkManager.\n",
    )
}

/// The NetworkManager dispatcher directory under the NetworkManager config root,
/// normally `/etc/NetworkManager`.
pub fn networkmanager_dispatcher_directory(networkmanager_config: &Path) -> PathBuf {
    networkmanager_config.join("dispatcher.d")
}

/// Shared shim renderer: validates every value, then emits the shebang, the
/// marker, the caller's comment lines and one `exec` line.
fn render_hook_shim(spec: &HookRunSpec, comment: &str) -> Result<UnitFile> {
    check_hook_file_name(&spec.name)?;
    if !spec.executable.starts_with('/') {
        bail!("execute binary path must be absolute");
    }
    if !spec.program.starts_with('/') {
        bail!("program path must be absolute");
    }
    let fingerprint_ok = !spec.fingerprint.is_empty()
        && spec
            .fingerprint
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b':' | b'-' | b'_'));
    if !fingerprint_ok {
        bail!("fingerprint must be non-empty and use only ASCII letters, digits, ':', '-' and '_'");
    }
    let executable = sh_quote(&spec.executable, "execute binary path")?;
    let program = sh_quote(&spec.program, "program path")?;
    let fingerprint = &spec.fingerprint;
    Ok(UnitFile {
        file_name: spec.name.clone(),
        contents: format!(
            "{HOOK_SHEBANG}\n{GENERATED_MARKER}\n{comment}\
exec {executable} run {program} --confirm {fingerprint}\n"
        ),
    })
}

/// Decide whether a hook shim is absent, unchanged, to be replaced, or refused.
/// Writes nothing. A file Execute did not write as a shim is refused.
pub fn plan_hook_install(hook_dir: &Path, hook: &UnitFile) -> Result<InstallPlan> {
    check_hook_file_name(&hook.file_name)?;
    if !is_generated_hook(&hook.contents) {
        bail!(
            "hook file {} does not begin with the shebang and Execute marker",
            hook.file_name
        );
    }
    let action = match inspect_with(&hook_dir.join(&hook.file_name), is_generated_hook)? {
        OnDisk::Absent => InstallAction::Create,
        OnDisk::Generated(existing) if existing == hook.contents => InstallAction::Unchanged,
        OnDisk::Generated(_) => InstallAction::Replace,
        OnDisk::Foreign(reason) => {
            InstallAction::Refuse(refusal(&hook.file_name, reason, "overwrite"))
        }
    };
    Ok(InstallPlan {
        unit_dir: hook_dir.to_path_buf(),
        files: vec![PlannedFile {
            file_name: hook.file_name.clone(),
            contents: hook.contents.clone(),
            action,
        }],
    })
}

/// Write a planned hook shim with mode 0755 on Unix. Refuses a plan with a
/// refusal, and inspects the disk again first. The outcome has no commands:
/// a hook runs on its event and needs no `systemctl`.
pub fn apply_hook_install(hook_dir: &Path, plan: &InstallPlan) -> Result<InstallOutcome> {
    if plan.unit_dir != hook_dir {
        bail!(
            "the plan was made for {} but install was asked to write to {}",
            plan.unit_dir.display(),
            hook_dir.display()
        );
    }
    if plan.has_refusal() {
        bail!("install refused, nothing written: {}", plan_refusals(plan));
    }
    let [file] = plan.files.as_slice() else {
        bail!("a hook install writes exactly one file");
    };
    check_hook_file_name(&file.file_name)?;
    if !is_generated_hook(&file.contents) {
        bail!(
            "hook file {} does not begin with the shebang and Execute marker",
            file.file_name
        );
    }
    let path = hook_dir.join(&file.file_name);
    let (changed, unchanged) = match inspect_with(&path, is_generated_hook)? {
        OnDisk::Generated(existing) if existing == file.contents => {
            (Vec::new(), vec![file.file_name.clone()])
        }
        OnDisk::Absent | OnDisk::Generated(_) => {
            fs::create_dir_all(hook_dir)
                .with_context(|| format!("creating {}", hook_dir.display()))?;
            write_unit_file(&path, file.contents.as_bytes()).map_err(|error| error.error)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
                    .with_context(|| format!("making {} executable", path.display()))?;
            }
            (vec![file.file_name.clone()], Vec::new())
        }
        OnDisk::Foreign(reason) => {
            bail!(
                "install refused, nothing written: {}",
                refusal(&file.file_name, reason, "overwrite")
            );
        }
    };
    Ok(InstallOutcome::Installed {
        changed,
        unchanged,
        commands: Vec::new(),
    })
}

/// Join the refusal messages of a plan for an error.
fn plan_refusals(plan: &InstallPlan) -> String {
    plan.files
        .iter()
        .filter_map(|file| match &file.action {
            InstallAction::Refuse(reason) => Some(reason.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// Decide what removing one hook shim would do. Writes nothing. Only a file
/// carrying the shim marker is removable.
pub fn plan_hook_uninstall(hook_dir: &Path, file_name: &str) -> Result<UninstallPlan> {
    check_hook_file_name(file_name)?;
    let action = match inspect_with(&hook_dir.join(file_name), is_generated_hook)? {
        OnDisk::Absent => UninstallAction::Absent,
        OnDisk::Generated(_) => UninstallAction::Remove,
        OnDisk::Foreign(reason) => UninstallAction::Refuse(refusal(file_name, reason, "remove")),
    };
    Ok(UninstallPlan {
        unit_dir: hook_dir.to_path_buf(),
        entries: vec![UninstallEntry {
            file_name: file_name.to_owned(),
            action,
        }],
    })
}

/// Remove the planned hook shim and nothing else. Inspects the disk again, so a
/// file that turned foreign after planning is refused and kept.
pub fn apply_hook_uninstall(hook_dir: &Path, plan: &UninstallPlan) -> Result<UninstallOutcome> {
    if plan.unit_dir != hook_dir {
        bail!(
            "the plan was made for {} but uninstall was asked to act on {}",
            plan.unit_dir.display(),
            hook_dir.display()
        );
    }
    if plan.has_refusal() {
        bail!("uninstall refused, nothing removed");
    }
    let [entry] = plan.entries.as_slice() else {
        bail!("a hook uninstall removes exactly one file");
    };
    check_hook_file_name(&entry.file_name)?;
    let path = hook_dir.join(&entry.file_name);
    match inspect_with(&path, is_generated_hook)? {
        OnDisk::Absent => Ok(UninstallOutcome {
            removed: Vec::new(),
            absent: vec![entry.file_name.clone()],
        }),
        OnDisk::Generated(_) => {
            fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
            Ok(UninstallOutcome {
                removed: vec![entry.file_name.clone()],
                absent: Vec::new(),
            })
        }
        OnDisk::Foreign(reason) => bail!(
            "uninstall refused, nothing removed: {}",
            refusal(&entry.file_name, reason, "remove")
        ),
    }
}

/// SHA-256 body-integrity header emitted immediately after [`GENERATED_MARKER`]
/// in declarative hook files (`udev`, XDG autostart, `cron.d`) and in
/// `networkd-dispatcher` shims.
pub const HOOK_SHA256_PREFIX: &str = "# Execute-SHA256: ";

/// Supported OS entry-point hook kinds managed by Execute.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HookKind {
    /// Omarchy `~/.config/omarchy/hooks/theme-set.d/<name>`.
    OmarchyThemeSet,
    /// NetworkManager `/etc/NetworkManager/dispatcher.d/<name>`.
    NetworkManagerDispatcher,
    /// udev rule `/etc/udev/rules.d/<name>.rules`.
    UdevRule,
    /// XDG autostart desktop entry `~/.config/autostart/<name>.desktop`.
    XdgAutostart,
    /// `networkd-dispatcher` shim `/etc/networkd-dispatcher/<state>.d/<name>`.
    NetworkdDispatcher,
    /// `cron.d` drop-in `/etc/cron.d/<name>`.
    CronD,
}

impl HookKind {
    /// Stable identifier for display and diagnostics.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OmarchyThemeSet => "omarchy-theme-set",
            Self::NetworkManagerDispatcher => "networkmanager-dispatcher",
            Self::UdevRule => "udev-rule",
            Self::XdgAutostart => "xdg-autostart",
            Self::NetworkdDispatcher => "networkd-dispatcher",
            Self::CronD => "cron-d",
        }
    }

    /// True when the OS runner executes the file directly (mode `0755` on Unix).
    pub fn is_executable(self) -> bool {
        matches!(
            self,
            Self::OmarchyThemeSet | Self::NetworkManagerDispatcher | Self::NetworkdDispatcher
        )
    }

    /// Validate a hook stem name (ASCII letters, digits, `-` and `_`) and
    /// return the on-disk file name for this kind.
    pub fn file_name(self, name: &str) -> Result<String> {
        check_hook_file_name(name)?;
        Ok(match self {
            Self::UdevRule => format!("{name}.rules"),
            Self::XdgAutostart => format!("{name}.desktop"),
            Self::OmarchyThemeSet
            | Self::NetworkManagerDispatcher
            | Self::NetworkdDispatcher
            | Self::CronD => name.to_owned(),
        })
    }

    /// Inverse of [`Self::file_name`] for directory scanning. Returns `None`
    /// for files whose extension or stem does not match this hook kind.
    fn stem_from_file_name(self, file_name: &str) -> Option<String> {
        let stem = match self {
            Self::UdevRule => file_name.strip_suffix(".rules")?,
            Self::XdgAutostart => file_name.strip_suffix(".desktop")?,
            Self::OmarchyThemeSet
            | Self::NetworkManagerDispatcher
            | Self::NetworkdDispatcher
            | Self::CronD => file_name,
        };
        if check_hook_file_name(stem).is_ok() {
            Some(stem.to_owned())
        } else {
            None
        }
    }
}

/// Match operator allowed in a udev rule clause.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UdevMatchOp {
    /// Exact match (`==`).
    Equals,
    /// Negated match (`!=`).
    NotEquals,
}

impl UdevMatchOp {
    fn as_str(self) -> &'static str {
        match self {
            Self::Equals => "==",
            Self::NotEquals => "!=",
        }
    }
}

/// One validated match clause in a udev rule (for example `SUBSYSTEM=="usb"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UdevMatch {
    pub key: String,
    pub op: UdevMatchOp,
    pub value: String,
}

/// Specification for generating a udev rule under `<udev_config>/rules.d/<name>.rules`
/// (normally `/etc/udev/rules.d/<name>.rules`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UdevRuleSpec {
    pub run: HookRunSpec,
    /// Non-empty list of match clauses joined with `, `.
    pub matches: Vec<UdevMatch>,
}

/// Specification for generating an XDG autostart `.desktop` entry under
/// `<config_home>/autostart/<name>.desktop` (normally `~/.config/autostart/<name>.desktop`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XdgAutostartSpec {
    pub run: HookRunSpec,
    /// Human-readable Desktop Entry `Name=`.
    pub display_name: String,
    /// Optional Desktop Entry `Comment=`.
    pub comment: Option<String>,
    /// Optional `OnlyShowIn=` desktop environment list (for example `["Hyprland"]`).
    pub only_show_in: Vec<String>,
    /// Desktop Entry `Hidden=` value.
    pub hidden: bool,
}

/// Operational state directories supported by `networkd-dispatcher(8)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum NetworkdState {
    Off,
    NoCarrier,
    Dormant,
    Carrier,
    DegradedCarrier,
    Degraded,
    Routable,
    Configured,
    Configuring,
    Missing,
}

impl NetworkdState {
    /// All standard `networkd-dispatcher` state directories.
    pub const ALL: &'static [Self] = &[
        Self::Off,
        Self::NoCarrier,
        Self::Dormant,
        Self::Carrier,
        Self::DegradedCarrier,
        Self::Degraded,
        Self::Routable,
        Self::Configured,
        Self::Configuring,
        Self::Missing,
    ];

    /// Directory prefix (without `.d`) used under `/etc/networkd-dispatcher/`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::NoCarrier => "no-carrier",
            Self::Dormant => "dormant",
            Self::Carrier => "carrier",
            Self::DegradedCarrier => "degraded-carrier",
            Self::Degraded => "degraded",
            Self::Routable => "routable",
            Self::Configured => "configured",
            Self::Configuring => "configuring",
            Self::Missing => "missing",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "off" => Ok(Self::Off),
            "no-carrier" => Ok(Self::NoCarrier),
            "dormant" => Ok(Self::Dormant),
            "carrier" => Ok(Self::Carrier),
            "degraded-carrier" => Ok(Self::DegradedCarrier),
            "degraded" => Ok(Self::Degraded),
            "routable" => Ok(Self::Routable),
            "configured" => Ok(Self::Configured),
            "configuring" => Ok(Self::Configuring),
            "missing" => Ok(Self::Missing),
            _ => bail!("unsupported networkd-dispatcher state {value:?}"),
        }
    }
}

/// Specification for generating a `networkd-dispatcher` shim under
/// `<root>/<state>.d/<name>` (normally `/etc/networkd-dispatcher/<state>.d/<name>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkdDispatcherSpec {
    pub run: HookRunSpec,
    pub state: NetworkdState,
}

/// Specification for generating a `cron.d` entry under `<etc_root>/cron.d/<name>`
/// (normally `/etc/cron.d/<name>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronDSpec {
    pub run: HookRunSpec,
    /// Five-field numeric cron expression validated by [`crate::schedule::CronSchedule`].
    pub schedule: String,
    /// Unix account name under which cron executes the command.
    pub user: String,
}

/// A rendered hook paired with its kind, optional networkd state, and body SHA-256 digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookArtifact {
    pub kind: HookKind,
    /// Hook stem name (without `.rules` or `.desktop` suffix).
    pub name: String,
    /// For [`HookKind::NetworkdDispatcher`], the target state directory.
    pub state: Option<NetworkdState>,
    /// On-disk file name and complete file contents.
    pub file: UnitFile,
    /// Lowercase hex SHA-256 digest of the rendered body after the marker headers.
    pub body_sha256: String,
}

impl HookArtifact {
    /// Target drop-in directory under `root` for this artifact.
    pub fn target_dir(&self, root: &Path) -> Result<PathBuf> {
        match self.kind {
            HookKind::NetworkdDispatcher => {
                let state = self
                    .state
                    .ok_or_else(|| anyhow!("networkd-dispatcher hook artifact requires a state"))?;
                Ok(networkd_dispatcher_directory(root, state))
            }
            kind => kind_single_directory(kind, root),
        }
    }
}

/// Root directories searched by [`list_installed_hooks`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HookRoots {
    /// Omarchy config root (contains `hooks/theme-set.d/`).
    pub omarchy_config: Option<PathBuf>,
    /// NetworkManager config root (contains `dispatcher.d/`).
    pub networkmanager_config: Option<PathBuf>,
    /// udev config root (contains `rules.d/`).
    pub udev_config: Option<PathBuf>,
    /// XDG config home root (contains `autostart/`).
    pub xdg_config_home: Option<PathBuf>,
    /// `networkd-dispatcher` root (contains `<state>.d/`).
    pub networkd_dispatcher_root: Option<PathBuf>,
    /// Directory containing `cron.d/` (normally `/etc`).
    pub cron_etc_root: Option<PathBuf>,
}

/// One Execute-owned hook discovered by [`list_installed_hooks`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledHook {
    pub kind: HookKind,
    /// Hook stem name (without `.rules` or `.desktop` suffix).
    pub name: String,
    /// On-disk file name.
    pub file_name: String,
    /// Full path to the hook file.
    pub path: PathBuf,
    /// State directory when `kind` is [`HookKind::NetworkdDispatcher`].
    pub state: Option<NetworkdState>,
    /// Lowercase hex SHA-256 digest of the complete file contents on disk.
    pub sha256: String,
}

/// The udev rules directory under the udev config root, normally `/etc/udev`.
pub fn udev_rules_directory(udev_config: &Path) -> PathBuf {
    udev_config.join("rules.d")
}

/// The XDG autostart directory under the config root, normally `~/.config`.
pub fn xdg_autostart_directory(config_home: &Path) -> PathBuf {
    config_home.join("autostart")
}

/// The `networkd-dispatcher` state directory under the root, normally `/etc/networkd-dispatcher`.
pub fn networkd_dispatcher_directory(root: &Path, state: NetworkdState) -> PathBuf {
    root.join(format!("{}.d", state.as_str()))
}

/// The `cron.d` drop-in directory under the etc root, normally `/etc`.
pub fn cron_d_directory(etc_root: &Path) -> PathBuf {
    etc_root.join("cron.d")
}

fn kind_single_directory(kind: HookKind, root: &Path) -> Result<PathBuf> {
    match kind {
        HookKind::OmarchyThemeSet => Ok(omarchy_theme_set_directory(root)),
        HookKind::NetworkManagerDispatcher => Ok(networkmanager_dispatcher_directory(root)),
        HookKind::UdevRule => Ok(udev_rules_directory(root)),
        HookKind::XdgAutostart => Ok(xdg_autostart_directory(root)),
        HookKind::CronD => Ok(cron_d_directory(root)),
        HookKind::NetworkdDispatcher => {
            bail!("networkd-dispatcher directory requires an explicit state")
        }
    }
}

fn hook_sha256_hex(contents: &str) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;

    let digest = Sha256::digest(contents.as_bytes());
    let mut hex = String::with_capacity(64);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

fn validate_hook_run_spec(spec: &HookRunSpec) -> Result<()> {
    check_hook_file_name(&spec.name)?;
    if !spec.executable.starts_with('/') {
        bail!("execute binary path must be absolute");
    }
    if !spec.program.starts_with('/') {
        bail!("program path must be absolute");
    }
    if spec
        .executable
        .bytes()
        .any(|byte| byte == 0 || byte.is_ascii_control())
    {
        bail!("execute binary path cannot contain newlines, tabs, control characters or NUL");
    }
    if spec
        .program
        .bytes()
        .any(|byte| byte == 0 || byte.is_ascii_control())
    {
        bail!("program path cannot contain newlines, tabs, control characters or NUL");
    }
    let fingerprint_ok = !spec.fingerprint.is_empty()
        && spec
            .fingerprint
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b':' | b'-' | b'_'));
    if !fingerprint_ok {
        bail!("fingerprint must be non-empty and use only ASCII letters, digits, ':', '-' and '_'");
    }
    Ok(())
}

fn check_sha256_header(rest: &str) -> std::result::Result<(), &'static str> {
    let Some((header_line, body)) = rest.split_once('\n') else {
        return Err("is missing the Execute SHA-256 header");
    };
    let Some(recorded) = header_line.strip_prefix(HOOK_SHA256_PREFIX) else {
        return Err("is missing the Execute SHA-256 header");
    };
    if recorded.len() != 64
        || !recorded
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    {
        return Err("has a malformed Execute SHA-256 header");
    }
    if hook_sha256_hex(body) != recorded {
        return Err("failed Execute SHA-256 integrity check");
    }
    Ok(())
}

/// Verify Execute ownership marker (and body SHA-256 header for the four new
/// hook kinds) without touching the filesystem.
fn verify_hook_ownership(kind: HookKind, contents: &str) -> std::result::Result<(), &'static str> {
    match kind {
        HookKind::OmarchyThemeSet | HookKind::NetworkManagerDispatcher => {
            if is_generated_hook(contents) {
                Ok(())
            } else {
                Err("was not generated by Execute")
            }
        }
        HookKind::NetworkdDispatcher => {
            let Some(after_shebang) = contents
                .strip_prefix(HOOK_SHEBANG)
                .and_then(|rest| rest.strip_prefix('\n'))
            else {
                return Err("was not generated by Execute");
            };
            let Some(after_marker) = after_shebang
                .strip_prefix(GENERATED_MARKER)
                .and_then(|rest| rest.strip_prefix('\n'))
            else {
                return Err("was not generated by Execute");
            };
            check_sha256_header(after_marker)
        }
        HookKind::UdevRule | HookKind::XdgAutostart | HookKind::CronD => {
            let Some(after_marker) = contents
                .strip_prefix(GENERATED_MARKER)
                .and_then(|rest| rest.strip_prefix('\n'))
            else {
                return Err("was not generated by Execute");
            };
            check_sha256_header(after_marker)
        }
    }
}

fn inspect_hook_for_kind(path: &Path, kind: HookKind) -> Result<OnDisk> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(OnDisk::Absent);
        }
        Err(error) => {
            return Err(error).with_context(|| format!("inspecting {}", path.display()));
        }
    };
    if metadata.file_type().is_symlink() {
        return Ok(OnDisk::Foreign("is a symbolic link"));
    }
    if !metadata.is_file() {
        return Ok(OnDisk::Foreign("is not a regular file"));
    }
    let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    match String::from_utf8(bytes) {
        Ok(text) => match verify_hook_ownership(kind, &text) {
            Ok(()) => Ok(OnDisk::Generated(text)),
            Err(reason) => Ok(OnDisk::Foreign(reason)),
        },
        Err(_) => Ok(OnDisk::Foreign("was not generated by Execute")),
    }
}

const UDEV_SIMPLE_MATCH_KEYS: &[&str] = &[
    "ACTION",
    "DEVPATH",
    "KERNEL",
    "KERNELS",
    "SUBSYSTEM",
    "SUBSYSTEMS",
    "DRIVER",
    "DRIVERS",
    "RESULT",
    "TAG",
    "TAGS",
    "TEST",
];

const UDEV_PARAM_MATCH_KEYS: &[&str] = &["ATTR", "ATTRS", "ENV", "CONST", "SYSCTL", "TEST"];

fn validate_udev_match_key(key: &str) -> Result<()> {
    if let Some((base, rest)) = key.split_once('{') {
        let Some(param) = rest.strip_suffix('}') else {
            bail!("udev match key {key:?} has an unclosed '{{'");
        };
        if !UDEV_PARAM_MATCH_KEYS.contains(&base) {
            bail!("unsupported parameterized udev match key {key:?}");
        }
        let param_ok = !param.is_empty()
            && !param.starts_with('/')
            && !param.ends_with('/')
            && !param.contains("..")
            && param.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b'/')
            });
        if !param_ok {
            bail!("invalid parameter name in udev match key {key:?}");
        }
        Ok(())
    } else if UDEV_SIMPLE_MATCH_KEYS.contains(&key) {
        Ok(())
    } else {
        bail!("unsupported udev match key {key:?}");
    }
}

fn validate_udev_match_value(value: &str) -> Result<()> {
    if value
        .bytes()
        .any(|byte| byte == 0 || byte.is_ascii_control())
    {
        bail!("udev match value cannot contain newlines, tabs, control characters or NUL");
    }
    if value.contains(['\\', '"']) {
        bail!("udev match value cannot contain a backslash or double quote");
    }
    Ok(())
}

fn udev_run_arg(value: &str, label: &str) -> Result<String> {
    if value.is_empty() {
        bail!("{label} must not be empty");
    }
    if value
        .bytes()
        .any(|byte| byte == 0 || byte.is_ascii_control())
    {
        bail!("{label} cannot contain newlines, tabs, control characters or NUL");
    }
    if value.contains(['\\', '"', '\'']) {
        bail!("{label} cannot contain backslashes, single quotes, or double quotes in a udev rule");
    }
    let escaped = value.replace('%', "%%").replace('$', "$$");
    let needs_quote = escaped
        .bytes()
        .any(|byte| !(byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'.' | b'-' | b'_')));
    if needs_quote {
        Ok(format!("'{escaped}'"))
    } else {
        Ok(escaped)
    }
}

/// Render a udev rule that runs one reviewed program on matching events.
/// Match keys are strictly restricted to read-only udev match predicates, and
/// `RUN+=` escapes `%`/`$` and quotes arguments containing spaces or shell
/// metacharacters. Pure: writes nothing.
pub fn render_udev_rule(spec: &UdevRuleSpec) -> Result<HookArtifact> {
    validate_hook_run_spec(&spec.run)?;
    if spec.matches.is_empty() {
        bail!("udev rule requires at least one match clause");
    }
    let mut clauses = Vec::with_capacity(spec.matches.len() + 1);
    for clause in &spec.matches {
        validate_udev_match_key(&clause.key)?;
        validate_udev_match_value(&clause.value)?;
        clauses.push(format!(
            "{}{}\"{}\"",
            clause.key,
            clause.op.as_str(),
            clause.value
        ));
    }
    let executable = udev_run_arg(&spec.run.executable, "execute binary path")?;
    let program = udev_run_arg(&spec.run.program, "program path")?;
    clauses.push(format!(
        "RUN+=\"{executable} run {program} --confirm {}\"",
        spec.run.fingerprint
    ));

    let body = format!(
        "# Runs one reviewed program on matching udev events.\n{}\n",
        clauses.join(", ")
    );
    let body_sha256 = hook_sha256_hex(&body);
    let contents = format!("{GENERATED_MARKER}\n{HOOK_SHA256_PREFIX}{body_sha256}\n{body}");
    let file_name = HookKind::UdevRule.file_name(&spec.run.name)?;
    Ok(HookArtifact {
        kind: HookKind::UdevRule,
        name: spec.run.name.clone(),
        state: None,
        file: UnitFile {
            file_name,
            contents,
        },
        body_sha256,
    })
}

/// Render an XDG autostart `.desktop` entry validated with
/// [`crate::desktop_entry`]. Confirms that the emitted `Exec=` value
/// round-trips back to the exact literal argument vector. Pure: writes nothing.
pub fn render_xdg_autostart(spec: &XdgAutostartSpec) -> Result<HookArtifact> {
    validate_hook_run_spec(&spec.run)?;
    if spec.display_name.trim().is_empty() {
        bail!("desktop entry display name must not be empty");
    }
    if spec
        .display_name
        .bytes()
        .any(|byte| byte == 0 || byte.is_ascii_control())
    {
        bail!(
            "desktop entry display name cannot contain newlines, tabs, control characters or NUL"
        );
    }
    if let Some(comment) = &spec.comment {
        if comment
            .bytes()
            .any(|byte| byte == 0 || byte.is_ascii_control())
        {
            bail!("desktop entry comment cannot contain newlines, tabs, control characters or NUL");
        }
    }
    for desktop in &spec.only_show_in {
        let valid = !desktop.is_empty()
            && desktop
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
        if !valid {
            bail!(
                "desktop environment name {desktop:?} must use only ASCII letters, digits, '-', '_' and '.'"
            );
        }
    }
    let file_name = HookKind::XdgAutostart.file_name(&spec.run.name)?;
    if !crate::desktop_entry::is_valid_desktop_id(&file_name) {
        bail!("invalid XDG autostart desktop file id {file_name:?}");
    }

    let argv = [
        spec.run.executable.as_str(),
        "run",
        spec.run.program.as_str(),
        "--confirm",
        spec.run.fingerprint.as_str(),
    ];
    let exec_raw = crate::desktop_entry::exec_text(&argv);
    let exec_escaped = crate::desktop_entry::escape_string(&exec_raw)
        .map_err(|error| anyhow!("encoding desktop entry Exec: {error}"))?;
    let name_escaped = crate::desktop_entry::escape_string(&spec.display_name)
        .map_err(|error| anyhow!("encoding desktop entry Name: {error}"))?;

    let mut body = format!(
        "[{}]\n\
Type=Application\n\
Name={name_escaped}\n",
        crate::desktop_entry::DESKTOP_ENTRY_GROUP
    );
    if let Some(comment) = &spec.comment {
        let comment_escaped = crate::desktop_entry::escape_string(comment)
            .map_err(|error| anyhow!("encoding desktop entry Comment: {error}"))?;
        body.push_str(&format!("Comment={comment_escaped}\n"));
    }
    body.push_str(&format!("Exec={exec_escaped}\n"));
    body.push_str("Terminal=false\n");
    body.push_str(&format!(
        "Hidden={}\n",
        if spec.hidden { "true" } else { "false" }
    ));
    if !spec.only_show_in.is_empty() {
        let refs: Vec<&str> = spec.only_show_in.iter().map(String::as_str).collect();
        let list = crate::desktop_entry::join_list(&refs)
            .map_err(|error| anyhow!("encoding desktop entry OnlyShowIn: {error}"))?;
        body.push_str(&format!("OnlyShowIn={list}\n"));
    }

    let body_sha256 = hook_sha256_hex(&body);
    let contents = format!("{GENERATED_MARKER}\n{HOOK_SHA256_PREFIX}{body_sha256}\n{body}");

    crate::desktop_entry::validate_entry_semantic(&contents)
        .map_err(|error| anyhow!("generated XDG autostart entry is invalid: {error}"))?;
    let roundtrip =
        crate::desktop_entry::exec_argv(&contents, &crate::desktop_entry::FieldContext::default())
            .map_err(|error| anyhow!("parsing generated XDG autostart Exec: {error}"))?;
    let expected: Vec<String> = argv.iter().map(|part| (*part).to_owned()).collect();
    if roundtrip.as_deref() != Some(expected.as_slice()) {
        bail!("generated XDG autostart Exec did not round-trip to the exact argument vector");
    }

    Ok(HookArtifact {
        kind: HookKind::XdgAutostart,
        name: spec.run.name.clone(),
        state: None,
        file: UnitFile {
            file_name,
            contents,
        },
        body_sha256,
    })
}

/// Render a `networkd-dispatcher` shim that safely forwards `$IFACE` and
/// `$STATE` as literal positional arguments after `--`. Pure: writes nothing.
pub fn render_networkd_dispatcher(spec: &NetworkdDispatcherSpec) -> Result<HookArtifact> {
    validate_hook_run_spec(&spec.run)?;
    let executable = sh_quote(&spec.run.executable, "execute binary path")?;
    let program = sh_quote(&spec.run.program, "program path")?;
    let state = spec.state.as_str();
    let fingerprint = &spec.run.fingerprint;
    let body = format!(
        "# Runs one reviewed program on networkd-dispatcher events for state {state}.\n\
# Forwards IFACE and STATE safely as literal positional arguments after `--`.\n\
exec {executable} run {program} --confirm {fingerprint} -- \"${{IFACE-}}\" \"${{STATE-}}\"\n"
    );
    let body_sha256 = hook_sha256_hex(&body);
    let contents =
        format!("{HOOK_SHEBANG}\n{GENERATED_MARKER}\n{HOOK_SHA256_PREFIX}{body_sha256}\n{body}");
    let file_name = HookKind::NetworkdDispatcher.file_name(&spec.run.name)?;
    Ok(HookArtifact {
        kind: HookKind::NetworkdDispatcher,
        name: spec.run.name.clone(),
        state: Some(spec.state),
        file: UnitFile {
            file_name,
            contents,
        },
        body_sha256,
    })
}

fn validate_cron_user(user: &str) -> Result<()> {
    let mut bytes = user.bytes();
    let Some(first) = bytes.next() else {
        bail!("cron.d user must not be empty");
    };
    let first_ok = first.is_ascii_lowercase() || first == b'_';
    let rest_ok = bytes.all(|byte| {
        byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
    });
    if user.len() > 32 || !first_ok || !rest_ok {
        bail!(
            "cron.d user {user:?} must match POSIX syntax (lowercase ASCII letters, digits, '_' and '-', starting with a letter or '_', up to 32 bytes)"
        );
    }
    Ok(())
}

/// Quote one argument for a `/etc/cron.d` command line: POSIX single-quote it
/// and escape `%` as `\%` so Vixie/ISC cron does not split the line into stdin.
fn cron_quote(value: &str, label: &str) -> Result<String> {
    Ok(sh_quote(value, label)?.replace('%', "\\%"))
}

/// Render a `/etc/cron.d/<name>` schedule file. Validates the five-field cron
/// expression via [`crate::schedule::CronSchedule::parse`], validates the user
/// name, refuses dot-containing file names, and escapes both shell metacharacters
/// and cron `%` characters. Pure: writes nothing.
pub fn render_cron_d(spec: &CronDSpec) -> Result<HookArtifact> {
    validate_hook_run_spec(&spec.run)?;
    if spec
        .schedule
        .bytes()
        .any(|byte| byte == 0 || byte.is_ascii_control())
    {
        bail!("cron.d schedule cannot contain newlines, tabs, control characters or NUL");
    }
    crate::schedule::CronSchedule::parse(&spec.schedule)
        .context("cron.d entry requires a valid five-field cron expression")?;
    let schedule = spec
        .schedule
        .split_ascii_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    validate_cron_user(&spec.user)?;

    let executable = cron_quote(&spec.run.executable, "execute binary path")?;
    let program = cron_quote(&spec.run.program, "program path")?;
    let user = &spec.user;
    let fingerprint = &spec.run.fingerprint;
    let body = format!(
        "# Runs one reviewed program on a cron.d schedule as {user}.\n\
{schedule} {user} {executable} run {program} --confirm {fingerprint}\n"
    );
    let body_sha256 = hook_sha256_hex(&body);
    let contents = format!("{GENERATED_MARKER}\n{HOOK_SHA256_PREFIX}{body_sha256}\n{body}");
    let file_name = HookKind::CronD.file_name(&spec.run.name)?;
    Ok(HookArtifact {
        kind: HookKind::CronD,
        name: spec.run.name.clone(),
        state: None,
        file: UnitFile {
            file_name,
            contents,
        },
        body_sha256,
    })
}

/// Decide whether installing a [`HookArtifact`] under `root` creates, leaves
/// unchanged, replaces, or refuses the target file. Writes nothing.
pub fn plan_hook_artifact_install(root: &Path, artifact: &HookArtifact) -> Result<InstallPlan> {
    let expected_name = artifact.kind.file_name(&artifact.name)?;
    if artifact.file.file_name != expected_name {
        bail!(
            "hook file name {:?} does not match expected name {expected_name:?}",
            artifact.file.file_name
        );
    }
    if let Err(reason) = verify_hook_ownership(artifact.kind, &artifact.file.contents) {
        bail!("hook file {} {reason}", artifact.file.file_name);
    }
    let target_dir = artifact.target_dir(root)?;
    let action = match inspect_hook_for_kind(&target_dir.join(&expected_name), artifact.kind)? {
        OnDisk::Absent => InstallAction::Create,
        OnDisk::Generated(existing) if existing == artifact.file.contents => {
            InstallAction::Unchanged
        }
        OnDisk::Generated(_) => InstallAction::Replace,
        OnDisk::Foreign(reason) => {
            InstallAction::Refuse(refusal(&expected_name, reason, "overwrite"))
        }
    };
    Ok(InstallPlan {
        unit_dir: target_dir,
        files: vec![PlannedFile {
            file_name: expected_name,
            contents: artifact.file.contents.clone(),
            action,
        }],
    })
}

fn check_expected_target_dir(root: &Path, kind: HookKind, unit_dir: &Path) -> Result<()> {
    let valid = match kind {
        HookKind::NetworkdDispatcher => NetworkdState::ALL
            .iter()
            .any(|state| networkd_dispatcher_directory(root, *state) == unit_dir),
        other => kind_single_directory(other, root)? == unit_dir,
    };
    if !valid {
        bail!(
            "the plan was made for {} which is not a valid {} directory under {}",
            unit_dir.display(),
            kind.as_str(),
            root.display()
        );
    }
    Ok(())
}

/// Write a planned [`HookArtifact`] under `root`. Refuses plans with refusals
/// and re-verifies ownership and SHA-256 integrity on disk before writing. Sets
/// mode `0755` for executable shims and keeps mode `0644` for config files on Unix.
pub fn apply_hook_artifact_install(
    root: &Path,
    plan: &InstallPlan,
    kind: HookKind,
) -> Result<InstallOutcome> {
    check_expected_target_dir(root, kind, &plan.unit_dir)?;
    if plan.has_refusal() {
        bail!("install refused, nothing written: {}", plan_refusals(plan));
    }
    let [file] = plan.files.as_slice() else {
        bail!("a hook install writes exactly one file");
    };
    if kind.stem_from_file_name(&file.file_name).is_none() {
        bail!(
            "hook file name {:?} is not valid for {}",
            file.file_name,
            kind.as_str()
        );
    }
    if let Err(reason) = verify_hook_ownership(kind, &file.contents) {
        bail!("hook file {} {reason}", file.file_name);
    }
    let path = plan.unit_dir.join(&file.file_name);
    let (changed, unchanged) = match inspect_hook_for_kind(&path, kind)? {
        OnDisk::Generated(existing) if existing == file.contents => {
            (Vec::new(), vec![file.file_name.clone()])
        }
        OnDisk::Absent | OnDisk::Generated(_) => {
            fs::create_dir_all(&plan.unit_dir)
                .with_context(|| format!("creating {}", plan.unit_dir.display()))?;
            write_unit_file(&path, file.contents.as_bytes()).map_err(|error| error.error)?;
            #[cfg(unix)]
            if kind.is_executable() {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
                    .with_context(|| format!("making {} executable", path.display()))?;
            }
            (vec![file.file_name.clone()], Vec::new())
        }
        OnDisk::Foreign(reason) => {
            bail!(
                "install refused, nothing written: {}",
                refusal(&file.file_name, reason, "overwrite")
            );
        }
    };
    Ok(InstallOutcome::Installed {
        changed,
        unchanged,
        commands: Vec::new(),
    })
}

/// Plan and apply a [`HookArtifact`] install under `root` in one step.
pub fn install_hook(root: &Path, artifact: &HookArtifact) -> Result<InstallOutcome> {
    let plan = plan_hook_artifact_install(root, artifact)?;
    apply_hook_artifact_install(root, &plan, artifact.kind)
}

fn scan_hook_dir(
    dir: &Path,
    kind: HookKind,
    state: Option<NetworkdState>,
    out: &mut Vec<InstalledHook>,
) -> Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).with_context(|| format!("reading {}", dir.display())),
    };
    for entry in entries {
        let entry = entry.with_context(|| format!("reading entry in {}", dir.display()))?;
        let Some(file_name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Some(name) = kind.stem_from_file_name(&file_name) else {
            continue;
        };
        let path = entry.path();
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            continue;
        }
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        if verify_hook_ownership(kind, &text).is_err() {
            continue;
        }
        out.push(InstalledHook {
            kind,
            name,
            file_name,
            path,
            state,
            sha256: hook_sha256_hex(&text),
        });
    }
    Ok(())
}

/// List all Execute-owned hooks across the provided roots. Foreign files,
/// symlinks, non-regular files, and tampered files failing SHA-256 verification
/// are skipped.
pub fn list_installed_hooks(roots: &HookRoots) -> Result<Vec<InstalledHook>> {
    let mut hooks = Vec::new();
    if let Some(root) = &roots.omarchy_config {
        scan_hook_dir(
            &omarchy_theme_set_directory(root),
            HookKind::OmarchyThemeSet,
            None,
            &mut hooks,
        )?;
    }
    if let Some(root) = &roots.networkmanager_config {
        scan_hook_dir(
            &networkmanager_dispatcher_directory(root),
            HookKind::NetworkManagerDispatcher,
            None,
            &mut hooks,
        )?;
    }
    if let Some(root) = &roots.udev_config {
        scan_hook_dir(
            &udev_rules_directory(root),
            HookKind::UdevRule,
            None,
            &mut hooks,
        )?;
    }
    if let Some(root) = &roots.xdg_config_home {
        scan_hook_dir(
            &xdg_autostart_directory(root),
            HookKind::XdgAutostart,
            None,
            &mut hooks,
        )?;
    }
    if let Some(root) = &roots.networkd_dispatcher_root {
        for state in NetworkdState::ALL {
            scan_hook_dir(
                &networkd_dispatcher_directory(root, *state),
                HookKind::NetworkdDispatcher,
                Some(*state),
                &mut hooks,
            )?;
        }
    }
    if let Some(root) = &roots.cron_etc_root {
        scan_hook_dir(&cron_d_directory(root), HookKind::CronD, None, &mut hooks)?;
    }
    hooks.sort_by(|left, right| {
        (left.kind, left.state, &left.file_name).cmp(&(right.kind, right.state, &right.file_name))
    });
    Ok(hooks)
}

/// Remove an Execute-owned hook from a single `networkd-dispatcher` state
/// directory under `root`. Refuses foreign, symlinked, or tampered files.
pub fn uninstall_networkd_dispatcher(
    state: NetworkdState,
    name: &str,
    root: &Path,
) -> Result<UninstallOutcome> {
    let file_name = HookKind::NetworkdDispatcher.file_name(name)?;
    let path = networkd_dispatcher_directory(root, state).join(&file_name);
    match inspect_hook_for_kind(&path, HookKind::NetworkdDispatcher)? {
        OnDisk::Absent => Ok(UninstallOutcome {
            removed: Vec::new(),
            absent: vec![file_name],
        }),
        OnDisk::Generated(_) => {
            fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
            Ok(UninstallOutcome {
                removed: vec![file_name],
                absent: Vec::new(),
            })
        }
        OnDisk::Foreign(reason) => bail!(
            "uninstall refused, nothing removed: {}",
            refusal(&file_name, reason, "remove")
        ),
    }
}

/// Remove an Execute-owned hook identified by `kind` and stem `name` under
/// `root`. For [`HookKind::NetworkdDispatcher`], checks every state directory
/// under `root` and refuses without removing anything if any matching file is
/// foreign, symlinked, or fails Execute SHA-256 verification.
pub fn uninstall_hook(kind: HookKind, name: &str, root: &Path) -> Result<UninstallOutcome> {
    let file_name = kind.file_name(name)?;
    if kind == HookKind::NetworkdDispatcher {
        let mut doomed = Vec::new();
        let mut refusals = Vec::new();
        for state in NetworkdState::ALL {
            let path = networkd_dispatcher_directory(root, *state).join(&file_name);
            match inspect_hook_for_kind(&path, kind)? {
                OnDisk::Absent => {}
                OnDisk::Generated(_) => doomed.push(path),
                OnDisk::Foreign(reason) => {
                    let display_name = format!("{}.d/{file_name}", state.as_str());
                    refusals.push(refusal(&display_name, reason, "remove"));
                }
            }
        }
        if !refusals.is_empty() {
            bail!(
                "uninstall refused, nothing removed: {}",
                refusals.join("; ")
            );
        }
        if doomed.is_empty() {
            return Ok(UninstallOutcome {
                removed: Vec::new(),
                absent: vec![file_name],
            });
        }
        let mut removed = Vec::with_capacity(doomed.len());
        for path in doomed {
            fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
            removed.push(file_name.clone());
        }
        return Ok(UninstallOutcome {
            removed,
            absent: Vec::new(),
        });
    }

    let path = kind_single_directory(kind, root)?.join(&file_name);
    match inspect_hook_for_kind(&path, kind)? {
        OnDisk::Absent => Ok(UninstallOutcome {
            removed: Vec::new(),
            absent: vec![file_name],
        }),
        OnDisk::Generated(_) => {
            fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
            Ok(UninstallOutcome {
                removed: vec![file_name],
                absent: Vec::new(),
            })
        }
        OnDisk::Foreign(reason) => bail!(
            "uninstall refused, nothing removed: {}",
            refusal(&file_name, reason, "remove")
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn theme_hook() -> HookRunSpec {
        HookRunSpec {
            name: "execute-theme".into(),
            executable: "/usr/bin/execute".into(),
            program: "/home/cam/theme.program".into(),
            fingerprint: "sha256:abc123".into(),
        }
    }

    #[test]
    fn theme_set_hook_matches_golden_text() {
        let hook = render_theme_set_hook(&theme_hook()).unwrap();
        assert_eq!(hook.file_name, "execute-theme");
        assert_eq!(
            hook.contents,
            "#!/bin/sh\n\
# Generated by Execute. Do not edit by hand.\n\
# Runs one reviewed program on the Omarchy theme-set event. exec passes the\n\
# exit status back to omarchy-hook, which prints a failure and continues.\n\
exec '/usr/bin/execute' run '/home/cam/theme.program' --confirm sha256:abc123\n"
        );
    }

    #[test]
    fn theme_set_hook_quotes_hostile_paths_and_refuses_bad_input() {
        let mut spec = theme_hook();
        spec.program = "/home/cam/it's $HOME `x`.program".into();
        let hook = render_theme_set_hook(&spec).unwrap();
        assert!(hook
            .contents
            .contains("run '/home/cam/it'\\''s $HOME `x`.program' --confirm sha256:abc123\n"));

        let mut newline = theme_hook();
        newline.program = "/home/cam/a\nb".into();
        assert!(render_theme_set_hook(&newline).is_err());

        let mut escape = theme_hook();
        escape.name = "../escape".into();
        assert!(render_theme_set_hook(&escape).is_err());

        let mut dotted = theme_hook();
        dotted.name = "theme.sh".into();
        assert!(render_theme_set_hook(&dotted).is_err());

        let mut relative = theme_hook();
        relative.program = "theme.program".into();
        assert!(render_theme_set_hook(&relative).is_err());

        let mut spaced = theme_hook();
        spaced.fingerprint = "a b".into();
        assert!(render_theme_set_hook(&spaced).is_err());
    }

    #[test]
    fn theme_set_hook_installs_and_uninstalls_exactly_its_own_file() {
        let root = tempdir().unwrap();
        let dir = omarchy_theme_set_directory(&root.path().join("omarchy"));
        let hook = render_theme_set_hook(&theme_hook()).unwrap();

        let plan = plan_hook_install(&dir, &hook).unwrap();
        assert!(!plan.has_refusal());
        assert_eq!(plan.files[0].action, InstallAction::Create);
        assert!(apply_hook_install(&dir, &plan).unwrap().is_installed());
        assert_eq!(
            fs::read_to_string(dir.join("execute-theme")).unwrap(),
            hook.contents
        );

        fs::write(dir.join("other-hook"), "#!/bin/sh\necho mine\n").unwrap();
        let again = plan_hook_install(&dir, &hook).unwrap();
        assert_eq!(again.files[0].action, InstallAction::Unchanged);

        let uninstall = plan_hook_uninstall(&dir, "execute-theme").unwrap();
        assert!(!uninstall.has_refusal());
        let removed = apply_hook_uninstall(&dir, &uninstall).unwrap();
        assert_eq!(
            removed,
            UninstallOutcome {
                removed: vec!["execute-theme".into()],
                absent: vec![],
            }
        );
        assert!(!dir.join("execute-theme").exists());
        assert!(dir.join("other-hook").exists());

        let gone = plan_hook_uninstall(&dir, "execute-theme").unwrap();
        assert_eq!(gone.entries[0].action, UninstallAction::Absent);
    }

    #[test]
    fn theme_set_hook_refuses_a_foreign_file_and_rejects_unit_marker_contents() {
        let root = tempdir().unwrap();
        let dir = omarchy_theme_set_directory(root.path());
        fs::create_dir_all(&dir).unwrap();
        let unit_style = UnitFile {
            file_name: "execute-theme".into(),
            contents: format!("{GENERATED_MARKER}\n"),
        };
        assert!(plan_hook_install(&dir, &unit_style).is_err());

        fs::write(dir.join("execute-theme"), "#!/bin/sh\necho mine\n").unwrap();
        let hook = render_theme_set_hook(&theme_hook()).unwrap();
        let plan = plan_hook_install(&dir, &hook).unwrap();
        assert!(plan.has_refusal());
        assert!(apply_hook_install(&dir, &plan).is_err());
        assert_eq!(
            fs::read_to_string(dir.join("execute-theme")).unwrap(),
            "#!/bin/sh\necho mine\n"
        );

        let uninstall = plan_hook_uninstall(&dir, "execute-theme").unwrap();
        assert!(uninstall.has_refusal());
        assert!(apply_hook_uninstall(&dir, &uninstall).is_err());
        assert!(dir.join("execute-theme").exists());
    }

    #[test]
    fn systemd_arguments_escape_interpolation_and_keep_spaces_literal() {
        assert_eq!(
            exec_argument("a b$HOME%f\\\"c").unwrap(),
            "\"a b$$HOME%%f\\\\\\\"c\""
        );
        assert_eq!(exec_argument("").unwrap(), "\"\"");
    }

    #[test]
    fn launchd_xml_escapes_property_text() {
        assert_eq!(xml_text("a&<b>"), "a&amp;&lt;b&gt;");
    }

    /// Derive the hardening lines for a policy given as JSON, against `work`.
    fn hardening_for(policy: &serde_json::Value, work: &Path) -> String {
        let policy = crate::capabilities::CapabilityPolicy::from_json(&policy.to_string()).unwrap();
        derived_hardening(Some(&policy), work, &[]).unwrap()
    }

    /// Render a whole unit for a policy file on disk. `policy` receives the
    /// temporary write root.
    fn systemd_unit_under_policy(policy: impl FnOnce(&str) -> serde_json::Value) -> String {
        let directory = tempdir().unwrap();
        let workflow = directory.path().join("writer.program");
        fs::write(
            &workflow,
            "every 5 minutes\n  then encode \"body\" as json\n",
        )
        .unwrap();
        let working_directory = directory.path().join("work");
        fs::create_dir(&working_directory).unwrap();
        let data = directory.path().join("data");
        fs::create_dir(&data).unwrap();
        let policy_path = directory.path().join("policy.json");
        fs::write(
            &policy_path,
            policy(&data.display().to_string()).to_string(),
        )
        .unwrap();
        let executable = std::env::current_exe().unwrap();
        let inputs = BTreeMap::new();
        let arguments: Vec<String> = Vec::new();
        render_for_workflow(&WorkflowServiceRequest {
            format: ServiceFormat::Systemd,
            workflow_path: &workflow,
            executable: &executable,
            working_directory: &working_directory,
            manifest_directory: None,
            execution_mode: None,
            capability_policy: Some(&policy_path),
            data_flow_policy: None,
            child_environment_allowlist: None,
            answers_file: None,
            label: Some("com.example.writer"),
            inputs: &inputs,
            program_arguments: &arguments,
            persistent: false,
        })
        .unwrap_or_else(|error| panic!("render failed: {error:#}"))
    }

    #[test]
    fn derived_hardening_states_each_fact_the_policy_grants() {
        let directory = tempdir().unwrap();
        let data = directory.path().join("data");
        fs::create_dir(&data).unwrap();
        let work = directory.path().join("work");
        fs::create_dir(&work).unwrap();
        let rendered = hardening_for(
            &serde_json::json!({
                "version": 1,
                "deny_privileged": true,
                "applets": {
                    "writer": {
                        "capabilities": ["filesystem.write"],
                        "filesystem": { "write": [data.display().to_string()] }
                    }
                }
            }),
            &work,
        );
        assert!(rendered.contains("NoNewPrivileges=yes\n"));
        assert!(rendered.contains("PrivateNetwork=yes\n"));
        assert!(rendered.contains("ProtectSystem=strict\n"));
        assert!(rendered
            .lines()
            .any(|line| line.starts_with("ReadWritePaths=") && line.ends_with("data\"")));
        // Each directive is preceded by the comment that names its justification.
        assert!(rendered.contains("# derived: capability policy sets deny_privileged\n"));
    }

    #[test]
    fn derived_hardening_skips_facts_the_policy_does_not_state() {
        let directory = tempdir().unwrap();
        let work = directory.path().join("work");
        fs::create_dir(&work).unwrap();
        // A network grant and no deny_privileged: neither NoNewPrivileges nor
        // PrivateNetwork is stated. No write grant states ProtectSystem=strict.
        let networked = hardening_for(
            &serde_json::json!({
                "version": 1,
                "applets": {
                    "fetcher": {
                        "capabilities": ["network.connect"],
                        "network": true
                    }
                }
            }),
            &work,
        );
        assert!(!networked.contains("NoNewPrivileges"));
        assert!(!networked.contains("PrivateNetwork"));
        assert!(networked.contains("ProtectSystem=strict\n"));

        // A relative write grant resolves against a directory the workflow may
        // change, so no filesystem directive is derived.
        let relative = hardening_for(
            &serde_json::json!({
                "version": 1,
                "applets": {
                    "writer": {
                        "capabilities": ["filesystem.write"],
                        "filesystem": { "write": ["data"] }
                    }
                }
            }),
            &work,
        );
        assert!(!relative.contains("ReadWritePaths"));
        assert!(!relative.contains("ProtectSystem"));
        assert!(relative.contains("# not derived: a filesystem write grant is relative"));
    }

    #[test]
    fn derived_hardening_is_absent_without_a_policy() {
        let directory = tempdir().unwrap();
        let workflow = directory.path().join("writer.program");
        fs::write(
            &workflow,
            "every 5 minutes\n  then encode \"body\" as json\n",
        )
        .unwrap();
        let working_directory = directory.path().join("work");
        fs::create_dir(&working_directory).unwrap();
        let executable = std::env::current_exe().unwrap();
        let inputs = BTreeMap::new();
        let arguments: Vec<String> = Vec::new();
        let unpolicied = render_for_workflow(&WorkflowServiceRequest {
            format: ServiceFormat::Systemd,
            workflow_path: &workflow,
            executable: &executable,
            working_directory: &working_directory,
            manifest_directory: None,
            execution_mode: None,
            capability_policy: None,
            data_flow_policy: None,
            child_environment_allowlist: None,
            answers_file: None,
            label: Some("com.example.writer"),
            inputs: &inputs,
            program_arguments: &arguments,
            persistent: false,
        })
        .unwrap();
        for directive in [
            "NoNewPrivileges",
            "ProtectSystem",
            "PrivateNetwork",
            "ReadWritePaths",
        ] {
            assert!(
                !unpolicied.contains(directive),
                "{directive} without a policy"
            );
        }
    }

    #[test]
    fn rendered_unit_places_policy_directives_in_service_section() {
        let rendered = systemd_unit_under_policy(|data| {
            serde_json::json!({
                "version": 1,
                "deny_privileged": true,
                "applets": {
                    "writer": {
                        "capabilities": ["filesystem.write"],
                        "filesystem": { "write": [data] }
                    }
                }
            })
        });
        assert!(rendered.contains("NoNewPrivileges=yes\n"));
        assert!(rendered.contains("ProtectSystem=strict\n"));
        assert!(rendered
            .lines()
            .any(|line| line.starts_with("ReadWritePaths=") && line.ends_with("data\"")));
        // The directives sit inside [Service], before [Install], and the
        // command line keeps its existing escaping.
        let install = rendered.find("\n[Install]").unwrap();
        assert!(rendered.find("NoNewPrivileges=yes").unwrap() < install);
        assert!(rendered.contains("ExecStart=\""));
    }

    #[cfg(unix)]
    #[test]
    fn private_answers_file_requires_current_owner_and_mode_0600() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempdir().unwrap();
        let path = directory.path().join("answers.json");
        fs::write(&path, "{}\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(validate_private_answers_file(&path).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            validate_private_answers_file(&path).unwrap(),
            fs::canonicalize(path).unwrap()
        );
    }

    #[test]
    fn generated_service_is_validated_review_only_and_preserves_argv() {
        let directory = tempdir().unwrap();
        let workflow = directory.path().join("daily task.program");
        fs::write(
            &workflow,
            "accept first as text from argument 1\naccept second as text from argument 2\nevery 5 minutes\n  then encode \"body\" as json\n",
        )
        .unwrap();
        let working_directory = directory.path().join("work");
        fs::create_dir(&working_directory).unwrap();
        let executable = std::env::current_exe().unwrap();
        let inputs = BTreeMap::new();
        let arguments = vec!["semi;colon".to_owned(), "two words".to_owned()];
        let mut request = WorkflowServiceRequest {
            format: ServiceFormat::Systemd,
            workflow_path: &workflow,
            executable: &executable,
            working_directory: &working_directory,
            manifest_directory: None,
            execution_mode: None,
            capability_policy: None,
            data_flow_policy: None,
            child_environment_allowlist: Some("PATH,LANG"),
            answers_file: None,
            label: Some("com.example.daily-task"),
            inputs: &inputs,
            program_arguments: &arguments,
            persistent: false,
        };
        let rendered = render_for_workflow(&request).unwrap();
        assert!(rendered.contains("KillMode=control-group"));
        assert!(rendered.contains("Restart=on-failure"));
        assert!(rendered.contains("\"two words\""));
        assert!(rendered.contains("Generated for review"));
        assert!(rendered.contains("\"--env-allow\" \"PATH,LANG\""));

        request.child_environment_allowlist = Some("");
        let cleared = render_for_workflow(&request).unwrap();
        assert!(cleared.contains("\"--clear-env\""));
    }

    #[test]
    fn generated_service_keeps_explicit_catalog_path_in_argv() {
        let directory = tempdir().unwrap();
        let workflow = directory.path().join("scheduled.program");
        fs::write(
            &workflow,
            "every 5 minutes\n  then encode \"body\" as json\n",
        )
        .unwrap();
        let catalog = directory.path().join("manifests.catalog");
        fs::write(&catalog, "packed catalog fixture").unwrap();
        let executable = std::env::current_exe().unwrap();
        let inputs = BTreeMap::new();
        let arguments = Vec::new();
        let request = WorkflowServiceRequest {
            format: ServiceFormat::Systemd,
            workflow_path: &workflow,
            executable: &executable,
            working_directory: directory.path(),
            manifest_directory: None,
            execution_mode: None,
            capability_policy: None,
            data_flow_policy: None,
            child_environment_allowlist: None,
            answers_file: None,
            label: Some("com.example.catalog-service"),
            inputs: &inputs,
            program_arguments: &arguments,
            persistent: false,
        };

        let rendered = render_for_workflow_with_manifest_catalog(&request, &catalog).unwrap();
        let canonical_catalog = fs::canonicalize(catalog).unwrap();
        let canonical_catalog = canonical_catalog.to_string_lossy();
        let catalog_argument = exec_argument(&canonical_catalog).unwrap();
        assert!(rendered.contains(&format!("\"--manifest-catalog\" {catalog_argument}")));
        assert!(!rendered.contains("--manifest-dir"));
    }

    #[test]
    fn launchd_restarts_failed_jobs_but_not_successful_completion() {
        let directory = tempdir().unwrap();
        let workflow = directory.path().join("scheduled.program");
        fs::write(
            &workflow,
            "every 5 minutes\n  then encode \"body\" as json\n",
        )
        .unwrap();
        let executable = std::env::current_exe().unwrap();
        let inputs = BTreeMap::new();
        let arguments = Vec::new();
        let rendered = render_for_workflow_with_launchd_home(
            &WorkflowServiceRequest {
                format: ServiceFormat::Launchd,
                workflow_path: &workflow,
                executable: &executable,
                working_directory: directory.path(),
                manifest_directory: None,
                execution_mode: None,
                capability_policy: None,
                data_flow_policy: None,
                child_environment_allowlist: None,
                answers_file: None,
                label: Some("com.example.scheduled"),
                inputs: &inputs,
                program_arguments: &arguments,
                persistent: false,
            },
            Some(directory.path()),
        )
        .unwrap();
        assert!(rendered.contains("<key>RunAtLoad</key>\n<true/>"));
        assert!(
            rendered.contains("<key>KeepAlive</key>\n<dict>\n<key>SuccessfulExit</key>\n<false/>")
        );
        let expected_log = directory
            .path()
            .join("Library")
            .join("Logs")
            .join("com.example.scheduled.stdout.log");
        let expected_log = xml_text(expected_log.to_string_lossy().as_ref());
        assert!(rendered.contains(&expected_log));
    }

    #[test]
    fn rejects_stdin_listeners_and_required_values_without_static_sources() {
        let directory = tempdir().unwrap();
        let workflow = directory.path().join("stdin.program");
        fs::write(
            &workflow,
            "listen to stdin\nwhenever a line arrives as line\n  then cat\n",
        )
        .unwrap();
        let working_directory = directory.path();
        let executable = std::env::current_exe().unwrap();
        let inputs = BTreeMap::new();
        let arguments = Vec::new();
        let mut request = WorkflowServiceRequest {
            format: ServiceFormat::Systemd,
            workflow_path: &workflow,
            executable: &executable,
            working_directory,
            manifest_directory: None,
            execution_mode: None,
            capability_policy: None,
            data_flow_policy: None,
            child_environment_allowlist: None,
            answers_file: None,
            label: None,
            inputs: &inputs,
            program_arguments: &arguments,
            persistent: false,
        };
        assert!(render_for_workflow(&request)
            .unwrap_err()
            .to_string()
            .contains("stdin listener"));

        let workflow = directory.path().join("environment.program");
        fs::write(
            &workflow,
            "accept token as text from environment \"EXECUTE_SERVICE_TOKEN\" with default \"fallback\"\nevery 1 minute\n  then encode \"body\" as json\n",
        )
        .unwrap();
        request.workflow_path = &workflow;
        assert!(render_for_workflow(&request)
            .unwrap_err()
            .to_string()
            .contains("supply it explicitly"));

        let workflow = directory.path().join("required.program");
        fs::write(
            &workflow,
            "accept token as text\nevery 1 minute\n  then encode \"body\" as json\n",
        )
        .unwrap();
        request.workflow_path = &workflow;
        assert!(render_for_workflow(&request)
            .unwrap_err()
            .to_string()
            .contains("needs input"));

        let workflow = directory.path().join("secret.program");
        fs::write(
            &workflow,
            "accept token as text from secret prompt \"Token\"\nevery 1 minute\n  then encode \"body\" as json\n",
        )
        .unwrap();
        let sensitive_inputs = BTreeMap::from([("token".to_owned(), "CANARY".to_owned())]);
        request.workflow_path = &workflow;
        request.inputs = &sensitive_inputs;
        let error = render_for_workflow(&request).unwrap_err();
        assert!(
            format!("{error:#}").contains("refuses to embed sensitive or environment input"),
            "{error:#}"
        );
        assert!(!format!("{error:#}").contains("CANARY"));
    }

    #[test]
    fn calendar_expansion_matches_common_cron_shapes() {
        let rendered = |expression: &str| {
            calendar_specs(expression)
                .unwrap()
                .iter()
                .map(CalendarSpec::render)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            rendered("30 9 * * 1-5"),
            ["Mon,Tue,Wed,Thu,Fri *-*-* 09:30:00"]
        );
        assert_eq!(rendered("*/15 * * * *"), ["*-*-* *:00,15,30,45:00"]);
        assert_eq!(rendered("0 0 1,15 6 *"), ["*-06-01,15 00:00:00"]);
        assert_eq!(
            rendered("0 12 1 * 1"),
            ["*-*-01 12:00:00", "Mon *-*-* 12:00:00"]
        );
        assert_eq!(rendered("0 0 * * 7"), ["Sun *-*-* 00:00:00"]);
        assert_eq!(rendered("0 9 * * *"), ["*-*-* 09:00:00"]);
    }

    fn spec_selects(spec: &CalendarSpec, when: &chrono::DateTime<chrono::Local>) -> bool {
        use chrono::{Datelike, Timelike};
        let selected = |values: &Option<Vec<u32>>, value: u32| {
            values.as_ref().is_none_or(|values| values.contains(&value))
        };
        selected(&spec.weekdays, when.weekday().num_days_from_sunday())
            && selected(&spec.days, when.day())
            && selected(&spec.months, when.month())
            && selected(&spec.hours, when.hour())
            && selected(&spec.minutes, when.minute())
    }

    #[test]
    fn calendar_specs_select_exactly_the_minutes_cron_selects() {
        use chrono::{Local, TimeZone};
        let expressions = [
            "30 9 * * 1-5",
            "*/15 * * * *",
            "0 12 1 * 1",
            "0 0 1,15 6 *",
            "5 4 */2 * 0,6",
            "10 8 1-7 * 1",
            "0 0 31 * *",
            "59 23 * 2 7",
            "0,30 9-17/2 1-31/2 1,3,12 0,7",
        ];
        let start = Local
            .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
            .single()
            .unwrap()
            .timestamp();
        for expression in expressions {
            let cron = crate::schedule::CronSchedule::parse(expression).unwrap();
            let specs = calendar_specs(expression).unwrap();
            let mut checked = 0usize;
            for minute in 0..(366_i64 * 24 * 60) {
                let Some(when) = Local.timestamp_opt(start + minute * 60, 0).single() else {
                    continue;
                };
                let from_specs = specs.iter().any(|spec| spec_selects(spec, &when));
                assert_eq!(from_specs, cron.matches(&when), "{expression} at {when}");
                checked += 1;
            }
            assert!(checked > 500_000, "{expression} checked {checked} minutes");
        }
    }

    #[test]
    fn systemd_timer_renders_timer_and_oneshot_service_for_cron_workflows() {
        let directory = tempdir().unwrap();
        let workflow = directory.path().join("nightly.program");
        fs::write(
            &workflow,
            "on schedule \"30 9 * * 1-5\"\n  then encode \"body\" as json\n",
        )
        .unwrap();
        let working_directory = directory.path().join("work");
        fs::create_dir(&working_directory).unwrap();
        let executable = std::env::current_exe().unwrap();
        let inputs = BTreeMap::new();
        let arguments: Vec<String> = Vec::new();
        let mut request = WorkflowServiceRequest {
            format: ServiceFormat::SystemdTimer,
            workflow_path: &workflow,
            executable: &executable,
            working_directory: &working_directory,
            manifest_directory: None,
            execution_mode: None,
            capability_policy: None,
            data_flow_policy: None,
            child_environment_allowlist: None,
            answers_file: None,
            label: Some("com.example.nightly"),
            inputs: &inputs,
            program_arguments: &arguments,
            persistent: false,
        };
        let rendered = render_for_workflow(&request).unwrap();
        assert!(rendered.contains("OnCalendar=Mon,Tue,Wed,Thu,Fri *-*-* 09:30:00\n"));
        assert!(rendered.contains("Persistent=false\nUnit=com.example.nightly.service\n"));
        assert!(rendered.contains("WantedBy=timers.target"));
        assert!(rendered.contains("Type=oneshot"));
        assert!(!rendered.contains("Restart="));
        assert!(rendered.contains("\"run\" \"--once\""));
        assert!(rendered.contains("nothing is installed"));

        request.persistent = true;
        let persistent = render_for_workflow(&request).unwrap();
        assert!(persistent.contains("Persistent=true"));
        request.persistent = false;

        // Catch-up is a timer property: the plain systemd format refuses it.
        request.format = ServiceFormat::Systemd;
        request.persistent = true;
        let error = render_for_workflow(&request).unwrap_err();
        assert!(format!("{error:#}").contains("persistent"), "{error:#}");
    }

    #[test]
    fn systemd_timer_rejects_workflows_without_a_cron_schedule() {
        let directory = tempdir().unwrap();
        let workflow = directory.path().join("interval.program");
        fs::write(
            &workflow,
            "every 5 minutes\n  then encode \"body\" as json\n",
        )
        .unwrap();
        let working_directory = directory.path().join("work");
        fs::create_dir(&working_directory).unwrap();
        let executable = std::env::current_exe().unwrap();
        let inputs = BTreeMap::new();
        let arguments: Vec<String> = Vec::new();
        let error = render_for_workflow(&WorkflowServiceRequest {
            format: ServiceFormat::SystemdTimer,
            workflow_path: &workflow,
            executable: &executable,
            working_directory: &working_directory,
            manifest_directory: None,
            execution_mode: None,
            capability_policy: None,
            data_flow_policy: None,
            child_environment_allowlist: None,
            answers_file: None,
            label: Some("com.example.interval"),
            inputs: &inputs,
            program_arguments: &arguments,
            persistent: false,
        })
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("systemd-timer requires"),
            "{error:#}"
        );
    }

    #[test]
    fn generated_service_forwards_execution_mode_and_refuses_untrusted_without_policy() {
        use crate::capabilities::ExecutionMode;

        let directory = tempdir().unwrap();
        let workflow = directory.path().join("scheduled.program");
        fs::write(
            &workflow,
            "every 5 minutes\n  then encode \"body\" as json\n",
        )
        .unwrap();
        let policy = directory.path().join("policy.json");
        fs::write(&policy, "{\"version\":1,\"applets\":{}}\n").unwrap();
        let executable = std::env::current_exe().unwrap();
        let inputs = BTreeMap::new();
        let arguments: Vec<String> = Vec::new();
        let mut request = WorkflowServiceRequest {
            format: ServiceFormat::Systemd,
            workflow_path: &workflow,
            executable: &executable,
            working_directory: directory.path(),
            manifest_directory: None,
            execution_mode: Some(ExecutionMode::Untrusted),
            capability_policy: Some(&policy),
            data_flow_policy: None,
            child_environment_allowlist: None,
            answers_file: None,
            label: Some("com.example.untrusted-service"),
            inputs: &inputs,
            program_arguments: &arguments,
            persistent: false,
        };
        let rendered = render_for_workflow(&request).unwrap();
        assert!(rendered.contains("\"--execution-mode\" \"untrusted\""));
        assert!(rendered.contains("\"--capability-policy\""));

        // Fail closed: an untrusted unit without a policy could never start.
        request.capability_policy = None;
        let error = render_for_workflow(&request).unwrap_err();
        assert!(
            format!("{error:#}").contains("untrusted execution requires a capability policy"),
            "{error:#}"
        );

        request.execution_mode = Some(ExecutionMode::Trusted);
        let rendered = render_for_workflow(&request).unwrap();
        assert!(rendered.contains("\"--execution-mode\" \"trusted\""));

        request.execution_mode = None;
        let rendered = render_for_workflow(&request).unwrap();
        assert!(!rendered.contains("--execution-mode"));
    }

    fn nightly_backup() -> RunUnitSpec {
        RunUnitSpec {
            name: "nightly-backup".into(),
            description: "Nightly backup".into(),
            executable: "/usr/bin/execute".into(),
            program: "/home/cam/backup.program".into(),
        }
    }

    #[test]
    fn timer_pair_matches_golden_text() {
        let pair = render_timer_pair(
            &nightly_backup(),
            &TimerTrigger::Calendar("*-*-* 03:00:00".into()),
        )
        .unwrap();
        assert_eq!(pair.trigger.file_name, "nightly-backup.timer");
        assert_eq!(
            pair.trigger.contents,
            concat!(
                "# Generated by Execute. Do not edit by hand.\n",
                "[Unit]\n",
                "Description=Nightly backup\n",
                "\n",
                "[Timer]\n",
                "OnCalendar=*-*-* 03:00:00\n",
                "Unit=nightly-backup.service\n",
                "\n",
                "[Install]\n",
                "WantedBy=timers.target\n",
            )
        );
        assert_eq!(pair.service.file_name, "nightly-backup.service");
        assert_eq!(
            pair.service.contents,
            concat!(
                "# Generated by Execute. Do not edit by hand.\n",
                "[Unit]\n",
                "Description=Nightly backup\n",
                "\n",
                "[Service]\n",
                "Type=oneshot\n",
                "ExecStart=\"/usr/bin/execute\" \"run\" \"/home/cam/backup.program\"\n",
                "StandardOutput=journal\n",
                "StandardError=journal\n",
            )
        );
    }

    #[test]
    fn monotonic_timer_renders_boot_and_interval_in_seconds_or_nanoseconds() {
        let pair = render_timer_pair(
            &nightly_backup(),
            &TimerTrigger::Monotonic {
                on_boot_sec: Duration::from_secs(300),
                on_unit_active_sec: Duration::from_millis(1500),
            },
        )
        .unwrap();
        assert!(pair.trigger.contents.contains(
            "[Timer]\nOnBootSec=300s\nOnUnitActiveSec=1500000000ns\nUnit=nightly-backup.service\n"
        ));
        let zero = TimerTrigger::Monotonic {
            on_boot_sec: Duration::ZERO,
            on_unit_active_sec: Duration::from_secs(60),
        };
        assert!(render_timer_pair(&nightly_backup(), &zero).is_err());
    }

    #[test]
    fn path_pair_matches_golden_text_and_shares_the_service() {
        let timer =
            render_timer_pair(&nightly_backup(), &TimerTrigger::Calendar("daily".into())).unwrap();
        let pair = render_path_pair(
            &nightly_backup(),
            &PathCondition::Changed("/home/cam/inbox".into()),
        )
        .unwrap();
        assert_eq!(pair.trigger.file_name, "nightly-backup.path");
        assert_eq!(
            pair.trigger.contents,
            concat!(
                "# Generated by Execute. Do not edit by hand.\n",
                "[Unit]\n",
                "Description=Nightly backup\n",
                "\n",
                "[Path]\n",
                "PathChanged=/home/cam/inbox\n",
                "Unit=nightly-backup.service\n",
                "\n",
                "[Install]\n",
                "WantedBy=paths.target\n",
            )
        );
        assert_eq!(pair.service, timer.service);
        let exists = render_path_pair(
            &nightly_backup(),
            &PathCondition::Exists("/run/ready".into()),
        )
        .unwrap();
        assert!(exists
            .trigger
            .contents
            .contains("\nPathExists=/run/ready\n"));
        let modified = render_path_pair(
            &nightly_backup(),
            &PathCondition::Modified("/run/ready".into()),
        )
        .unwrap();
        assert!(modified
            .trigger
            .contents
            .contains("\nPathModified=/run/ready\n"));
    }

    #[test]
    fn hostile_program_path_is_escaped_in_execstart_only() {
        let mut run = nightly_backup();
        run.program = "/home/cam/x$HOME%y\"z\\w".into();
        let pair = render_timer_pair(&run, &TimerTrigger::Calendar("daily".into())).unwrap();
        assert!(pair.service.contents.contains(
            "ExecStart=\"/usr/bin/execute\" \"run\" \"/home/cam/x$$HOME%%y\\\"z\\\\w\"\n"
        ));
        // Every line of the service is still a single directive.
        assert_eq!(pair.service.contents.matches("ExecStart=").count(), 1);
    }

    #[test]
    fn hostile_description_doubles_percent_and_refuses_quotes_and_newlines() {
        assert_eq!(description_value("100% done").unwrap(), "100%% done");
        assert_eq!(
            description_value("$HOME stays literal").unwrap(),
            "$HOME stays literal"
        );
        assert!(description_value("Backup\nExecStart=/bin/sh").is_err());
        assert!(description_value("say \"hi\"").is_err());
        assert!(description_value("tail\\").is_err());
        assert!(description_value("").is_err());
        let mut run = nightly_backup();
        run.description = "Backup %n\nExecStart=/bin/sh".into();
        assert!(render_timer_pair(&run, &TimerTrigger::Calendar("daily".into())).is_err());
    }

    #[test]
    fn hostile_watched_path_is_escaped_as_a_single_value() {
        let pair = render_path_pair(
            &nightly_backup(),
            &PathCondition::Changed("/srv/in%box$HOME".into()),
        )
        .unwrap();
        // systemd expands %-specifiers in path values but not $VARS.
        assert!(pair
            .trigger
            .contents
            .contains("\nPathChanged=/srv/in%%box$HOME\n"));
        for hostile in [
            "/srv/inbox\nExecStart=/bin/sh",
            "/srv/inbox\0",
            "/srv/in\"box",
            "/srv/in\\box",
            "relative/inbox",
        ] {
            assert!(
                render_path_pair(&nightly_backup(), &PathCondition::Changed(hostile.into()))
                    .is_err(),
                "{hostile:?} must be refused"
            );
        }
    }

    #[test]
    fn hostile_calendar_expression_is_refused_before_it_reaches_the_file() {
        for hostile in [
            "daily\nExecStart=/bin/sh",
            "daily\r\n[Install]",
            "daily\0",
            "daily\tx",
            "%n",
            "*-*-* 03:00\\",
            "daily \"x\"",
            "",
        ] {
            assert!(
                render_timer_pair(&nightly_backup(), &TimerTrigger::Calendar(hostile.into()))
                    .is_err(),
                "{hostile:?} must be refused"
            );
        }
        // Calendar grammar is left to systemd-analyze: a malformed but safe
        // value is written through.
        let pair = render_timer_pair(
            &nightly_backup(),
            &TimerTrigger::Calendar("not a real spec".into()),
        )
        .unwrap();
        assert!(pair
            .trigger
            .contents
            .contains("OnCalendar=not a real spec\n"));
    }

    #[test]
    fn program_and_executable_must_be_absolute_and_control_free() {
        let mut run = nightly_backup();
        run.program = "backup.program".into();
        assert!(render_timer_pair(&run, &TimerTrigger::Calendar("daily".into())).is_err());
        run = nightly_backup();
        run.executable = "execute".into();
        assert!(render_timer_pair(&run, &TimerTrigger::Calendar("daily".into())).is_err());
        run = nightly_backup();
        run.program = "/home/cam/a\nExecStart=/bin/sh".into();
        assert!(render_timer_pair(&run, &TimerTrigger::Calendar("daily".into())).is_err());
        assert!(render_path_pair(&run, &PathCondition::Exists("/run/x".into())).is_err());
        run = nightly_backup();
        run.program = "/home/cam/a\0b".into();
        assert!(render_timer_pair(&run, &TimerTrigger::Calendar("daily".into())).is_err());
    }

    #[test]
    fn unit_names_follow_the_systemd_character_set() {
        let longest = "a".repeat(247);
        for valid in ["nightly-backup", "a.b_c:d", "Unit9", longest.as_str()] {
            assert!(validate_unit_name(valid).is_ok(), "{valid:?}");
        }
        let too_long = "a".repeat(248);
        for invalid in [
            "",
            ".hidden",
            "../escape",
            "a/b",
            "a b",
            "a\"b",
            "a%b",
            "a$b",
            "a\\b",
            "a\nb",
            "backup.service",
            "backup.timer",
            "backup.path",
            too_long.as_str(),
        ] {
            assert!(validate_unit_name(invalid).is_err(), "{invalid:?}");
        }
        let mut run = nightly_backup();
        run.name = "../evil".into();
        assert!(render_timer_pair(&run, &TimerTrigger::Calendar("daily".into())).is_err());
        assert!(render_path_pair(&run, &PathCondition::Exists("/run/x".into())).is_err());
    }

    #[test]
    fn ownership_marker_identifies_generated_files_only() {
        let pair =
            render_timer_pair(&nightly_backup(), &TimerTrigger::Calendar("daily".into())).unwrap();
        assert!(is_generated(&pair.trigger.contents));
        assert!(is_generated(&pair.service.contents));
        let path =
            render_path_pair(&nightly_backup(), &PathCondition::Exists("/run/x".into())).unwrap();
        assert!(is_generated(&path.trigger.contents));
        assert!(is_generated(&path.service.contents));
        // Windows line endings still carry the marker on the first line.
        assert!(is_generated(&pair.trigger.contents.replace('\n', "\r\n")));

        // Foreign files: a hand-written unit, an empty file, a marker that is
        // not the first line, a marker with extra text, and the review-only
        // header that the rendering for review uses.
        assert!(!is_generated("[Unit]\nDescription=mine\n"));
        assert!(!is_generated(""));
        assert!(!is_generated(
            "[Unit]\n# Generated by Execute. Do not edit by hand.\n"
        ));
        assert!(!is_generated(
            "# Generated by Execute. Do not edit by hand. (copied)\n[Unit]\n"
        ));
        assert!(!is_generated("# Generated for review. Save as x.service\n"));
    }

    fn nightly_files() -> Vec<UnitFile> {
        let pair =
            render_timer_pair(&nightly_backup(), &TimerTrigger::Calendar("daily".into())).unwrap();
        vec![pair.trigger, pair.service]
    }

    fn unit_dir_in(root: &Path) -> PathBuf {
        root.join("systemd").join("user")
    }

    fn real_write(path: &Path, bytes: &[u8]) -> std::result::Result<(), UnitWriteError> {
        write_unit_file(path, bytes)
    }

    #[test]
    fn user_unit_directory_prefers_xdg_then_home() {
        assert_eq!(
            user_unit_directory(Some("/xdg"), Some("/home/cam")).unwrap(),
            PathBuf::from("/xdg/systemd/user")
        );
        assert_eq!(
            user_unit_directory(None, Some("/home/cam")).unwrap(),
            PathBuf::from("/home/cam/.config/systemd/user")
        );
        assert!(user_unit_directory(None, None).is_err());
    }

    #[test]
    fn user_unit_directory_refuses_empty_or_relative_values() {
        assert!(user_unit_directory(Some(""), Some("/home/cam")).is_err());
        assert!(user_unit_directory(Some("config"), Some("/home/cam")).is_err());
        assert!(user_unit_directory(None, Some("")).is_err());
        assert!(user_unit_directory(None, Some("home/cam")).is_err());
    }

    #[test]
    fn install_creates_then_reports_unchanged_on_the_second_run() {
        let root = tempdir().unwrap();
        let dir = unit_dir_in(root.path());
        let files = nightly_files();

        let plan = plan_install(&dir, &files).unwrap();
        assert!(!plan.has_refusal());
        assert!(plan
            .files
            .iter()
            .all(|file| file.action == InstallAction::Create));
        let outcome = apply_install(&dir, &plan).unwrap();
        assert_eq!(
            outcome,
            InstallOutcome::Installed {
                changed: vec![
                    "nightly-backup.timer".into(),
                    "nightly-backup.service".into()
                ],
                unchanged: vec![],
                commands: vec![
                    argv(&["systemctl", "--user", "daemon-reload"]),
                    argv(&[
                        "systemctl",
                        "--user",
                        "enable",
                        "--now",
                        "nightly-backup.timer"
                    ]),
                ],
            }
        );
        assert_eq!(
            fs::read_to_string(dir.join("nightly-backup.timer")).unwrap(),
            files[0].contents
        );

        let again = plan_install(&dir, &files).unwrap();
        assert!(again
            .files
            .iter()
            .all(|file| file.action == InstallAction::Unchanged));
        let second = apply_install(&dir, &again).unwrap();
        assert!(second.is_installed());
        assert_eq!(
            second,
            InstallOutcome::Installed {
                changed: vec![],
                unchanged: vec![
                    "nightly-backup.timer".into(),
                    "nightly-backup.service".into()
                ],
                commands: outcome_commands(&outcome),
            }
        );
    }

    fn outcome_commands(outcome: &InstallOutcome) -> Vec<Vec<String>> {
        match outcome {
            InstallOutcome::Installed { commands, .. } => commands.clone(),
            InstallOutcome::RolledBack { .. } => panic!("expected an installed outcome"),
        }
    }

    #[test]
    fn install_replaces_a_generated_file_whose_contents_changed() {
        let root = tempdir().unwrap();
        let dir = unit_dir_in(root.path());
        fs::create_dir_all(&dir).unwrap();
        let old = format!("{GENERATED_MARKER}\n[Unit]\nDescription=old\n");
        fs::write(dir.join("nightly-backup.service"), &old).unwrap();

        let plan = plan_install(&dir, &nightly_files()).unwrap();
        let actions: Vec<&InstallAction> = plan.files.iter().map(|file| &file.action).collect();
        assert_eq!(
            actions,
            vec![&InstallAction::Create, &InstallAction::Replace]
        );
        let outcome = apply_install(&dir, &plan).unwrap();
        assert!(outcome.is_installed());
        assert_ne!(
            fs::read_to_string(dir.join("nightly-backup.service")).unwrap(),
            old
        );
    }

    #[test]
    fn foreign_file_refuses_overwrite_and_nothing_is_written() {
        let root = tempdir().unwrap();
        let dir = unit_dir_in(root.path());
        fs::create_dir_all(&dir).unwrap();
        let foreign = "[Unit]\nDescription=mine\n";
        fs::write(dir.join("nightly-backup.service"), foreign).unwrap();

        let plan = plan_install(&dir, &nightly_files()).unwrap();
        assert!(plan.has_refusal());
        assert_eq!(plan.files[0].action, InstallAction::Create);
        assert_eq!(
            plan.files[1].action,
            InstallAction::Refuse(
                "nightly-backup.service was not generated by Execute; refusing to overwrite it"
                    .into()
            )
        );
        let error = apply_install(&dir, &plan).unwrap_err().to_string();
        assert!(error.contains("nothing written"), "{error}");
        assert!(!dir.join("nightly-backup.timer").exists());
        assert_eq!(
            fs::read_to_string(dir.join("nightly-backup.service")).unwrap(),
            foreign
        );
    }

    #[test]
    fn apply_rechecks_the_disk_when_a_file_turns_foreign_after_planning() {
        let root = tempdir().unwrap();
        let dir = unit_dir_in(root.path());
        let plan = plan_install(&dir, &nightly_files()).unwrap();
        assert!(!plan.has_refusal());
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("nightly-backup.service"), "hand written\n").unwrap();

        let error = apply_install(&dir, &plan).unwrap_err().to_string();
        assert!(error.contains("nothing written"), "{error}");
        assert!(!dir.join("nightly-backup.timer").exists());
    }

    #[test]
    fn install_rolls_back_when_the_second_write_fails() {
        let root = tempdir().unwrap();
        let dir = unit_dir_in(root.path());
        let plan = plan_install(&dir, &nightly_files()).unwrap();
        let mut calls = 0;
        let mut second_fails = |path: &Path, bytes: &[u8]| {
            calls += 1;
            if calls == 2 {
                return Err(UnitWriteError {
                    published: false,
                    error: anyhow!("disk full"),
                });
            }
            real_write(path, bytes)
        };

        let outcome = apply_install_with(&dir, &plan, &mut second_fails).unwrap();
        assert_eq!(
            outcome,
            InstallOutcome::RolledBack {
                failed_file: "nightly-backup.service".into(),
                error: "disk full".into(),
                restored: vec![],
                removed: vec!["nightly-backup.timer".into()],
                rollback_errors: vec![],
            }
        );
        assert!(!dir.join("nightly-backup.timer").exists());
        assert!(!dir.join("nightly-backup.service").exists());
    }

    #[test]
    fn rollback_restores_a_replaced_file_to_its_previous_contents() {
        let root = tempdir().unwrap();
        let dir = unit_dir_in(root.path());
        fs::create_dir_all(&dir).unwrap();
        let old = format!("{GENERATED_MARKER}\n[Unit]\nDescription=old\n");
        fs::write(dir.join("nightly-backup.timer"), &old).unwrap();
        let plan = plan_install(&dir, &nightly_files()).unwrap();
        let mut calls = 0;
        let mut second_fails = |path: &Path, bytes: &[u8]| {
            calls += 1;
            if calls == 2 {
                return Err(UnitWriteError {
                    published: false,
                    error: anyhow!("disk full"),
                });
            }
            real_write(path, bytes)
        };

        let outcome = apply_install_with(&dir, &plan, &mut second_fails).unwrap();
        assert_eq!(
            outcome,
            InstallOutcome::RolledBack {
                failed_file: "nightly-backup.service".into(),
                error: "disk full".into(),
                restored: vec!["nightly-backup.timer".into()],
                removed: vec![],
                rollback_errors: vec![],
            }
        );
        assert_eq!(
            fs::read_to_string(dir.join("nightly-backup.timer")).unwrap(),
            old
        );
    }

    #[test]
    fn rollback_removes_a_file_published_before_its_flush_failed() {
        let root = tempdir().unwrap();
        let dir = unit_dir_in(root.path());
        let plan = plan_install(&dir, &nightly_files()).unwrap();
        let mut published_then_fails =
            |path: &Path, bytes: &[u8]| -> std::result::Result<(), UnitWriteError> {
                real_write(path, bytes)?;
                Err(UnitWriteError {
                    published: true,
                    error: anyhow!("flush failed"),
                })
            };

        let outcome = apply_install_with(&dir, &plan, &mut published_then_fails).unwrap();
        assert_eq!(
            outcome,
            InstallOutcome::RolledBack {
                failed_file: "nightly-backup.timer".into(),
                error: "flush failed".into(),
                restored: vec![],
                removed: vec!["nightly-backup.timer".into()],
                rollback_errors: vec![],
            }
        );
        assert!(!dir.join("nightly-backup.timer").exists());
    }

    #[test]
    fn apply_refuses_a_plan_made_for_another_directory() {
        let root = tempdir().unwrap();
        let plan = plan_install(&unit_dir_in(root.path()), &nightly_files()).unwrap();
        assert!(apply_install(&root.path().join("elsewhere"), &plan).is_err());
        assert!(!root.path().join("elsewhere").exists());
    }

    #[test]
    fn plan_install_rejects_names_that_escape_or_are_not_units() {
        let root = tempdir().unwrap();
        let dir = unit_dir_in(root.path());
        let body = format!("{GENERATED_MARKER}\n[Unit]\n");
        for name in [
            "../evil.service",
            "sub/x.service",
            "x\\y.service",
            "x.conf",
            "-x.timer",
            "x.timer.timer",
            ".service",
            "x.service.timer",
        ] {
            let file = UnitFile {
                file_name: name.into(),
                contents: body.clone(),
            };
            assert!(plan_install(&dir, &[file]).is_err(), "accepted {name}");
        }
    }

    #[test]
    fn plan_install_rejects_unmarked_contents_and_duplicate_names() {
        let root = tempdir().unwrap();
        let dir = unit_dir_in(root.path());
        let unmarked = UnitFile {
            file_name: "x.service".into(),
            contents: "[Unit]\n".into(),
        };
        assert!(plan_install(&dir, &[unmarked]).is_err());
        let marked = |name: &str| UnitFile {
            file_name: name.into(),
            contents: format!("{GENERATED_MARKER}\n"),
        };
        assert!(plan_install(&dir, &[marked("x.service"), marked("x.service")]).is_err());
    }

    #[test]
    fn uninstall_removes_exactly_the_named_generated_files_then_reports_absent() {
        let root = tempdir().unwrap();
        let dir = unit_dir_in(root.path());
        let plan = plan_install(&dir, &nightly_files()).unwrap();
        assert!(apply_install(&dir, &plan).unwrap().is_installed());
        fs::write(
            dir.join("other.timer"),
            format!("{GENERATED_MARKER}\n[Timer]\n"),
        )
        .unwrap();

        let names = ["nightly-backup.timer", "nightly-backup.service"];
        let first = plan_uninstall(&dir, &names).unwrap();
        assert!(!first.has_refusal());
        let removed = apply_uninstall(&dir, &first).unwrap();
        assert_eq!(
            removed,
            UninstallOutcome {
                removed: names.iter().map(|name| (*name).to_owned()).collect(),
                absent: vec![],
            }
        );
        assert!(!dir.join("nightly-backup.timer").exists());
        assert!(!dir.join("nightly-backup.service").exists());
        assert!(dir.join("other.timer").exists());

        let second_plan = plan_uninstall(&dir, &names).unwrap();
        assert!(second_plan
            .entries
            .iter()
            .all(|entry| entry.action == UninstallAction::Absent));
        let second = apply_uninstall(&dir, &second_plan).unwrap();
        assert_eq!(second.removed, Vec::<String>::new());
        assert_eq!(second.absent, names.map(str::to_owned).to_vec());
    }

    #[test]
    fn uninstall_refuses_a_foreign_file_and_removes_nothing() {
        let root = tempdir().unwrap();
        let dir = unit_dir_in(root.path());
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("mine.timer"),
            format!("{GENERATED_MARKER}\n[Timer]\n"),
        )
        .unwrap();
        fs::write(dir.join("mine.service"), "[Service]\n").unwrap();

        let plan = plan_uninstall(&dir, &["mine.timer", "mine.service"]).unwrap();
        assert!(plan.has_refusal());
        assert!(apply_uninstall(&dir, &plan).is_err());
        assert!(dir.join("mine.timer").exists());
        assert!(dir.join("mine.service").exists());
    }

    #[test]
    fn uninstall_never_removes_a_directory() {
        let root = tempdir().unwrap();
        let dir = unit_dir_in(root.path());
        fs::create_dir_all(dir.join("trap.service")).unwrap();
        let plan = plan_uninstall(&dir, &["trap.service"]).unwrap();
        assert_eq!(
            plan.entries[0].action,
            UninstallAction::Refuse(
                "trap.service is not a regular file; refusing to remove it".into()
            )
        );
        assert!(apply_uninstall(&dir, &plan).is_err());
        assert!(dir.join("trap.service").is_dir());
    }

    #[test]
    fn uninstall_plan_rejects_path_like_names() {
        let root = tempdir().unwrap();
        let dir = unit_dir_in(root.path());
        assert!(plan_uninstall(&dir, &["../x.timer"]).is_err());
        assert!(plan_uninstall(&dir, &["x.timer", "x.timer"]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn symbolic_links_are_refused_by_install_and_uninstall_and_never_followed() {
        let root = tempdir().unwrap();
        let dir = unit_dir_in(root.path());
        fs::create_dir_all(&dir).unwrap();
        let elsewhere = root.path().join("elsewhere.service");
        fs::write(&elsewhere, format!("{GENERATED_MARKER}\n[Service]\n")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, dir.join("nightly-backup.service")).unwrap();

        let install = plan_install(&dir, &nightly_files()).unwrap();
        assert_eq!(
            install.files[1].action,
            InstallAction::Refuse(
                "nightly-backup.service is a symbolic link; refusing to overwrite it".into()
            )
        );
        assert!(apply_install(&dir, &install).is_err());
        assert!(!dir.join("nightly-backup.timer").exists());

        let uninstall = plan_uninstall(&dir, &["nightly-backup.service"]).unwrap();
        assert!(uninstall.has_refusal());
        assert!(apply_uninstall(&dir, &uninstall).is_err());
        assert!(fs::symlink_metadata(dir.join("nightly-backup.service"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(elsewhere.exists());
    }

    #[cfg(unix)]
    #[test]
    fn installed_unit_files_are_mode_0644() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempdir().unwrap();
        let dir = unit_dir_in(root.path());
        let plan = plan_install(&dir, &nightly_files()).unwrap();
        assert!(apply_install(&dir, &plan).unwrap().is_installed());
        let mode = fs::metadata(dir.join("nightly-backup.timer"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o644);
    }

    #[test]
    fn undeclared_steps_fall_back_to_the_baseline_and_name_the_step() {
        let directory = tempdir().unwrap();
        let data = directory.path().join("data");
        fs::create_dir(&data).unwrap();
        let work = directory.path().join("work");
        fs::create_dir(&work).unwrap();
        let policy = crate::capabilities::CapabilityPolicy::from_json(
            &serde_json::json!({
                "version": 1,
                "deny_privileged": true,
                "applets": {
                    "writer": {
                        "capabilities": ["filesystem.write"],
                        "filesystem": { "write": [data.display().to_string()] }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let reasons = vec!["line 3: /opt/tool has no declared effects".to_owned()];
        let rendered = derived_hardening(Some(&policy), &work, &reasons).unwrap();

        assert!(
            rendered.contains("# baseline forced by: line 3: /opt/tool has no declared effects\n")
        );
        for directive in BASELINE_DIRECTIVES {
            assert!(
                rendered.lines().any(|line| line == *directive),
                "{directive}"
            );
        }
        assert!(!rendered.contains("NoNewPrivileges"));
        assert!(!rendered.contains("PrivateNetwork"));
        assert!(!rendered.contains("ProtectSystem"));
        assert!(!rendered.contains("ReadWritePaths"));
    }

    #[test]
    fn undeclared_reason_text_cannot_inject_a_directive() {
        let directory = tempdir().unwrap();
        let policy = crate::capabilities::CapabilityPolicy::from_json(
            &serde_json::json!({ "version": 1, "deny_privileged": true, "applets": {} })
                .to_string(),
        )
        .unwrap();
        let reasons = vec!["line 1: tool\nPrivateTmp=no".to_owned()];
        let rendered = derived_hardening(Some(&policy), directory.path(), &reasons).unwrap();

        assert!(!rendered.lines().any(|line| line == "PrivateTmp=no"));
        assert!(rendered.lines().any(|line| line == "PrivateTmp=yes"));
    }

    #[test]
    fn hardening_mode_none_emits_no_sandbox_lines() {
        assert_eq!(HardeningMode::parse("none").unwrap(), HardeningMode::Off);
        assert_eq!(
            HardeningMode::parse("baseline").unwrap(),
            HardeningMode::Baseline
        );
        assert!(HardeningMode::parse("strict").is_err());

        let directory = tempdir().unwrap();
        let workflow = directory.path().join("writer.program");
        fs::write(
            &workflow,
            "every 5 minutes\n  then encode \"body\" as json\n",
        )
        .unwrap();
        let working_directory = directory.path().join("work");
        fs::create_dir(&working_directory).unwrap();
        let policy_path = directory.path().join("policy.json");
        fs::write(
            &policy_path,
            serde_json::json!({ "version": 1, "deny_privileged": true, "applets": {} }).to_string(),
        )
        .unwrap();
        let executable = std::env::current_exe().unwrap();
        let inputs = BTreeMap::new();
        let arguments: Vec<String> = Vec::new();
        let request = WorkflowServiceRequest {
            format: ServiceFormat::Systemd,
            workflow_path: &workflow,
            executable: &executable,
            working_directory: &working_directory,
            manifest_directory: None,
            execution_mode: None,
            capability_policy: Some(&policy_path),
            data_flow_policy: None,
            child_environment_allowlist: None,
            answers_file: None,
            label: Some("com.example.writer"),
            inputs: &inputs,
            program_arguments: &arguments,
            persistent: false,
        };
        let registry = crate::manifest::Registry::default();
        let off =
            render_for_workflow_with_hardening(&request, &registry, HardeningMode::Off).unwrap();
        assert!(!off.contains("NoNewPrivileges"));
        assert!(!off.contains("PrivateTmp"));
        assert!(!off.contains("# derived"));

        let baseline =
            render_for_workflow_with_hardening(&request, &registry, HardeningMode::Baseline)
                .unwrap();
        assert!(baseline.contains("PrivateTmp=yes\n"));
        assert!(!baseline.contains("NoNewPrivileges"));
    }

    #[test]
    fn reliability_validator_rejects_invalid_dirs_and_bounds() {
        assert!(validate_checkpoint_dir(Path::new("relative/ckpt")).is_err());
        assert!(validate_checkpoint_dir(Path::new("/var/lib/ckpt/../escape")).is_err());
        assert!(validate_checkpoint_dir(Path::new("/var/lib/ckpt\nExecStart=/bin/sh")).is_err());
        assert!(validate_checkpoint_dir(Path::new("/var/lib/ckpt\0bad")).is_err());

        assert!(validate_systemd_directory_name("", "StateDirectory").is_err());
        assert!(validate_systemd_directory_name("/etc/evil", "StateDirectory").is_err());
        assert!(validate_systemd_directory_name("foo/", "StateDirectory").is_err());
        assert!(validate_systemd_directory_name("foo//bar", "StateDirectory").is_err());
        assert!(validate_systemd_directory_name("../escape", "StateDirectory").is_err());
        assert!(validate_systemd_directory_name("foo/../bar", "StateDirectory").is_err());
        assert!(validate_systemd_directory_name("foo bar", "StateDirectory").is_err());
        assert!(
            validate_systemd_directory_name("foo\nExecStart=/bin/sh", "StateDirectory").is_err()
        );
        assert!(validate_systemd_directory_name("%h/state", "StateDirectory").is_err());
        assert_eq!(
            validate_systemd_directory_name("execute/worker-1", "StateDirectory").unwrap(),
            "execute/worker-1"
        );

        let zero_watchdog = SystemdReliabilityOptions {
            watchdog_sec: Some(0),
            ..Default::default()
        };
        assert!(validate_reliability_options(ServiceFormat::Systemd, &zero_watchdog).is_err());
        let huge_watchdog = SystemdReliabilityOptions {
            watchdog_sec: Some(MAX_WATCHDOG_SEC + 1),
            ..Default::default()
        };
        assert!(validate_reliability_options(ServiceFormat::Systemd, &huge_watchdog).is_err());
        let valid_watchdog = SystemdReliabilityOptions {
            watchdog_sec: Some(30),
            ..Default::default()
        };
        assert!(validate_reliability_options(ServiceFormat::Systemd, &valid_watchdog).is_ok());
    }

    #[test]
    fn sd_notify_from_env_is_noop_when_unset_or_empty() {
        assert!(!sd_notify_from_env(None, NotifyState::Ready).unwrap());
        assert!(
            !sd_notify_from_env(Some(std::ffi::OsStr::new("")), NotifyState::Watchdog).unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn sd_notify_delivers_ready_watchdog_and_stopping_over_unix_datagram() {
        use std::os::unix::net::UnixDatagram;

        let directory = tempdir().unwrap();
        let socket_path = directory.path().join("notify.sock");
        let server = UnixDatagram::bind(&socket_path).unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let socket_str = socket_path.to_str().unwrap();

        for (state, expected) in [
            (NotifyState::Ready, "READY=1"),
            (NotifyState::Watchdog, "WATCHDOG=1"),
            (NotifyState::Stopping, "STOPPING=1"),
        ] {
            assert!(sd_notify_from_env(Some(socket_path.as_os_str()), state).unwrap());
            let mut buffer = [0u8; 64];
            let count = server.recv(&mut buffer).unwrap();
            assert_eq!(std::str::from_utf8(&buffer[..count]).unwrap(), expected);
        }

        assert!(sd_notify_socket("relative.sock", "READY=1").is_err());
        assert!(sd_notify_socket(socket_str, "").is_err());
        assert!(sd_notify_socket(socket_str, "READY=1\0BAD").is_err());
    }
}
