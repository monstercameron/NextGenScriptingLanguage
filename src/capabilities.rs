//! Opt-in applet grants and whole-program capability preflight.
//!
//! Without a configured policy Execute retains its historical trusted-process
//! behavior. Once a policy is installed, every invoked applet must have an
//! explicit canonical-name grant and a supported version-1 manifest contract.
//! A policy defaults native children to untrusted execution: an unavailable or
//! insufficient OS sandbox is a hard refusal. Trusted hosts can explicitly
//! select the historical declaration-only mode.

use crate::ast::{Program, Step, StepKind, Trigger, Value};
use crate::contracts::{AppletBackend, Sensitivity};
use crate::manifest::Registry;
use crate::security::{
    record_policy_decision, PolicyDecisionOutcome, PolicyDecisionReason, PolicyRisk, SensitivitySet,
};
use crate::ssrf;
use anyhow::{anyhow, bail, Context, Result};
use serde::de::{MapAccess, SeqAccess, Visitor};
use serde::Deserializer;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::Read;
use std::path::{Component, Path, PathBuf, Prefix};
use std::process::Command;

pub const CAPABILITY_POLICY_VERSION: u8 = 1;
const MAX_CAPABILITY_POLICY_BYTES: usize = 64 * 1024;

/// Host-selected execution mode. Policies select `Untrusted` by default;
/// an explicit `Trusted` selection never overrides `sandbox_required` grants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExecutionMode {
    Trusted,
    Untrusted,
}

impl ExecutionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Trusted => "trusted",
            Self::Untrusted => "untrusted",
        }
    }
}

pub fn execution_mode(registry: &Registry) -> ExecutionMode {
    registry
        .host_state::<Option<ExecutionMode>>()
        .unwrap_or_else(|| {
            if capability_policy_active(registry) {
                ExecutionMode::Untrusted
            } else {
                ExecutionMode::Trusted
            }
        })
}

/// Whether a capability policy was installed for this registry.
pub fn capability_policy_active(registry: &Registry) -> bool {
    registry.host_state::<Option<CapabilityPolicy>>().is_some()
}

/// Prospective enforcement for graph, screen and stream advisory renderers.
pub fn invocation_enforcement(
    registry: &Registry,
    call: &crate::ast::Invocation,
) -> Result<&'static str> {
    let manifest = registry.resolve_call(call)?;
    if manifest.builtin.is_some()
        || !matches!(
            manifest.execution_backend(),
            AppletBackend::Command | AppletBackend::JsonLinesWorker
        )
    {
        return Ok("host_managed");
    }
    let policy = registry.host_state::<Option<CapabilityPolicy>>();
    let grant = policy
        .as_ref()
        .as_ref()
        .and_then(|policy| policy.applets.get(&manifest.name));
    let required = execution_mode(registry) == ExecutionMode::Untrusted
        || grant.is_some_and(|grant| grant.sandbox_required);
    if !required {
        return Ok("declared_only");
    }
    if !cfg!(any(target_os = "linux", target_os = "macos"))
        || grant.is_none_or(|grant| {
            manifest.execution_contract().is_none_or(|contract| {
                validate_native_enforcement(grant, &contract.effects).is_err()
            })
        })
    {
        Ok("refused")
    } else {
        Ok("os_sandbox_required")
    }
}

/// A launch was withheld because OS confinement could not be guaranteed.
#[derive(Debug)]
pub struct SandboxRefused(pub String);

impl std::fmt::Display for SandboxRefused {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "required OS sandbox refused execution: {}",
            self.0
        )
    }
}

impl std::error::Error for SandboxRefused {}

fn sandbox_required(registry: &Registry, grant: &AppletGrant) -> bool {
    grant.sandbox_required || execution_mode(registry) == ExecutionMode::Untrusted
}

fn require_execution_policy(registry: &Registry) -> Result<()> {
    if registry.host_state::<Option<CapabilityPolicy>>().is_none()
        && execution_mode(registry) == ExecutionMode::Untrusted
    {
        // A missing policy under untrusted execution denies the run: record
        // it so a recorded run names the denial instead of failing silent.
        record_policy_decision(
            registry,
            "<workflow>",
            "execution.require_policy",
            None,
            PolicyRisk::High,
            PolicyDecisionOutcome::Denied,
            PolicyDecisionReason::MissingGrant,
        );
        return Err(
            SandboxRefused("untrusted execution requires a capability policy".into()).into(),
        );
    }
    Ok(())
}

/// Record a structural preflight denial that carries no policy material: the
/// subject names the applet (or `<workflow>`/host when there is none) and the
/// action names the refused operation. Identifiers are scrubbed by
/// `record_policy_decision`, so grants, paths and origins never reach the log.
fn record_preflight_denial(registry: &Registry, subject: &str, action: &str) {
    record_policy_decision(
        registry,
        subject,
        action,
        None,
        PolicyRisk::High,
        PolicyDecisionOutcome::Denied,
        PolicyDecisionReason::MissingGrant,
    );
}

/// Record an invalid-policy denial: the configured policy failed validation,
/// so the run is denied before any grant is consulted. The reason stays
/// `MissingGrant` because the decision enum carries no `InvalidPolicy`
/// variant; the validation detail stays in the returned error and never
/// reaches the persisted audit.
fn record_invalid_policy(registry: &Registry, subject: &str, action: &str) {
    record_preflight_denial(registry, subject, action);
}

fn validate_native_enforcement(grant: &AppletGrant, effects: &[String]) -> Result<()> {
    if !grant.network_origins.is_empty() {
        return Err(SandboxRefused(
            "cannot enforce network origin restrictions for native children".into(),
        )
        .into());
    }
    for effect in effects {
        if !matches!(
            effect.as_str(),
            "filesystem.read" | "filesystem.write" | "network.connect" | "process.exec"
        ) {
            return Err(SandboxRefused(format!(
                "cannot enforce declared native effect {effect:?}"
            ))
            .into());
        }
    }
    Ok(())
}

fn preflight_native_sandbox(grant: &AppletGrant, binary: &Path, cwd: &Path) -> Result<()> {
    crate::platform::sandbox::preflight(grant, binary, cwd)
        .map_err(|error| SandboxRefused(format!("{error:#}")).into())
}

fn declared_sandbox_grant(grant: &AppletGrant, effects: &[String]) -> AppletGrant {
    let mut enforced = grant.clone();
    if !effects.iter().any(|effect| effect == "filesystem.read") {
        enforced.filesystem.read.clear();
    }
    if !effects.iter().any(|effect| effect == "filesystem.write") {
        enforced.filesystem.write.clear();
    }
    enforced.network &= effects.iter().any(|effect| effect == "network.connect");
    enforced
}

#[cfg(test)]
mod execution_tests {
    use super::*;

    #[test]
    fn run_model_fixture_dir_is_set_cleared_and_refuses_empty() {
        let registry = Registry::default();
        assert!(run_model_fixture_dir(&registry).is_none());
        set_run_model_fixture_dir(&registry, Some("fixtures")).unwrap();
        assert_eq!(
            run_model_fixture_dir(&registry).as_deref(),
            Some("fixtures")
        );
        assert!(set_run_model_fixture_dir(&registry, Some("")).is_err());
        assert_eq!(
            run_model_fixture_dir(&registry).as_deref(),
            Some("fixtures")
        );
        set_run_model_fixture_dir(&registry, None).unwrap();
        assert!(run_model_fixture_dir(&registry).is_none());
    }

    #[test]
    fn model_argv_names_fixture_skips_act_on_list_values() {
        let argv = |parts: &[&str]| -> Vec<OsString> {
            parts.iter().copied().map(OsString::from).collect()
        };
        assert!(model_argv_names_fixture(&argv(&[
            "classify",
            "--question",
            "urgent?",
            "--labels",
            "urgent",
            "other",
            "--act-on",
            "urgent",
            "other",
            "--fixture",
            "call.json",
        ])));
        assert!(!model_argv_names_fixture(&argv(&[
            "classify",
            "--question",
            "urgent?",
            "--labels",
            "urgent",
            "other",
            "--act-on",
            "urgent",
            "other",
        ])));
    }

    #[cfg(all(not(target_arch = "wasm32"), feature = "model"))]
    fn budgeted_registry(text: &str) -> Registry {
        let registry = Registry::default();
        let budget =
            crate::models::RunModelBudget::new(crate::models::parse_model_budget(text).unwrap());
        set_run_model_budget(&registry, Some(budget));
        registry
    }

    #[cfg(all(not(target_arch = "wasm32"), feature = "model"))]
    fn classify_argv(max_tokens: Option<&str>) -> Vec<OsString> {
        let mut argv: Vec<OsString> = ["classify", "--provider", "jev", "--question", "urgent?"]
            .into_iter()
            .map(OsString::from)
            .collect();
        if let Some(max_tokens) = max_tokens {
            argv.push(OsString::from("--max-tokens"));
            argv.push(OsString::from(max_tokens));
        }
        argv
    }

    #[cfg(all(not(target_arch = "wasm32"), feature = "model"))]
    #[test]
    fn run_model_budget_is_set_cleared_and_absent_by_default() {
        let registry = Registry::default();
        assert!(run_model_budget(&registry).is_none());
        assert!(reserve_model_call(None, &classify_argv(None))
            .unwrap()
            .is_none());
        set_run_model_budget(
            &registry,
            Some(crate::models::RunModelBudget::new(
                crate::models::parse_model_budget("calls=2").unwrap(),
            )),
        );
        assert!(run_model_budget(&registry).is_some());
        set_run_model_budget(&registry, None);
        assert!(run_model_budget(&registry).is_none());
    }

    #[cfg(all(not(target_arch = "wasm32"), feature = "model"))]
    #[test]
    fn model_budget_refuses_the_third_call_before_any_spawn() {
        let registry = budgeted_registry("calls=2");
        let budget = run_model_budget(&registry).expect("budget is set");
        let mut spawned = 0;
        for _ in 0..2 {
            let reservation =
                reserve_model_call(Some(budget.as_ref()), &classify_argv(Some("100")))
                    .unwrap()
                    .expect("reserved");
            // Stands in for the spawn and the fixture replay of the helper.
            spawned += 1;
            budget.settle(
                reservation,
                model_call_outcome(Some(br#"{"usage":{"total_tokens":7}}"#)),
                std::time::Duration::from_millis(1),
            );
        }
        let error =
            reserve_model_call(Some(budget.as_ref()), &classify_argv(Some("100"))).unwrap_err();
        assert_eq!(crate::models::diagnostic(&error), "model_budget_exhausted");
        assert_eq!(spawned, 2);
        assert_eq!(budget.usage().calls, 2);
        assert_eq!(budget.usage().tokens, 14);
    }

    #[cfg(all(not(target_arch = "wasm32"), feature = "model"))]
    #[test]
    fn model_budget_spawn_failure_releases_its_reservation() {
        let budget = crate::models::RunModelBudget::new(
            crate::models::parse_model_budget("calls=1").unwrap(),
        );
        let reservation = reserve_model_call(Some(&budget), &classify_argv(Some("100")))
            .unwrap()
            .expect("reserved");
        // The spawn failed before any child existed, so the call is not counted.
        budget.release(reservation);
        assert_eq!(budget.usage(), crate::models::BudgetUsage::default());
        let retry = reserve_model_call(Some(&budget), &classify_argv(Some("100")))
            .unwrap()
            .expect("the released call frees the only slot");
        budget.settle(retry, model_call_outcome(None), std::time::Duration::ZERO);
    }

    #[cfg(all(not(target_arch = "wasm32"), feature = "model"))]
    #[test]
    fn model_budget_settles_reported_usage_and_keeps_uncertain_reservations() {
        let budget = crate::models::RunModelBudget::new(
            crate::models::parse_model_budget("calls=5,tokens=1000").unwrap(),
        );
        let reported = reserve_model_call(Some(&budget), &classify_argv(Some("100")))
            .unwrap()
            .expect("reserved");
        budget.settle(
            reported,
            model_call_outcome(Some(br#"{"usage":{"total_tokens":7}}"#)),
            std::time::Duration::from_millis(3),
        );
        assert_eq!(budget.usage().tokens, 7);
        // No --max-tokens: the helper default of 512 is reserved, then kept whole
        // because the outcome is a timeout.
        let timed_out = reserve_model_call(Some(&budget), &classify_argv(None))
            .unwrap()
            .expect("reserved");
        budget.settle(
            timed_out,
            model_call_outcome(None),
            std::time::Duration::ZERO,
        );
        assert_eq!(budget.usage().calls, 2);
        assert_eq!(budget.usage().tokens, 519);
        assert_eq!(
            model_call_outcome(Some(b"not json")),
            crate::models::CallOutcome::Uncertain
        );
        assert_eq!(
            model_call_outcome(Some(br#"{"text":"no usage"}"#)),
            crate::models::CallOutcome::Uncertain
        );
    }

    /// Five `for each` items, each taking a lease before its (injected) spawn.
    /// Returns the items that started, the refusals by diagnostic, and the usage.
    #[cfg(all(not(target_arch = "wasm32"), feature = "model"))]
    fn run_five_items(text: &str) -> (Vec<usize>, Vec<String>, crate::models::BudgetUsage) {
        let registry = budgeted_registry(text);
        let hold = hold_model_budget(&registry, true);
        let mut started = Vec::new();
        let mut refused = Vec::new();
        for item in 0..5 {
            match begin_model_call(&hold, true, || classify_argv(Some("100"))) {
                Ok(Some(lease)) => {
                    let (spawned, lease) = lease.spawn(|| Ok::<usize, std::io::Error>(item));
                    started.push(spawned.expect("the injected spawn succeeds"));
                    if let Some(lease) = lease {
                        lease.settle(Some(br#"{"usage":{"total_tokens":7}}"#));
                    }
                }
                Ok(None) => panic!("a budgeted model stage always takes a lease"),
                Err(error) => refused.push(crate::models::diagnostic(&error)),
            }
        }
        let usage = hold.as_deref().expect("budget is held").usage();
        (started, refused, usage)
    }

    #[cfg(all(not(target_arch = "wasm32"), feature = "model"))]
    #[test]
    fn model_lease_runs_three_of_five_items_under_calls_three() {
        let (started, refused, usage) = run_five_items("calls=3");
        assert_eq!(started, vec![0, 1, 2]);
        assert_eq!(refused, vec!["model_budget_exhausted"; 2]);
        assert_eq!((usage.calls, usage.tokens), (3, 21));
    }

    #[cfg(all(not(target_arch = "wasm32"), feature = "model"))]
    #[test]
    fn model_lease_with_a_larger_budget_runs_all_five_items() {
        let (started, refused, usage) = run_five_items("calls=10");
        assert_eq!(started, vec![0, 1, 2, 3, 4]);
        assert!(refused.is_empty());
        assert_eq!((usage.calls, usage.tokens), (5, 35));
    }

    #[cfg(all(not(target_arch = "wasm32"), feature = "model"))]
    #[test]
    fn model_lease_failed_spawn_consumes_no_call() {
        let registry = budgeted_registry("calls=1");
        let hold = hold_model_budget(&registry, true);
        let lease = begin_model_call(&hold, true, || classify_argv(Some("100")))
            .unwrap()
            .expect("leased");
        let (spawned, lease) = lease.spawn(|| Err::<(), _>(std::io::Error::other("no such file")));
        assert!(spawned.is_err());
        assert!(lease.is_none());
        assert_eq!(
            hold.as_deref().expect("budget is held").usage(),
            crate::models::BudgetUsage::default()
        );
        // The released call frees the only slot for the next attempt.
        let lease = begin_model_call(&hold, true, || classify_argv(None))
            .unwrap()
            .expect("leased");
        let (spawned, lease) = lease.spawn(|| Ok::<(), std::io::Error>(()));
        assert!(spawned.is_ok());
        lease.expect("spawned").settle(None);
        assert_eq!(hold.as_deref().expect("budget is held").usage().calls, 1);
    }

    #[cfg(all(not(target_arch = "wasm32"), feature = "model"))]
    #[test]
    fn model_lease_dropped_unsettled_keeps_its_reservation_as_uncertain() {
        let registry = budgeted_registry("calls=5,tokens=1000");
        let hold = hold_model_budget(&registry, true);
        let lease = begin_model_call(&hold, true, || classify_argv(None))
            .unwrap()
            .expect("leased");
        let (spawned, lease) = lease.spawn(|| Ok::<(), std::io::Error>(()));
        assert!(spawned.is_ok());
        // A timeout or a failed wait drops the lease without a result.
        drop(lease);
        let usage = hold.as_deref().expect("budget is held").usage();
        assert_eq!((usage.calls, usage.tokens), (1, 512));
    }

    #[cfg(all(not(target_arch = "wasm32"), feature = "model"))]
    #[test]
    fn model_lease_without_a_budget_or_a_model_stage_takes_nothing() {
        let registry = Registry::default();
        let hold = hold_model_budget(&registry, true);
        let mut read = false;
        let lease = begin_model_call(&hold, true, || {
            read = true;
            classify_argv(None)
        })
        .unwrap();
        assert!(lease.is_none());
        assert!(!read);
        // A budget never leases a stage that is not an `@execute-model` call.
        let budgeted = budgeted_registry("calls=1");
        let hold = hold_model_budget(&budgeted, false);
        assert!(hold.is_none());
        let hold = hold_model_budget(&budgeted, true);
        assert!(begin_model_call(&hold, false, || classify_argv(None))
            .unwrap()
            .is_none());
    }

    #[cfg(all(not(target_arch = "wasm32"), feature = "model"))]
    #[test]
    fn model_lease_parallel_calls_share_one_budget() {
        let registry = budgeted_registry("calls=3");
        let hold = hold_model_budget(&registry, true);
        let granted: usize = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        // A dropped lease keeps its reservation, so each grant is one call.
                        usize::from(
                            begin_model_call(&hold, true, || classify_argv(Some("1")))
                                .ok()
                                .flatten()
                                .is_some(),
                        )
                    })
                })
                .collect();
            workers
                .into_iter()
                .map(|worker| worker.join().expect("worker finished"))
                .sum()
        });
        assert_eq!(granted, 3);
        assert_eq!(hold.as_deref().expect("budget is held").usage().calls, 3);
    }

    fn grant() -> AppletGrant {
        AppletGrant {
            capabilities: BTreeSet::from([
                "process.exec".into(),
                "filesystem.read".into(),
                "filesystem.write".into(),
                "network.connect".into(),
            ]),
            binary_sha256: None,
            environment: BTreeSet::new(),
            filesystem: FilesystemGrant {
                read: vec!["read".into()],
                write: vec!["write".into()],
            },
            network: true,
            network_origins: BTreeSet::new(),
            sandbox_required: false,
            resource_limits: None,
        }
    }

    #[test]
    fn sandbox_authority_is_intersection_of_policy_and_declared_effects() {
        let original = grant();
        let enforced = declared_sandbox_grant(&original, &[]);
        assert!(enforced.filesystem.read.is_empty());
        assert!(enforced.filesystem.write.is_empty());
        assert!(!enforced.network);
        let enforced = declared_sandbox_grant(&original, &["filesystem.read".into()]);
        assert_eq!(enforced.filesystem.read, original.filesystem.read);
        assert!(enforced.filesystem.write.is_empty());
        assert!(!enforced.network);
        assert!(original.network, "the policy itself must not be changed");
    }

    #[test]
    fn fuzz_hook_capability_policy_accepts_valid_and_rejects_bad_input() {
        let valid = br#"{"version":1,"applets":{"fs.cat":{"capabilities":["filesystem.read"],"filesystem":{"read":["data"]}}}}"#;
        let policy = fuzz_parse_capability_policy(valid).unwrap();
        assert_eq!(policy.applets.len(), 1);
        assert!(fuzz_parse_capability_policy(b"not json").is_err());
        let widened = br#"{"version":1,"applets":{"fs.cat":{"capabilities":["filesystem.read"],"network":true}}}"#;
        assert!(fuzz_parse_capability_policy(widened).is_err());
    }

    #[test]
    fn native_effects_without_an_enforcement_mechanism_are_typed_refusals() {
        let error = validate_native_enforcement(&grant(), &["account.delete".into()]).unwrap_err();
        assert!(error.downcast_ref::<SandboxRefused>().is_some());
        assert!(error.to_string().contains("account.delete"));
    }

    #[test]
    fn confirmed_binding_refuses_a_swapped_binary_before_spawn() {
        let directory = tempfile::tempdir().unwrap();
        let tool = directory.path().join("tool");
        std::fs::write(&tool, b"reviewed bytes").unwrap();
        let digest = sha256_file(&tool).unwrap();
        let canonical = std::fs::canonicalize(&tool).unwrap();
        let settings = serde_json::json!({
            "executables": {
                "tool@line:1": {
                    "path": canonical.to_string_lossy(),
                    "sha256": digest,
                },
            },
        });
        let confirmed = confirmed_executables_from_settings(&settings).unwrap();
        let registry = crate::manifest::Registry::from_sources(&[] as &[String]).unwrap();
        registry.set_host_state(Some(confirmed));
        let cwd = crate::working_dir::WorkingDirectory::plain(directory.path().to_path_buf());

        // The reviewed bytes build a command through the real spawn path.
        command_for(&tool, ["--version"], &registry, "tool", &cwd).unwrap();

        // A binary swapped after the review never reaches a Command.
        std::fs::write(&tool, b"swapped bytes").unwrap();
        let error = command_for(&tool, ["--version"], &registry, "tool", &cwd).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("changed after the confirmed review"),
            "{error:?}"
        );

        // An executable the review never saw fails closed too.
        let other = directory.path().join("other");
        std::fs::write(&other, b"unreviewed bytes").unwrap();
        let error = command_for(&other, ["--version"], &registry, "other", &cwd).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("was not part of the confirmed review"),
            "{error:?}"
        );

        // Runs without `--confirm` install no pinning and skip the check.
        let plain = crate::manifest::Registry::from_sources(&[] as &[String]).unwrap();
        command_for(&tool, ["--version"], &plain, "tool", &cwd).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn confirmed_launch_pins_the_reviewed_inode_through_exec() {
        // The swap lands after the spawn command is built (the hash has
        // already passed), so only holding the verified descriptor through
        // `exec` can keep the swapped bytes from running.
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let tool = directory.path().join("tool");
        let reviewed = b"#!/bin/sh\necho reviewed\n";
        let swapped = b"#!/bin/sh\necho swapped\n";
        std::fs::write(&tool, reviewed).unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o700)).unwrap();
        let digest = sha256_file(&tool).unwrap();
        let canonical = std::fs::canonicalize(&tool).unwrap();
        let settings = serde_json::json!({
            "executables": {
                "tool@line:1": {
                    "path": canonical.to_string_lossy(),
                    "sha256": digest,
                },
            },
        });
        let confirmed = confirmed_executables_from_settings(&settings).unwrap();
        let registry = crate::manifest::Registry::from_sources(&[] as &[String]).unwrap();
        registry.set_host_state(Some(confirmed));
        let cwd = crate::working_dir::WorkingDirectory::plain(directory.path().to_path_buf());

        // Replacing the pathname with a different inode after the command
        // is built still runs the reviewed inode, never the replacement.
        let mut command = command_for(&tool, ["ignored"], &registry, "tool", &cwd).unwrap();
        command.stdout(std::process::Stdio::piped());
        let replacement = directory.path().join("replacement");
        std::fs::write(&replacement, swapped).unwrap();
        std::fs::set_permissions(&replacement, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::rename(&replacement, &tool).unwrap();
        let output = command.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, b"reviewed\n");

        // Rewriting the reviewed inode in place after the command is built
        // fails the spawn instead of running the rewritten bytes.
        std::fs::write(&tool, reviewed).unwrap();
        let mut command = command_for(&tool, ["ignored"], &registry, "tool", &cwd).unwrap();
        command.stdout(std::process::Stdio::piped());
        std::fs::write(&tool, swapped).unwrap();
        // The pre-exec hook refuses the rewritten inode. std reports a hook
        // error to the parent as a bare errno, so the refusal is asserted by
        // outcome: the spawn fails and the swapped bytes never run.
        let result = command.output();
        assert!(
            result.is_err(),
            "rewritten reviewed inode must refuse the spawn"
        );
    }

    #[test]
    fn confirmed_binding_rejects_a_review_without_executable_identities() {
        let error = confirmed_executables_from_settings(&serde_json::json!({})).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("missing its executable identities"),
            "{error:?}"
        );
    }

    #[test]
    fn relative_host_filesystem_grant_roots_are_refused_and_absolute_roots_still_authorize() {
        let error = CapabilityPolicy::from_json(
            r#"{"version":1,"host":{"capabilities":["filesystem.read"],"filesystem":{"read":["out"]}},"applets":{}}"#,
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("absolute"), "{error:#}");
        let error = CapabilityPolicy::from_json(
            r#"{"version":1,"host":{"capabilities":["filesystem.write"],"filesystem":{"write":["out"]}},"applets":{}}"#,
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("absolute"), "{error:#}");

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("allowed");
        std::fs::create_dir(&root).unwrap();
        let registry = crate::manifest::Registry::from_sources(&[] as &[String]).unwrap();
        registry.set_host_state(Some(CapabilityPolicy {
            version: CAPABILITY_POLICY_VERSION,
            applets: BTreeMap::new(),
            host: Some(HostGrant {
                capabilities: BTreeSet::from(["filesystem.read".into()]),
                filesystem: FilesystemGrant {
                    read: vec![root.clone()],
                    write: Vec::new(),
                },
            }),
            host_environment: BTreeSet::new(),
            deny_privileged: false,
            allow_wrappers: BTreeSet::new(),
        }));
        authorize_host_path(
            &registry,
            &root.join("inside.txt"),
            HostAccess::Read,
            directory.path(),
        )
        .unwrap();
    }

    #[test]
    fn native_origin_restrictions_are_typed_refusals_even_with_broad_network_access() {
        let mut restricted = grant();
        restricted
            .network_origins
            .insert("https://example.test".into());
        let error =
            validate_native_enforcement(&restricted, &["network.connect".into()]).unwrap_err();
        assert!(error.downcast_ref::<SandboxRefused>().is_some());
        assert!(error.to_string().contains("network origin"));
    }
}

#[cfg(all(test, unix))]
mod resource_limit_tests {
    use super::*;

    fn plain_grant() -> AppletGrant {
        AppletGrant {
            capabilities: BTreeSet::from(["process.exec".into()]),
            binary_sha256: None,
            environment: BTreeSet::new(),
            filesystem: FilesystemGrant::default(),
            network: false,
            network_origins: BTreeSet::new(),
            sandbox_required: false,
            resource_limits: None,
        }
    }

    /// The current hard ceiling for `which`, or `u64::MAX` when the kernel
    /// does not report one. Shared by the default-clamping tests so they
    /// stay green in constrained containers too.
    fn hard(which: BoundedResource) -> u64 {
        get_hard_limit(which).unwrap_or(u64::MAX)
    }

    fn untrusted_registry(grant: AppletGrant) -> Registry {
        let registry = Registry::from_sources(&[serde_json::json!({
            "name": "fixture", "binary": "fixture", "arguments": [],
            "contract": {"version": 1},
        })
        .to_string()])
        .unwrap();
        let policy = CapabilityPolicy {
            version: CAPABILITY_POLICY_VERSION,
            applets: BTreeMap::from([("fixture".to_owned(), grant)]),
            host: None,
            host_environment: BTreeSet::new(),
            deny_privileged: false,
            allow_wrappers: BTreeSet::new(),
        };
        registry.set_host_state(Some(policy));
        registry
    }

    fn grant_with(limits: ResourceLimits) -> AppletGrant {
        AppletGrant {
            capabilities: BTreeSet::from(["process.exec".into()]),
            binary_sha256: None,
            environment: BTreeSet::new(),
            filesystem: FilesystemGrant::default(),
            network: false,
            network_origins: BTreeSet::new(),
            sandbox_required: false,
            resource_limits: Some(limits),
        }
    }

    #[test]
    fn untrusted_mode_defaults_every_knob_to_a_finite_bound() {
        let registry = untrusted_registry(plain_grant());
        let grant = registry
            .host_state::<Option<CapabilityPolicy>>()
            .as_ref()
            .as_ref()
            .unwrap()
            .applets["fixture"]
            .clone();
        let limits = resolve_resource_limits(&registry, "fixture", &grant)
            .expect("defaults resolve")
            .expect("untrusted mode always bounds");
        // Defaults clamp to the inherited hard ceiling, which is infinite
        // for every knob on ordinary developer and CI machines.
        assert_eq!(
            limits.cpu_secs,
            Some(DEFAULT_CPU_SECS.min(hard(BoundedResource::Cpu)))
        );
        assert_eq!(
            limits.address_space_bytes,
            if cfg!(target_os = "macos") {
                None
            } else {
                Some(
                    (DEFAULT_ADDRESS_SPACE_MB * BYTES_PER_MIB)
                        .min(hard(BoundedResource::AddressSpace)),
                )
            }
        );
        assert_eq!(
            limits.file_size_bytes,
            Some((DEFAULT_FILE_SIZE_MB * BYTES_PER_MIB).min(hard(BoundedResource::FileSize)))
        );
        assert_eq!(
            limits.max_processes,
            Some(DEFAULT_MAX_PROCESSES.min(hard(BoundedResource::MaxProcesses)))
        );
        assert_eq!(
            limits.open_files,
            Some(DEFAULT_OPEN_FILES.min(hard(BoundedResource::OpenFiles)))
        );
    }

    #[test]
    fn trusted_mode_stays_unbounded_unless_the_policy_asks() {
        let registry = untrusted_registry(plain_grant());
        registry.set_host_state(Some(ExecutionMode::Trusted));
        let grant = registry
            .host_state::<Option<CapabilityPolicy>>()
            .as_ref()
            .as_ref()
            .unwrap()
            .applets["fixture"]
            .clone();
        assert!(resolve_resource_limits(&registry, "fixture", &grant)
            .unwrap()
            .is_none());
        let asked = grant_with(ResourceLimits {
            cpu_secs: Some(7),
            ..ResourceLimits::default()
        });
        let limits = resolve_resource_limits(&registry, "fixture", &asked)
            .unwrap()
            .expect("explicit bounds apply in trusted mode");
        assert_eq!(limits.cpu_secs, Some(7));
        assert!(limits.address_space_bytes.is_none());
        assert!(limits.file_size_bytes.is_none());
        assert!(limits.max_processes.is_none());
        assert!(limits.open_files.is_none());
    }

    #[test]
    fn explicit_bounds_win_over_defaults_in_untrusted_mode() {
        let registry = untrusted_registry(grant_with(ResourceLimits {
            cpu_secs: Some(7),
            file_size_mb: Some(1),
            ..ResourceLimits::default()
        }));
        let grant = registry
            .host_state::<Option<CapabilityPolicy>>()
            .as_ref()
            .as_ref()
            .unwrap()
            .applets["fixture"]
            .clone();
        let limits = resolve_resource_limits(&registry, "fixture", &grant)
            .unwrap()
            .expect("explicit bounds resolve");
        assert_eq!(limits.cpu_secs, Some(7));
        assert_eq!(limits.file_size_bytes, Some(BYTES_PER_MIB));
        assert_eq!(
            limits.max_processes,
            Some(DEFAULT_MAX_PROCESSES.min(hard(BoundedResource::MaxProcesses)))
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_explicit_address_space_bounds_refuse() {
        let registry = untrusted_registry(grant_with(ResourceLimits {
            address_space_mb: Some(64),
            ..ResourceLimits::default()
        }));
        let grant = registry
            .host_state::<Option<CapabilityPolicy>>()
            .as_ref()
            .as_ref()
            .unwrap()
            .applets["fixture"]
            .clone();
        let error = resolve_resource_limits(&registry, "fixture", &grant).unwrap_err();
        assert!(error.downcast_ref::<SandboxRefused>().is_some());
        assert!(error.to_string().contains("macOS"));
    }

    /// The current virtual size of this test process, so the child below can
    /// install a bound just above present usage. Adaptive: no hardcoded
    /// megabyte guess that a debug build could exceed.
    #[cfg(target_os = "linux")]
    fn own_virtual_bytes() -> u64 {
        let stat = std::fs::read_to_string("/proc/self/stat").expect("Linux reports stat");
        let after_comm = stat.rsplit(')').next().expect("stat holds a comm field");
        after_comm
            .split_whitespace()
            .nth(20)
            .expect("stat holds vsize")
            .parse()
            .expect("vsize parses")
    }

    /// The installer runs between fork and exec in production; exercise that
    /// exact function in a forked child. The child performs only
    /// async-signal-safe calls before `_exit`, so forking the multithreaded
    /// test runner is safe here.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_address_space_bound_bites_before_exec() {
        const HEADROOM: u64 = 256 * 1024 * 1024;
        const SMALL: libc::size_t = 64 * 1024 * 1024;
        const BIG: libc::size_t = 4 * 1024 * 1024 * 1024;
        let usage = own_virtual_bytes();
        let limits = ChildResourceLimits {
            cpu_secs: None,
            address_space_bytes: Some(usage + HEADROOM),
            file_size_bytes: None,
            max_processes: None,
            open_files: None,
        };
        // SAFETY: the child below calls only `install_child_resource_limits`,
        // `mmap` and `_exit` before exiting; no allocator or lock state from
        // the test runner is touched.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork for the rlimit installer test");
        if pid == 0 {
            let mut code = 40;
            if install_child_resource_limits(&limits).is_ok() {
                code = 41;
                // SAFETY: anonymous private mapping with no file backing; the
                // length and protections are valid for `mmap`.
                let small = unsafe {
                    libc::mmap(
                        std::ptr::null_mut(),
                        SMALL,
                        libc::PROT_READ | libc::PROT_WRITE,
                        libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                        -1,
                        0,
                    )
                };
                if small != libc::MAP_FAILED {
                    // SAFETY: `small` is the mapping just returned, with the
                    // same length it was created with.
                    unsafe { libc::munmap(small, SMALL) };
                    // SAFETY: as for the small mapping, with a length far past
                    // the installed bound.
                    let big = unsafe {
                        libc::mmap(
                            std::ptr::null_mut(),
                            BIG,
                            libc::PROT_READ | libc::PROT_WRITE,
                            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                            -1,
                            0,
                        )
                    };
                    code = if big == libc::MAP_FAILED { 42 } else { 43 };
                }
            }
            // SAFETY: `_exit` terminates the forked child immediately without
            // running destructors or touching runner state.
            unsafe { libc::_exit(code) };
        }
        let mut status = 0;
        loop {
            // SAFETY: `status` is a live integer and `pid` is our direct
            // child; retry on signal interruption.
            let waited = unsafe { libc::waitpid(pid, &mut status, 0) };
            if waited == pid {
                break;
            }
            assert!(
                waited == -1
                    && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted,
                "waiting for the rlimit installer child"
            );
        }
        assert!(
            libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 42,
            "the 64MiB mapping must succeed and the 4GiB mapping must fail under the bound (status {status})"
        );
    }
}

/// Add truthful prospective enforcement to a static plan, without probing or
/// launching a child. `os_sandbox_required` is a requirement, not a claim that
/// an OS facility has already been installed by explain/what-if.
pub fn annotate_enforcement(plan: &mut serde_json::Value, registry: &Registry) {
    plan["execution_mode"] = execution_mode(registry).as_str().into();
    let Some(steps) = plan["steps"].as_array_mut() else {
        return;
    };
    let policy = registry.host_state::<Option<CapabilityPolicy>>();
    for step in steps {
        let native = step["process"] == true;
        let grant = step["applet"]
            .as_str()
            .and_then(|name| policy.as_ref().as_ref()?.applets.get(name));
        let effects: Vec<String> = step["effects"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|effect| effect.as_str().map(str::to_owned))
            .collect();
        let required = native
            && (execution_mode(registry) == ExecutionMode::Untrusted
                || grant.is_some_and(|grant| grant.sandbox_required));
        step["enforcement"] = if required {
            if !cfg!(any(target_os = "linux", target_os = "macos"))
                || grant.is_none_or(|grant| validate_native_enforcement(grant, &effects).is_err())
            {
                "refused"
            } else {
                "os_sandbox_required"
            }
        } else if native {
            "declared_only"
        } else {
            "host_managed"
        }
        .into();
    }
}

/// Strict opt-in allowlist. A missing policy is represented by
/// `Registry::host_state::<Option<CapabilityPolicy>>() == None`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapabilityPolicy {
    pub version: u8,
    #[serde(default)]
    pub applets: BTreeMap<String, AppletGrant>,
    /// Permissions for host-language file operations such as `Read`, `Save`,
    /// and `UseFolder`. These actions have no applet subject and must not
    /// inherit authority from an unrelated applet.
    #[serde(default)]
    pub host: Option<HostGrant>,
    /// Host environment variables workflow inputs may read with from environment.
    /// Empty by default so programs cannot inspect ambient secrets under a policy.
    #[serde(default)]
    pub host_environment: BTreeSet<String>,
    /// Refuse privileged steps before any effect: every privilege elevator, and every
    /// wrapper or shell that is not named in `allow_wrappers`. See `privilege`.
    #[serde(default)]
    pub deny_privileged: bool,
    /// Wrapper and shell names (for example `env`) that may run under
    /// `deny_privileged`. Elevators cannot be allowed.
    #[serde(default)]
    pub allow_wrappers: BTreeSet<String>,
}

/// Refuse a command launch that the policy's `deny_privileged` forbids. This runs in
/// `command_for`, before any `Command` is built, so every spawn path that builds its
/// process through it is covered. The executable is classified by each manifest binary
/// name in `binary_names` and by the path it would actually run, both as written and
/// canonicalized, so a link to an elevator is still an elevator. Fails closed: a name
/// that cannot be resolved is still classified by its name.
pub fn check_privileged_launch(
    registry: &Registry,
    binary_names: &[&str],
    resolved: &Path,
) -> Result<()> {
    let configured = registry.host_state::<Option<CapabilityPolicy>>();
    let Some(policy) = configured.as_ref() else {
        // Without a policy the launch is allowed, and the audit says so
        // explicitly instead of staying silent about the unchecked launch.
        let shown = binary_names.first().copied().unwrap_or("host");
        record_policy_decision(
            registry,
            shown,
            "privilege.elevate",
            None,
            PolicyRisk::Low,
            PolicyDecisionOutcome::Approved,
            PolicyDecisionReason::NoPolicyConfigured,
        );
        return Ok(());
    };
    let shown = binary_names
        .first()
        .map(|name| (*name).to_owned())
        .unwrap_or_else(|| resolved.display().to_string());
    if !policy.deny_privileged {
        // The policy allows privileged steps, so the launch is approved — and
        // the audit says so instead of staying silent about the unchecked
        // launch.
        record_policy_decision(
            registry,
            shown.as_str(),
            "privilege.elevate",
            None,
            PolicyRisk::Low,
            PolicyDecisionOutcome::Approved,
            PolicyDecisionReason::PolicyMatched,
        );
        return Ok(());
    }
    let mut names: Vec<String> = binary_names.iter().map(|name| (*name).to_owned()).collect();
    names.push(resolved.display().to_string());
    if let Ok(canonical) = std::fs::canonicalize(resolved) {
        names.push(canonical.display().to_string());
    }
    let binary = shown.as_str();
    for name in &names {
        match crate::privilege::classify_names([name.as_str()]) {
            crate::privilege::Privilege::Elevator => {
                record_policy_decision(
                    registry,
                    binary,
                    "privilege.elevate",
                    None,
                    PolicyRisk::High,
                    PolicyDecisionOutcome::Denied,
                    PolicyDecisionReason::MissingGrant,
                );
                bail!(
                    "capability policy denies privileged steps: {binary:?} runs through the privilege elevator {name:?}"
                );
            }
            crate::privilege::Privilege::Wrapper => {
                let allowed = crate::privilege::normalized_name(name)
                    .is_some_and(|normalized| policy.allow_wrappers.contains(&normalized));
                if !allowed {
                    record_policy_decision(
                        registry,
                        binary,
                        "privilege.wrapper",
                        None,
                        PolicyRisk::High,
                        PolicyDecisionOutcome::Denied,
                        PolicyDecisionReason::MissingGrant,
                    );
                    bail!(
                        "capability policy denies privileged steps: {binary:?} is a command launcher that can run another program ({name:?}); list it in allow_wrappers to permit it"
                    );
                }
            }
            crate::privilege::Privilege::Standard => {}
        }
    }
    Ok(())
}

/// Per-applet permissions. Native filesystem/network access requires OS
/// confinement in untrusted mode or when `sandbox_required` is true.
/// Path grants also gate host-managed file
/// operations and remote-origin grants are checked by remote dispatch.
/// Environment filtering is applied whenever a policy is active.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppletGrant {
    #[serde(default)]
    pub capabilities: BTreeSet<String>,
    #[serde(default)]
    pub binary_sha256: Option<String>,
    #[serde(default)]
    pub environment: BTreeSet<String>,
    #[serde(default)]
    pub filesystem: FilesystemGrant,
    #[serde(default)]
    pub network: bool,
    /// Exact canonical HTTP(S) origins for host-managed remote applets and for
    /// custom `@execute-model` endpoints. An empty set with `network: true` is
    /// an explicit broad network grant.
    #[serde(default)]
    pub network_origins: BTreeSet<String>,
    #[serde(default)]
    pub sandbox_required: bool,
    /// Optional per-child resource bounds for native children. Each bound is
    /// a finite value in the unit its name states; an absent bound falls back
    /// to the finite untrusted-mode default, or stays unbounded in trusted
    /// mode. Zero is rejected by policy validation.
    #[serde(default)]
    pub resource_limits: Option<ResourceLimits>,
}

/// Per-child resource bounds for one native applet. All fields are optional:
/// an absent field takes the finite untrusted-mode default, or stays
/// unbounded in trusted mode.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceLimits {
    /// CPU time in seconds (`RLIMIT_CPU`); the kernel kills the child with
    /// `SIGXCPU` past the soft limit.
    #[serde(default)]
    pub cpu_secs: Option<u64>,
    /// Address-space size in MiB (`RLIMIT_AS`). Linux-only: macOS rejects
    /// `RLIMIT_AS` changes, so an explicit bound refuses the spawn there.
    #[serde(default)]
    pub address_space_mb: Option<u64>,
    /// Largest single file the child may create, in MiB (`RLIMIT_FSIZE`);
    /// the kernel kills an over-long write with `SIGXFSZ`.
    #[serde(default)]
    pub file_size_mb: Option<u64>,
    /// Process/thread count (`RLIMIT_NPROC`). This is a per-real-uid bound,
    /// not a per-sandbox one: it counts every process of the calling user,
    /// inside and outside the sandbox (see `SECURITY.md`).
    #[serde(default)]
    pub max_processes: Option<u64>,
    /// Open file-descriptor count (`RLIMIT_NOFILE`).
    #[serde(default)]
    pub open_files: Option<u64>,
}

/// Finite untrusted-mode defaults: generous enough for ordinary applets,
/// finite so no confined child runs unbounded. The process-count default
/// stays below the stock macOS hard limit (4000) so the default install
/// never tries to raise a hard limit.
#[cfg(unix)]
pub(crate) const DEFAULT_CPU_SECS: u64 = 120;
#[cfg(unix)]
pub(crate) const DEFAULT_ADDRESS_SPACE_MB: u64 = 1024;
#[cfg(unix)]
pub(crate) const DEFAULT_FILE_SIZE_MB: u64 = 1024;
#[cfg(unix)]
pub(crate) const DEFAULT_MAX_PROCESSES: u64 = 2048;
#[cfg(unix)]
pub(crate) const DEFAULT_OPEN_FILES: u64 = 1024;

const BYTES_PER_MIB: u64 = 1024 * 1024;

/// Resolved per-child limits: every field is an installed bound. `None`
/// means the child runs without extra bounds (trusted mode with no explicit
/// configuration).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ChildResourceLimits {
    pub cpu_secs: Option<u64>,
    pub address_space_bytes: Option<u64>,
    pub file_size_bytes: Option<u64>,
    pub max_processes: Option<u64>,
    pub open_files: Option<u64>,
}

impl ChildResourceLimits {
    #[cfg(unix)]
    fn is_empty(self) -> bool {
        self == Self {
            cpu_secs: None,
            address_space_bytes: None,
            file_size_bytes: None,
            max_processes: None,
            open_files: None,
        }
    }
}

/// Resolve one applet's effective per-child limits. Explicit policy values
/// win; in untrusted mode every remaining knob takes its finite default, so
/// a confined child never runs unbounded. In trusted mode absent knobs stay
/// unbounded unless the policy explicitly sets them. Address-space bounds are
/// Linux-only: macOS cannot install `RLIMIT_AS`, so an explicit bound there
/// is a fail-closed refusal instead of a silently unbounded spawn.
///
/// Every bound is fitted to the current hard limit: an unprivileged child
/// cannot raise hard limits, so a default above the inherited ceiling is
/// clamped to that ceiling (which already bounds the child), while an
/// explicit bound above it is refused before any child exists.
pub(crate) fn resolve_resource_limits(
    registry: &Registry,
    applet: &str,
    grant: &AppletGrant,
) -> Result<Option<ChildResourceLimits>> {
    let untrusted = execution_mode(registry) == ExecutionMode::Untrusted;
    let configured = grant.resource_limits.clone().unwrap_or_default();
    if configured.address_space_mb.is_some() && cfg!(target_os = "macos") {
        return Err(SandboxRefused(
            "address-space resource limits are not supported on macOS: the kernel rejects RLIMIT_AS changes".into(),
        )
        .into());
    }
    if cfg!(not(unix))
        && (configured.cpu_secs.is_some()
            || configured.address_space_mb.is_some()
            || configured.file_size_mb.is_some()
            || configured.max_processes.is_some()
            || configured.open_files.is_some())
    {
        return Err(SandboxRefused("resource limits require a Unix rlimit backend".into()).into());
    }
    #[cfg(not(unix))]
    {
        // Non-Unix platforms have no rlimit backend; explicit bounds were
        // refused above, so nothing remains to install.
        let _ = (applet, &untrusted, &configured);
        Ok(None)
    }
    #[cfg(unix)]
    {
        resolve_unix_resource_limits(applet, &configured, untrusted)
    }
}

/// Unix resolution: explicit values win, untrusted defaults fill the rest,
/// and every bound is fitted to the inherited hard ceiling.
#[cfg(unix)]
fn resolve_unix_resource_limits(
    applet: &str,
    configured: &ResourceLimits,
    untrusted: bool,
) -> Result<Option<ChildResourceLimits>> {
    let mib = |knob: &str,
               which: BoundedResource,
               value: Option<u64>,
               default: u64|
     -> Result<Option<u64>> {
        match value {
            Some(mib) => {
                let bytes = mib
                    .checked_mul(BYTES_PER_MIB)
                    .with_context(|| "resource limit does not fit in bytes".to_owned())?;
                Ok(Some(fit_to_hard_limit(applet, knob, which, bytes, true)?))
            }
            None if untrusted => Ok(Some(fit_to_hard_limit(
                applet,
                knob,
                which,
                default * BYTES_PER_MIB,
                false,
            )?)),
            None => Ok(None),
        }
    };
    let plain = |knob: &str,
                 which: BoundedResource,
                 value: Option<u64>,
                 default: u64|
     -> Result<Option<u64>> {
        match value {
            Some(value) => Ok(Some(fit_to_hard_limit(applet, knob, which, value, true)?)),
            None if untrusted => Ok(Some(fit_to_hard_limit(
                applet, knob, which, default, false,
            )?)),
            None => Ok(None),
        }
    };
    let limits = ChildResourceLimits {
        cpu_secs: plain(
            "cpu_secs",
            BoundedResource::Cpu,
            configured.cpu_secs,
            DEFAULT_CPU_SECS,
        )?,
        address_space_bytes: if cfg!(target_os = "macos") {
            // macOS documents no RLIMIT_AS support; resolve no bound rather
            // than installing one that could never take effect. Explicit
            // bounds were refused above, so this only drops the default.
            None
        } else {
            mib(
                "address_space_mb",
                BoundedResource::AddressSpace,
                configured.address_space_mb,
                DEFAULT_ADDRESS_SPACE_MB,
            )?
        },
        file_size_bytes: mib(
            "file_size_mb",
            BoundedResource::FileSize,
            configured.file_size_mb,
            DEFAULT_FILE_SIZE_MB,
        )?,
        max_processes: plain(
            "max_processes",
            BoundedResource::MaxProcesses,
            configured.max_processes,
            DEFAULT_MAX_PROCESSES,
        )?,
        open_files: plain(
            "open_files",
            BoundedResource::OpenFiles,
            configured.open_files,
            DEFAULT_OPEN_FILES,
        )?,
    };
    Ok((!limits.is_empty()).then_some(limits))
}

/// Fit `value` under the inherited hard ceiling. Defaults clamp silently:
/// the ceiling already bounds the child, so asking for more is meaningless.
/// Explicit values above the ceiling are refused: installing them would fail
/// with `EPERM` in the child, and failing here names the bound instead.
#[cfg(unix)]
fn fit_to_hard_limit(
    applet: &str,
    knob: &str,
    which: BoundedResource,
    value: u64,
    explicit: bool,
) -> Result<u64> {
    let Some(hard) = get_hard_limit(which) else {
        return Ok(value);
    };
    if value <= hard {
        return Ok(value);
    }
    if explicit {
        return Err(SandboxRefused(format!(
            "applet {applet:?} resource limit {knob:?} asks for {value}, above this process's hard limit of {hard}"
        ))
        .into());
    }
    Ok(hard)
}

/// Which kernel resource bound a limit applies to. The `libc` constant
/// types differ per platform (`__rlimit_resource_t` on Linux, `c_int` on
/// macOS), so callers pass this enum and the two functions below match it
/// to the constant at the call site, where the type always fits.
#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BoundedResource {
    Cpu,
    AddressSpace,
    FileSize,
    MaxProcesses,
    OpenFiles,
}

/// Install one bound with `setrlimit`. Async-signal-safe: stack values
/// only, no allocation.
#[cfg(unix)]
fn set_one(which: BoundedResource, value: u64) -> std::io::Result<()> {
    let applied = libc::rlimit {
        rlim_cur: value as libc::rlim_t,
        rlim_max: value as libc::rlim_t,
    };
    // SAFETY: `applied` is a live stack value read for the duration of each
    // call; `setrlimit` itself is async-signal-safe.
    let installed = unsafe {
        match which {
            BoundedResource::Cpu => libc::setrlimit(libc::RLIMIT_CPU, &applied),
            BoundedResource::AddressSpace => {
                #[cfg(target_os = "macos")]
                {
                    // Unreachable: resolution refuses explicit address-space
                    // bounds on macOS and drops the default, so install never
                    // sees this variant there.
                    debug_assert!(false, "address-space bounds never install on macOS");
                    return Ok(());
                }
                #[cfg(not(target_os = "macos"))]
                libc::setrlimit(libc::RLIMIT_AS, &applied)
            }
            BoundedResource::FileSize => libc::setrlimit(libc::RLIMIT_FSIZE, &applied),
            BoundedResource::MaxProcesses => libc::setrlimit(libc::RLIMIT_NPROC, &applied),
            BoundedResource::OpenFiles => libc::setrlimit(libc::RLIMIT_NOFILE, &applied),
        }
    };
    if installed != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Read one hard ceiling with `getrlimit`, when the kernel reports it.
#[cfg(unix)]
fn get_hard_limit(which: BoundedResource) -> Option<u64> {
    // SAFETY: `limit` is a live stack struct the kernel fills on success.
    let mut limit = std::mem::MaybeUninit::<libc::rlimit>::uninit();
    // SAFETY: `getrlimit` only writes into the provided struct.
    let queried = unsafe {
        match which {
            BoundedResource::Cpu => libc::getrlimit(libc::RLIMIT_CPU, limit.as_mut_ptr()),
            BoundedResource::AddressSpace => libc::getrlimit(libc::RLIMIT_AS, limit.as_mut_ptr()),
            BoundedResource::FileSize => libc::getrlimit(libc::RLIMIT_FSIZE, limit.as_mut_ptr()),
            BoundedResource::MaxProcesses => {
                libc::getrlimit(libc::RLIMIT_NPROC, limit.as_mut_ptr())
            }
            BoundedResource::OpenFiles => libc::getrlimit(libc::RLIMIT_NOFILE, limit.as_mut_ptr()),
        }
    };
    if queried != 0 {
        return None;
    }
    #[allow(clippy::unnecessary_cast)]
    // SAFETY: `getrlimit` succeeded, so the struct is initialized.
    // `rlim_t` is 64 bits on every supported target; the widening cast
    // keeps 32-bit unix builds working if one is ever added.
    Some(unsafe { limit.assume_init().rlim_max as u64 })
}

/// Install resolved per-child limits with `setrlimit`. This runs between
/// `fork` and `exec` in the child, so it may call only async-signal-safe
/// functions: `setrlimit` on stack-resident values, and nothing that
/// allocates. Any failure is returned as the raw OS error; the caller turns
/// it into a spawn failure, so the child never runs unbounded.
#[cfg(unix)]
pub(crate) fn install_child_resource_limits(limits: &ChildResourceLimits) -> std::io::Result<()> {
    if let Some(secs) = limits.cpu_secs {
        set_one(BoundedResource::Cpu, secs)?;
    }
    #[cfg(not(target_os = "macos"))]
    if let Some(bytes) = limits.address_space_bytes {
        set_one(BoundedResource::AddressSpace, bytes)?;
    }
    if let Some(bytes) = limits.file_size_bytes {
        set_one(BoundedResource::FileSize, bytes)?;
    }
    if let Some(count) = limits.max_processes {
        set_one(BoundedResource::MaxProcesses, count)?;
    }
    if let Some(count) = limits.open_files {
        set_one(BoundedResource::OpenFiles, count)?;
    }
    Ok(())
}

/// Validate one applet's explicit resource bounds: every configured value
/// must be nonzero and must fit the kernel's byte counter.
fn validate_resource_limits(name: &str, limits: &ResourceLimits) -> Result<()> {
    for (knob, value) in [
        ("cpu_secs", limits.cpu_secs),
        ("address_space_mb", limits.address_space_mb),
        ("file_size_mb", limits.file_size_mb),
        ("max_processes", limits.max_processes),
        ("open_files", limits.open_files),
    ] {
        if value.is_some_and(|value| value == 0) {
            bail!("applet {name:?} resource limit {knob:?} must be at least 1");
        }
    }
    for (knob, value) in [
        ("address_space_mb", limits.address_space_mb),
        ("file_size_mb", limits.file_size_mb),
    ] {
        if let Some(mib) = value {
            mib.checked_mul(BYTES_PER_MIB).with_context(|| {
                format!("applet {name:?} resource limit {knob:?} does not fit in bytes")
            })?;
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FilesystemGrant {
    #[serde(default)]
    pub read: Vec<PathBuf>,
    #[serde(default)]
    pub write: Vec<PathBuf>,
}

/// Filesystem capabilities granted to host-language workflow actions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostGrant {
    #[serde(default)]
    pub capabilities: BTreeSet<String>,
    #[serde(default)]
    pub filesystem: FilesystemGrant,
}

impl CapabilityPolicy {
    /// Read and validate a policy file with a fixed size limit.
    pub fn load(path: &Path) -> Result<Self> {
        let mut bytes = Vec::new();
        crate::security::open_private_file(path)
            .with_context(|| format!("reading capability policy {}", path.display()))?
            .take((MAX_CAPABILITY_POLICY_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .context("reading capability policy")?;
        if bytes.len() > MAX_CAPABILITY_POLICY_BYTES {
            bail!("capability policy exceeds the size limit");
        }
        let source = std::str::from_utf8(&bytes).context("capability policy is not UTF-8")?;
        Self::from_json(source)
            .with_context(|| format!("loading capability policy {}", path.display()))
    }

    /// Parse a strict versioned JSON policy. Unknown fields and settings fail
    /// closed through `deny_unknown_fields` and validation below.
    pub fn from_json(source: &str) -> Result<Self> {
        if source.len() > MAX_CAPABILITY_POLICY_BYTES {
            bail!("capability policy exceeds the size limit");
        }
        let mut deserializer = serde_json::Deserializer::from_str(source);
        let value = StrictPolicyValue::deserialize(&mut deserializer)
            .context("parsing capability policy")?;
        deserializer.end().context("parsing capability policy")?;
        let policy: Self =
            serde_json::from_value(value.into_json()).context("decoding capability policy")?;
        policy.validate()?;
        Ok(policy)
    }

    pub fn validate(&self) -> Result<()> {
        if self.version != CAPABILITY_POLICY_VERSION {
            bail!(
                "unsupported capability policy version {}; expected {}",
                self.version,
                CAPABILITY_POLICY_VERSION
            );
        }
        for (name, grant) in &self.applets {
            if !validate_applet_name(name) {
                bail!("invalid canonical applet name in capability policy");
            }
            if let Some(digest) = &grant.binary_sha256 {
                validate_digest(digest)
                    .with_context(|| format!("applet {name:?} binary_sha256"))?;
            }
            for capability in &grant.capabilities {
                validate_capability_id(capability)
                    .with_context(|| format!("applet {name:?} capability"))?;
            }
            for variable in &grant.environment {
                validate_environment_name(variable)
                    .with_context(|| format!("applet {name:?} environment allowlist"))?;
            }
            if grant.network && !grant.capabilities.contains("network.connect") {
                bail!("applet {name:?} grants network access without network.connect");
            }
            if !grant.network && grant.capabilities.contains("network.connect") {
                bail!("applet {name:?} declares network.connect without a network grant");
            }
            if !grant.network_origins.is_empty() && !grant.network {
                bail!("applet {name:?} grants network origins without network access");
            }
            for origin in &grant.network_origins {
                validate_network_origin(origin)
                    .with_context(|| format!("applet {name:?} network origin"))?;
            }
            if !grant.filesystem.read.is_empty() && !grant.capabilities.contains("filesystem.read")
            {
                bail!("applet {name:?} grants filesystem reads without filesystem.read");
            }
            if !grant.filesystem.write.is_empty()
                && !grant.capabilities.contains("filesystem.write")
            {
                bail!("applet {name:?} grants filesystem writes without filesystem.write");
            }
            for path in grant
                .filesystem
                .read
                .iter()
                .chain(grant.filesystem.write.iter())
            {
                validate_policy_path(path)
                    .with_context(|| format!("applet {name:?} filesystem grant"))?;
            }
            if let Some(limits) = &grant.resource_limits {
                validate_resource_limits(name, limits)?;
            }
        }
        if let Some(grant) = &self.host {
            for capability in &grant.capabilities {
                validate_capability_id(capability).context("host capability")?;
            }
            if !grant.filesystem.read.is_empty() && !grant.capabilities.contains("filesystem.read")
            {
                bail!("host grants filesystem reads without filesystem.read");
            }
            if !grant.filesystem.write.is_empty()
                && !grant.capabilities.contains("filesystem.write")
            {
                bail!("host grants filesystem writes without filesystem.write");
            }
            for path in grant
                .filesystem
                .read
                .iter()
                .chain(grant.filesystem.write.iter())
            {
                validate_policy_path(path).context("host filesystem grant")?;
                if !path.is_absolute() && !path.has_root() {
                    bail!(
                        "host filesystem grant roots must be absolute paths; relative roots are not supported because they would move with the workflow working directory"
                    );
                }
            }
        }
        for variable in &self.host_environment {
            validate_environment_name(variable)
                .context("host_environment contains an invalid environment name")?;
        }
        for name in &self.allow_wrappers {
            // Only a listed wrapper or shell can be allowed, by its plain name.
            let plain = crate::privilege::normalized_name(name).as_deref() == Some(name.as_str());
            if !plain || crate::privilege::classify(name) != crate::privilege::Privilege::Wrapper {
                bail!(
                    "allow_wrappers names {name:?}, which is not a known command launcher; elevators cannot be allowed"
                );
            }
        }
        Ok(())
    }

    /// Compare one applet's declared contract with the policy and verify its
    /// executable digest when the grant pins one.
    pub fn authorize(
        &self,
        name: &str,
        direct: bool,
        binary: &Path,
        contract: Option<ContractView<'_>>,
    ) -> Result<()> {
        self.validate()?;
        self.authorize_validated(name, direct, binary, contract, None)
    }

    fn authorize_validated(
        &self,
        name: &str,
        direct: bool,
        binary: &Path,
        contract: Option<ContractView<'_>>,
        registry: Option<&Registry>,
    ) -> Result<()> {
        let result = self.authorize_inner(name, direct, binary, contract);
        if let Some(registry) = registry {
            record_contract_authorization(self, registry, name, direct, binary, contract, &result);
        }
        result
    }

    fn authorize_inner(
        &self,
        name: &str,
        direct: bool,
        binary: &Path,
        contract: Option<ContractView<'_>>,
    ) -> Result<()> {
        if direct {
            bail!("capability policy denies direct quoted commands");
        }
        let grant = self.applets.get(name).ok_or_else(|| {
            anyhow!("capability policy has no allowlist entry for applet {name:?}")
        })?;
        let contract = contract.ok_or_else(|| {
            anyhow!("capability policy requires a version-1 contract for applet {name:?}")
        })?;
        if contract.version != 1 {
            bail!(
                "applet {name:?} has unsupported contract version {}",
                contract.version
            );
        }
        if let Some(capability) = contract
            .capabilities
            .iter()
            .find(|capability| !grant.capabilities.contains(*capability))
        {
            bail!("capability policy does not grant {capability:?} to applet {name:?}");
        }
        if let Some(effect) = contract
            .effects
            .iter()
            .find(|effect| !contract.capabilities.contains(*effect))
        {
            bail!("applet {name:?} declares effect {effect:?} without the matching capability");
        }
        if let Some(expected) = &grant.binary_sha256 {
            let actual = sha256_file(binary)
                .with_context(|| format!("hashing executable for applet {name:?}"))?;
            if !actual.eq_ignore_ascii_case(expected) {
                bail!("capability policy binary hash mismatch for applet {name:?}");
            }
        }
        Ok(())
    }

    /// Recheck a pinned binary immediately before spawn. This narrows, but
    /// cannot eliminate, replacement races between hashing and `exec`.
    ///
    /// A `run --confirm` review installs the same check for every reviewed
    /// executable, including direct quoted commands, which have no policy
    /// grant to pin them. See [`ConfirmedExecutables`].
    pub fn verify_binary(&self, name: &str, binary: &Path) -> Result<()> {
        let Some(expected) = self
            .applets
            .get(name)
            .and_then(|grant| grant.binary_sha256.as_deref())
        else {
            return Ok(());
        };
        let actual = sha256_file(binary)
            .with_context(|| format!("hashing executable for applet {name:?}"))?;
        if !actual.eq_ignore_ascii_case(expected) {
            bail!("capability policy binary hash mismatch for applet {name:?}");
        }
        Ok(())
    }
}

/// Fuzz entry: parse a capability policy and assert the validated grants
/// never exceed the grants present in the input document. Malformed input
/// returns a typed error; only a panic or a widened grant is a finding.
#[cfg(any(test, feature = "fuzzing"))]
pub(crate) fn fuzz_parse_capability_policy(data: &[u8]) -> Result<CapabilityPolicy> {
    fn string_set(value: Option<&serde_json::Value>) -> BTreeSet<String> {
        value
            .and_then(serde_json::Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    }
    fn path_set(paths: &[PathBuf]) -> BTreeSet<String> {
        paths
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect()
    }
    let text = std::str::from_utf8(data).context("capability policy is not UTF-8")?;
    let policy = CapabilityPolicy::from_json(text)?;
    policy
        .validate()
        .expect("a policy returned by from_json stays validated");
    let input: serde_json::Value =
        serde_json::from_str(text).expect("a validated policy document re-parses as JSON");
    let input_applets = input.get("applets").and_then(serde_json::Value::as_object);
    for (name, grant) in &policy.applets {
        let given = input_applets
            .and_then(|applets| applets.get(name))
            .unwrap_or_else(|| panic!("validated applet {name:?} was not in the input"));
        assert!(
            grant
                .capabilities
                .is_subset(&string_set(given.get("capabilities"))),
            "validated capabilities exceed the input for {name:?}"
        );
        assert!(
            grant
                .environment
                .is_subset(&string_set(given.get("environment"))),
            "validated environment exceeds the input for {name:?}"
        );
        assert!(
            grant
                .network_origins
                .is_subset(&string_set(given.get("network_origins"))),
            "validated network origins exceed the input for {name:?}"
        );
        assert!(
            !grant.network
                || given.get("network").and_then(serde_json::Value::as_bool) == Some(true),
            "validated network grant was not requested for {name:?}"
        );
        let given_fs = given.get("filesystem");
        assert!(
            path_set(&grant.filesystem.read)
                .is_subset(&string_set(given_fs.and_then(|fs| fs.get("read")))),
            "validated filesystem reads exceed the input for {name:?}"
        );
        assert!(
            path_set(&grant.filesystem.write)
                .is_subset(&string_set(given_fs.and_then(|fs| fs.get("write")))),
            "validated filesystem writes exceed the input for {name:?}"
        );
    }
    assert!(
        policy
            .host_environment
            .is_subset(&string_set(input.get("host_environment"))),
        "validated host environment exceeds the input"
    );
    assert!(
        policy
            .allow_wrappers
            .is_subset(&string_set(input.get("allow_wrappers"))),
        "validated wrappers exceed the input"
    );
    if let Some(host) = &policy.host {
        let given = input
            .get("host")
            .expect("a validated host grant was in the input");
        assert!(
            host.capabilities
                .is_subset(&string_set(given.get("capabilities"))),
            "validated host capabilities exceed the input"
        );
    }
    Ok(policy)
}

/// Executable identities pinned by a `run --confirm` review. `--what-if`
/// hashes every resolved native executable into the fingerprint; installing
/// that map on the run's registry binds the bytes the review approved to the
/// bytes each spawn launches. This reuses the same hash helper as the manifest
/// `binary_sha256` pin, but also covers direct quoted commands, which have no
/// policy grant to pin them.
///
/// On Linux the binding is held through `exec`: each launch opens the
/// resolved executable once, hashes that descriptor, and executes the child
/// from the same descriptor (`/proc/self/fd/N`, with the original path kept
/// as argv[0]), so replacing the pathname after the hash cannot redirect the
/// launch to a different inode. A child-side identity check on the held
/// descriptor also refuses an in-place rewrite of that inode between the
/// hash and `exec`. On other platforms, and for Linux launches that go
/// through an OS sandbox wrapper, the child is still executed by path after
/// a re-hash immediately before its command is built, so a residual
/// hash-to-`exec` window remains there. See SECURITY.md. Any mismatch,
/// unreadable file, or launch of an executable absent from the review fails
/// closed.
#[derive(Debug, Clone, Default)]
pub struct ConfirmedExecutables {
    entries: BTreeMap<String, String>,
}

/// Read the executable identities a `--what-if` review fingerprinted.
/// A review without a readable executable map fails closed, so a run never
/// executes against a review it cannot bind.
pub fn confirmed_executables_from_settings(
    settings: &serde_json::Value,
) -> Result<ConfirmedExecutables> {
    let Some(executables) = settings
        .get("executables")
        .and_then(|value| value.as_object())
    else {
        bail!("the confirmed review is missing its executable identities");
    };
    let mut entries = BTreeMap::new();
    for entry in executables.values() {
        let path = entry
            .get("path")
            .and_then(|value| value.as_str())
            .context("the confirmed review has an executable without a path")?;
        let digest = entry
            .get("sha256")
            .and_then(|value| value.as_str())
            .with_context(|| format!("the confirmed review has no digest for {path:?}"))?;
        validate_digest(digest)
            .with_context(|| format!("the confirmed review has a bad digest for {path:?}"))?;
        entries.insert(path.to_owned(), digest.to_ascii_lowercase());
    }
    Ok(ConfirmedExecutables { entries })
}

impl ConfirmedExecutables {
    /// Re-hash the resolved executable and compare it with the reviewed
    /// bytes. The caller canonicalizes through the same spelling the spawn
    /// keeps for multicall dispatch, so a symlink swapped after the review
    /// resolves to a different target and fails closed here.
    pub fn verify(&self, binary: &Path) -> Result<()> {
        let canonical = std::fs::canonicalize(binary)
            .with_context(|| format!("resolving confirmed executable {}", binary.display()))?;
        let key = canonical.to_string_lossy().into_owned();
        let Some(expected) = self.entries.get(&key) else {
            bail!(
                "refusing to launch {}: it was not part of the confirmed review",
                canonical.display()
            );
        };
        let actual = sha256_file(&canonical)
            .with_context(|| format!("hashing confirmed executable {}", canonical.display()))?;
        if !actual.eq_ignore_ascii_case(expected) {
            bail!(
                "refusing to launch {}: it changed after the confirmed review",
                canonical.display()
            );
        }
        Ok(())
    }

    /// Verify the reviewed bytes and, on Linux, hold the verified file open
    /// so the launch executes that exact inode. See [`PinnedExecutable`].
    pub fn pin(&self, binary: &Path) -> Result<PinnedExecutable> {
        #[cfg(target_os = "linux")]
        {
            self.pin_linux(binary)
        }
        #[cfg(not(target_os = "linux"))]
        {
            self.verify(binary)?;
            Ok(PinnedExecutable {})
        }
    }

    #[cfg(target_os = "linux")]
    fn pin_linux(&self, binary: &Path) -> Result<PinnedExecutable> {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::MetadataExt;

        let canonical = std::fs::canonicalize(binary)
            .with_context(|| format!("resolving confirmed executable {}", binary.display()))?;
        let key = canonical.to_string_lossy().into_owned();
        let Some(expected) = self.entries.get(&key) else {
            bail!(
                "refusing to launch {}: it was not part of the confirmed review",
                canonical.display()
            );
        };
        // Open once and hash the held descriptor: whatever inode this open
        // resolved to is the inode the hash covers and the inode that runs,
        // even if the pathname is replaced afterwards.
        let mut file = File::open(&canonical)
            .with_context(|| format!("opening confirmed executable {}", canonical.display()))?;
        if file.as_raw_fd() < 3 {
            // Keep the descriptor out of stdin/stdout/stderr, which spawn
            // file actions replace before the descriptor path is resolved.
            let owned = crate::platform::unix_ffi::duplicate_cloexec(file.as_raw_fd(), 3)
                .with_context(|| format!("pinning confirmed executable {}", canonical.display()))?;
            file = File::from(owned);
        }
        let identity = |metadata: &std::fs::Metadata| {
            (
                metadata.dev(),
                metadata.ino(),
                metadata.len(),
                metadata.mtime(),
                metadata.mtime_nsec(),
                metadata.ctime(),
                metadata.ctime_nsec(),
            )
        };
        let before = file
            .metadata()
            .with_context(|| format!("stat-ing confirmed executable {}", canonical.display()))?;
        if !before.is_file() {
            bail!(
                "refusing to launch {}: it is not a regular file",
                canonical.display()
            );
        }
        let mut hasher = Sha256::new();
        let mut buffer = [0_u8; 64 * 1024];
        let mut contents = Vec::new();
        let mut script = false;
        let mut first = true;
        loop {
            let count = file
                .read(&mut buffer)
                .with_context(|| format!("hashing confirmed executable {}", canonical.display()))?;
            if count == 0 {
                break;
            }
            if first {
                script = buffer[..count].starts_with(b"#!");
                first = false;
            }
            hasher.update(&buffer[..count]);
            contents.extend_from_slice(&buffer[..count]);
        }
        let actual = format!("{:x}", hasher.finalize());
        if !actual.eq_ignore_ascii_case(expected) {
            bail!(
                "refusing to launch {}: it changed after the confirmed review",
                canonical.display()
            );
        }
        let after = file
            .metadata()
            .with_context(|| format!("stat-ing confirmed executable {}", canonical.display()))?;
        if identity(&before) != identity(&after) {
            bail!(
                "refusing to launch {}: it changed after the confirmed review",
                canonical.display()
            );
        }
        // What runs is a sealed copy of the bytes just hashed, so nothing done to
        // the reviewed inode after this point can reach the child. The reviewed
        // inode stays held so the pre-exec hook can still refuse an in-place
        // rewrite.
        let sealed = sealed_copy(&contents, &canonical, script)?;
        let sealed_fd = sealed.as_raw_fd();
        let descriptor_path = PathBuf::from(format!("/proc/self/fd/{sealed_fd}"));
        if !descriptor_path.exists() {
            bail!(
                "refusing to launch {}: this system cannot pin it through exec",
                canonical.display()
            );
        }
        let (dev, ino, size, mtime, mtime_nsec, ctime, ctime_nsec) = identity(&after);
        Ok(PinnedExecutable {
            inner: Some(LinuxPinnedExecutable {
                reviewed: file,
                sealed,
                descriptor_path,
                dev,
                ino,
                size,
                mtime,
                mtime_nsec,
                ctime,
                ctime_nsec,
            }),
        })
    }
}

/// A launch-time hold on the exact executable a `--confirm` review approved.
///
/// On Linux this keeps the hashed file open and launches the child from its
/// descriptor, so the inode that runs is the inode that was hashed even if
/// the pathname is replaced in between. Elsewhere it is only the record
/// that the by-path re-hash already passed; the child still executes by
/// path and the residual hash-to-`exec` window documented in SECURITY.md
/// remains.
pub struct PinnedExecutable {
    #[cfg(target_os = "linux")]
    inner: Option<LinuxPinnedExecutable>,
}

#[cfg(target_os = "linux")]
struct LinuxPinnedExecutable {
    /// The reviewed inode, held so the pre-exec hook can refuse an in-place rewrite.
    reviewed: File,
    /// The sealed copy of the reviewed bytes. This is what runs.
    sealed: File,
    descriptor_path: PathBuf,
    dev: u64,
    ino: u64,
    size: u64,
    mtime: i64,
    mtime_nsec: i64,
    ctime: i64,
    ctime_nsec: i64,
}

impl PinnedExecutable {
    /// The program path to build the child command with: the descriptor
    /// path on Linux, the resolved executable path elsewhere.
    pub(crate) fn program<'a>(&'a self, original: &'a Path) -> &'a Path {
        #[cfg(target_os = "linux")]
        if let Some(pinned) = &self.inner {
            return &pinned.descriptor_path;
        }
        original
    }

    /// Bind a built command to the held descriptor. The descriptor stays
    /// open in a child-side hook until `exec`; the hook re-checks the
    /// inode's identity on that descriptor, so an in-place rewrite after
    /// the hash fails the spawn instead of running. argv[0] keeps the
    /// original spelling launch used before pinning (multicall dispatch
    /// and diagnostics depend on it).
    pub(crate) fn attach(self, command: &mut Command, original: &Path) {
        #[cfg(target_os = "linux")]
        if let Some(pinned) = self.inner {
            use std::os::fd::AsRawFd;
            use std::os::unix::process::CommandExt;
            command.arg0(original.as_os_str());
            let LinuxPinnedExecutable {
                reviewed,
                sealed,
                dev,
                ino,
                size,
                mtime,
                mtime_nsec,
                ctime,
                ctime_nsec,
                ..
            } = pinned;
            let fd = reviewed.as_raw_fd();
            // SAFETY: the hook owns the pinned file, so `fd` stays valid
            // until `exec`; it only `fstat`s that descriptor and compares
            // stack values, which is async-signal-safe.
            unsafe {
                command.pre_exec(move || {
                    let _held = &reviewed;
                    let _sealed = &sealed;
                    // SAFETY: `stat` is a plain C out-parameter struct;
                    // zeroing it and passing its address with a valid
                    // descriptor is the documented `fstat` contract.
                    let mut stat: libc::stat = std::mem::zeroed();
                    if libc::fstat(fd, &mut stat) == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    // A rename over the pathname unlinks the reviewed inode, which
                    // moves its ctime without touching its bytes. Once the inode
                    // is fully unlinked no pathname reaches it, and the child runs
                    // the sealed copy either way, so that ctime move is not a
                    // refusal. A still-linked inode that changed is refused.
                    let unlinked = stat.st_nlink == 0;
                    let ctime_moved =
                        stat.st_ctime as i64 != ctime || stat.st_ctime_nsec as i64 != ctime_nsec;
                    if stat.st_dev as u64 != dev
                        || stat.st_ino as u64 != ino
                        || stat.st_size as u64 != size
                        || stat.st_mtime as i64 != mtime
                        || stat.st_mtime_nsec as i64 != mtime_nsec
                        || (ctime_moved && !unlinked)
                    {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "confirmed executable changed after the confirmed review",
                        ));
                    }
                    Ok(())
                });
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = (command, original);
    }
}

/// Copy the reviewed bytes into an immutable memfd. The copy is sealed against
/// writes, resizing, and further sealing, and is executable only by its owner,
/// so exec of it runs exactly the bytes that were hashed.
#[cfg(target_os = "linux")]
fn sealed_copy(contents: &[u8], canonical: &Path, keep_open_across_exec: bool) -> Result<File> {
    use std::io::Write;
    use std::os::fd::FromRawFd;

    let name = b"execute-confirmed\0";
    // SAFETY: `name` is a NUL-terminated string that outlives the call; the
    // flags are plain integers, and the call reads no other memory.
    let raw = unsafe {
        libc::memfd_create(
            name.as_ptr().cast(),
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
        )
    };
    if raw == -1 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("creating a sealed copy of {}", canonical.display()));
    }
    // SAFETY: `raw` is a freshly created descriptor that no other value owns.
    let mut sealed = unsafe { File::from_raw_fd(raw) };
    sealed
        .write_all(contents)
        .with_context(|| format!("copying {} into a sealed copy", canonical.display()))?;
    // SAFETY: fchmod takes a descriptor and a mode and reads no memory.
    if unsafe { libc::fchmod(raw, 0o700) } == -1 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("preparing a sealed copy of {}", canonical.display()));
    }
    let seals = libc::F_SEAL_WRITE | libc::F_SEAL_GROW | libc::F_SEAL_SHRINK | libc::F_SEAL_SEAL;
    // SAFETY: F_ADD_SEALS takes an integer seal mask and reads no memory.
    if unsafe { libc::fcntl(raw, libc::F_ADD_SEALS, seals) } == -1 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("sealing a copy of {}", canonical.display()));
    }
    if keep_open_across_exec {
        // The interpreter of a script reopens `/proc/self/fd/N` after exec, so
        // the copy must survive that exec.
        // SAFETY: F_GETFD takes an integer descriptor and reads no memory.
        let flags = unsafe { libc::fcntl(raw, libc::F_GETFD) };
        if flags == -1 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("pinning a copy of {}", canonical.display()));
        }
        // SAFETY: F_SETFD takes an integer descriptor and a flags word and reads no memory.
        let cleared = unsafe { libc::fcntl(raw, libc::F_SETFD, flags & !libc::FD_CLOEXEC) };
        if cleared == -1 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("pinning a copy of {}", canonical.display()));
        }
    }
    Ok(sealed)
}

/// Enforce the `--confirm` binding for one launch. Runs without a confirmed
/// review skip this; every other launch must name reviewed bytes.
pub fn verify_confirmed_executable(registry: &Registry, binary: &Path) -> Result<()> {
    let confirmed = registry.host_state::<Option<ConfirmedExecutables>>();
    let Some(confirmed) = confirmed.as_ref().as_ref() else {
        return Ok(());
    };
    confirmed.verify(binary)
}

/// Enforce the `--confirm` binding for one launch and hold it through
/// `exec` where the platform supports that. Runs without a confirmed
/// review install no pinning and return `None`.
pub fn pin_confirmed_executable(
    registry: &Registry,
    binary: &Path,
) -> Result<Option<PinnedExecutable>> {
    let confirmed = registry.host_state::<Option<ConfirmedExecutables>>();
    let Some(confirmed) = confirmed.as_ref().as_ref() else {
        return Ok(None);
    };
    Ok(Some(confirmed.pin(binary)?))
}

fn record_contract_authorization(
    policy: &CapabilityPolicy,
    registry: &Registry,
    name: &str,
    direct: bool,
    binary: &Path,
    contract: Option<ContractView<'_>>,
    result: &Result<()>,
) {
    let (action, risk, reason) = if direct {
        (
            "command.execute".to_owned(),
            PolicyRisk::High,
            PolicyDecisionReason::MissingGrant,
        )
    } else if let Some(grant) = policy.applets.get(name) {
        match contract {
            None => (
                "applet.invoke".to_owned(),
                PolicyRisk::Elevated,
                PolicyDecisionReason::MissingGrant,
            ),
            Some(contract) if contract.version != 1 => (
                "applet.invoke".to_owned(),
                PolicyRisk::Elevated,
                PolicyDecisionReason::MissingGrant,
            ),
            Some(contract) => {
                if let Some(capability) = contract
                    .capabilities
                    .iter()
                    .find(|capability| !grant.capabilities.contains(*capability))
                {
                    (
                        format!("capability:{capability}"),
                        capability_risk(capability),
                        PolicyDecisionReason::CapabilityNotGranted,
                    )
                } else if let Some(effect) = contract
                    .effects
                    .iter()
                    .find(|effect| !contract.capabilities.contains(*effect))
                {
                    (
                        format!("effect:{effect}"),
                        capability_risk(effect),
                        PolicyDecisionReason::EffectNotGranted,
                    )
                } else if let Some(expected) = &grant.binary_sha256 {
                    match sha256_file(binary) {
                        Ok(actual) if actual.eq_ignore_ascii_case(expected) => (
                            "applet.invoke".to_owned(),
                            PolicyRisk::Low,
                            PolicyDecisionReason::PolicyMatched,
                        ),
                        _ => (
                            "binary.identity".to_owned(),
                            PolicyRisk::High,
                            PolicyDecisionReason::BinaryIdentityMismatch,
                        ),
                    }
                } else {
                    (
                        "applet.invoke".to_owned(),
                        PolicyRisk::Low,
                        PolicyDecisionReason::PolicyMatched,
                    )
                }
            }
        }
    } else {
        (
            "applet.invoke".to_owned(),
            PolicyRisk::Elevated,
            PolicyDecisionReason::MissingGrant,
        )
    };

    if result.is_err() {
        record_policy_decision(
            registry,
            name,
            &action,
            None,
            risk,
            PolicyDecisionOutcome::Denied,
            reason,
        );
        return;
    }

    let Some(grant) = policy.applets.get(name) else {
        return;
    };
    let Some(contract) = contract else {
        return;
    };
    if contract.capabilities.is_empty() && contract.effects.is_empty() {
        record_policy_decision(
            registry,
            name,
            "applet.invoke",
            None,
            PolicyRisk::Low,
            PolicyDecisionOutcome::Approved,
            PolicyDecisionReason::PolicyMatched,
        );
        return;
    }
    for capability in contract.capabilities {
        if grant.capabilities.contains(capability) {
            record_policy_decision(
                registry,
                name,
                &format!("capability:{capability}"),
                None,
                capability_risk(capability),
                PolicyDecisionOutcome::Approved,
                PolicyDecisionReason::PolicyMatched,
            );
        }
    }
    for effect in contract.effects {
        record_policy_decision(
            registry,
            name,
            &format!("effect:{effect}"),
            None,
            capability_risk(effect),
            PolicyDecisionOutcome::Approved,
            PolicyDecisionReason::PolicyMatched,
        );
    }
}

fn capability_risk(capability: &str) -> PolicyRisk {
    match capability {
        "network.connect" | "process.exec" | "filesystem.write" | "filesystem.lock" => {
            PolicyRisk::High
        }
        "filesystem.read" => PolicyRisk::Elevated,
        _ => PolicyRisk::Low,
    }
}

fn authorize_backend_capability(
    registry: &Registry,
    applet_name: &str,
    grant: &AppletGrant,
    capability: &str,
) -> Result<()> {
    let allowed = grant.capabilities.contains(capability);
    record_policy_decision(
        registry,
        applet_name,
        capability,
        None,
        PolicyRisk::High,
        if allowed {
            PolicyDecisionOutcome::Approved
        } else {
            PolicyDecisionOutcome::Denied
        },
        if allowed {
            PolicyDecisionReason::PolicyMatched
        } else {
            PolicyDecisionReason::CapabilityNotGranted
        },
    );
    if allowed {
        Ok(())
    } else {
        bail!(
            "capability policy does not grant backend requirement {capability:?} to applet {applet_name:?}"
        );
    }
}

/// Preserve JSON object uniqueness while decoding security configuration.
/// `serde_json::Value` alone overwrites duplicate map keys, which would make
/// a policy's meaning depend on parser duplicate-key behavior.
enum StrictPolicyValue {
    Null,
    Bool(bool),
    Number(serde_json::Number),
    String(String),
    Array(Vec<Self>),
    Object(BTreeMap<String, Self>),
}

impl StrictPolicyValue {
    fn into_json(self) -> serde_json::Value {
        match self {
            Self::Null => serde_json::Value::Null,
            Self::Bool(value) => serde_json::Value::Bool(value),
            Self::Number(value) => serde_json::Value::Number(value),
            Self::String(value) => serde_json::Value::String(value),
            Self::Array(values) => {
                serde_json::Value::Array(values.into_iter().map(Self::into_json).collect())
            }
            Self::Object(values) => serde_json::Value::Object(
                values
                    .into_iter()
                    .map(|(name, value)| (name, value.into_json()))
                    .collect(),
            ),
        }
    }
}

impl<'de> Deserialize<'de> for StrictPolicyValue {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct StrictVisitor;

        impl<'de> Visitor<'de> for StrictVisitor {
            type Value = StrictPolicyValue;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a JSON value with unique object keys")
            }

            fn visit_unit<E>(self) -> std::result::Result<Self::Value, E> {
                Ok(StrictPolicyValue::Null)
            }

            fn visit_none<E>(self) -> std::result::Result<Self::Value, E> {
                Ok(StrictPolicyValue::Null)
            }

            fn visit_bool<E>(self, value: bool) -> std::result::Result<Self::Value, E> {
                Ok(StrictPolicyValue::Bool(value))
            }

            fn visit_i64<E>(self, value: i64) -> std::result::Result<Self::Value, E> {
                Ok(StrictPolicyValue::Number(value.into()))
            }

            fn visit_u64<E>(self, value: u64) -> std::result::Result<Self::Value, E> {
                Ok(StrictPolicyValue::Number(value.into()))
            }

            fn visit_f64<E>(self, value: f64) -> std::result::Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                serde_json::Number::from_f64(value)
                    .map(StrictPolicyValue::Number)
                    .ok_or_else(|| E::custom("non-finite numbers are not valid JSON"))
            }

            fn visit_str<E>(self, value: &str) -> std::result::Result<Self::Value, E> {
                Ok(StrictPolicyValue::String(value.to_owned()))
            }

            fn visit_string<E>(self, value: String) -> std::result::Result<Self::Value, E> {
                Ok(StrictPolicyValue::String(value))
            }

            fn visit_seq<A>(self, mut sequence: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut values = Vec::new();
                while let Some(value) = sequence.next_element()? {
                    values.push(value);
                }
                Ok(StrictPolicyValue::Array(values))
            }

            fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut values = BTreeMap::new();
                while let Some((name, value)) = map.next_entry::<String, StrictPolicyValue>()? {
                    if values.insert(name.clone(), value).is_some() {
                        return Err(serde::de::Error::custom(
                            "duplicate object key in capability policy",
                        ));
                    }
                }
                Ok(StrictPolicyValue::Object(values))
            }
        }

        deserializer.deserialize_any(StrictVisitor)
    }
}

/// A small view of the manifest contract used by policy authorization.
#[derive(Debug, Clone, Copy)]
pub struct ContractView<'a> {
    pub version: u32,
    pub capabilities: &'a [String],
    pub effects: &'a [String],
}

/// SHA-256 of the exact executable file contents, in lowercase hexadecimal.
pub fn sha256_file(path: &Path) -> Result<String> {
    let mut file = File::open(path).context("opening executable for identity check")?;
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let count = file
            .read(&mut buffer)
            .context("reading executable for identity check")?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    Ok(format!("{:x}", hash.finalize()))
}

/// Validate every applet reachable from program source before any workflow
/// effect. The scan includes all reusable definitions and listen triggers so
/// a later edit/branch cannot expose a command that escaped the initial check.
/// Whether a program changes its working directory during a run. Relative host
/// paths are checked when the step runs, not before, if it does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CwdMode {
    Fixed,
    Dynamic,
}

impl CwdMode {
    fn is_dynamic(self) -> bool {
        self == CwdMode::Dynamic
    }
}

pub fn preflight(program: &Program, registry: &Registry, cwd: &Path) -> Result<()> {
    preflight_with_cache_directory(program, registry, cwd, None)
}

/// Like [`preflight`], with the cache directory that the runtime will use.
/// Cache reads and writes are host-process file operations, so strict policy
/// checks both permissions before any earlier workflow step can have effects.
/// `None` selects the runtime default, `cwd/.flow-cache`.
pub fn preflight_with_cache_directory(
    program: &Program,
    registry: &Registry,
    cwd: &Path,
    cache_directory: Option<&Path>,
) -> Result<()> {
    preflight_program(program, registry, cwd, cache_directory, true)
}

/// Perform all declaration and host-path authorization for advisory output,
/// without starting an OS facility probe. A real run always uses `preflight`.
pub fn preflight_plan(program: &Program, registry: &Registry, cwd: &Path) -> Result<()> {
    preflight_program(program, registry, cwd, None, false)
}

fn preflight_program(
    program: &Program,
    registry: &Registry,
    cwd: &Path,
    cache_directory: Option<&Path>,
    probe_sandbox: bool,
) -> Result<()> {
    require_execution_policy(registry)?;
    let cwd_mode = if contains_cwd_change(program, registry)? {
        CwdMode::Dynamic
    } else {
        CwdMode::Fixed
    };
    let mut calls = Vec::new();
    if let Some(Trigger::Listen {
        source: crate::ast::ListenSource::Applet(call),
        ..
    }) = &program.trigger
    {
        calls.push(call);
    }
    collect_invocations(&program.steps, &mut calls);
    for definition in program.definitions.values() {
        collect_invocations(&definition.steps, &mut calls);
    }

    // Environment overlays are applied to child processes only. Do not
    // silently ignore them on backends that execute inside this process or
    // communicate with a remote service.
    for call in &calls {
        let manifest = registry.resolve_call(call)?;
        if let Err(error) = validate_environment_backend(manifest) {
            record_preflight_denial(registry, &manifest.name, "environment.overlay");
            return Err(error);
        }
    }

    let configured = registry.host_state::<Option<CapabilityPolicy>>();
    let Some(policy) = configured.as_ref() else {
        return Ok(());
    };
    if let Err(error) = policy.validate() {
        record_invalid_policy(registry, "<workflow>", "policy.validate");
        return Err(error);
    }

    if cwd_mode.is_dynamic()
        && calls.iter().any(|call| call.cache)
        && !cache_directory.is_some_and(Path::is_absolute)
    {
        record_preflight_denial(registry, "<workflow>", "cache.directory");
        bail!(
            "capability policy requires an absolute cache directory when the program changes working directories"
        );
    }

    for name in policy.applets.keys() {
        let manifest = match registry.resolve(name) {
            Ok(manifest) => manifest,
            Err(error) => {
                record_preflight_denial(registry, name, "applet.invoke");
                return Err(error)
                    .with_context(|| format!("capability policy names unknown applet {name:?}"));
            }
        };
        if manifest.name != *name {
            record_preflight_denial(registry, name, "applet.invoke");
            bail!("capability policy applet names must use canonical manifest names");
        }
        let Some(contract) = manifest.execution_contract() else {
            record_preflight_denial(registry, name, "applet.invoke");
            bail!("capability policy grant for applet {name:?} has no version-1 contract");
        };
        if contract.version != 1 {
            record_preflight_denial(registry, name, "applet.invoke");
            bail!(
                "applet {name:?} has unsupported contract version {}",
                contract.version
            );
        }
    }

    preflight_invocations_with_policy(
        calls.iter().copied(),
        registry,
        cwd,
        cwd_mode,
        policy,
        probe_sandbox,
    )?;

    preflight_host_paths(program, registry, policy, cwd, cwd_mode)?;
    preflight_cache_paths(&calls, registry, cwd, cache_directory)
}

fn validate_environment_backend(manifest: &crate::manifest::Manifest) -> Result<()> {
    let Some(environment) = manifest.environment() else {
        return Ok(());
    };
    if environment.set.is_empty() && environment.unset.is_empty() {
        return Ok(());
    }
    if !matches!(
        manifest.execution_backend(),
        AppletBackend::Command | AppletBackend::JsonLinesWorker
    ) {
        bail!(
            "applet environment overlays are supported only for command and json_lines_worker backends (applet {:?})",
            manifest.name
        );
    }
    Ok(())
}

/// Preflight a graph or other execution plan that owns an already extracted
/// list of applet calls. Direct commands are denied and every call must resolve
/// through the same strict registry grants used by `preflight`.
pub fn preflight_invocations<'a>(
    calls: impl IntoIterator<Item = &'a crate::ast::Invocation>,
    registry: &Registry,
    cwd: &Path,
) -> Result<()> {
    preflight_invocation_plan(calls, registry, cwd, true)
}

pub fn preflight_invocations_plan<'a>(
    calls: impl IntoIterator<Item = &'a crate::ast::Invocation>,
    registry: &Registry,
    cwd: &Path,
) -> Result<()> {
    preflight_invocation_plan(calls, registry, cwd, false)
}

fn preflight_invocation_plan<'a>(
    calls: impl IntoIterator<Item = &'a crate::ast::Invocation>,
    registry: &Registry,
    cwd: &Path,
    probe_sandbox: bool,
) -> Result<()> {
    require_execution_policy(registry)?;
    let calls = calls.into_iter().collect::<Vec<_>>();
    for call in &calls {
        let manifest = registry.resolve_call(call)?;
        if let Err(error) = validate_environment_backend(manifest) {
            record_preflight_denial(registry, &manifest.name, "environment.overlay");
            return Err(error);
        }
    }
    let configured = registry.host_state::<Option<CapabilityPolicy>>();
    let Some(policy) = configured.as_ref() else {
        return Ok(());
    };
    if let Err(error) = policy.validate() {
        record_invalid_policy(registry, "<workflow>", "policy.validate");
        return Err(error);
    }
    validate_policy_names(policy, registry)?;
    preflight_invocations_with_policy(
        calls.iter().copied(),
        registry,
        cwd,
        CwdMode::Fixed,
        policy,
        probe_sandbox,
    )?;
    preflight_cache_paths(&calls, registry, cwd, None)
}

fn preflight_cache_paths(
    calls: &[&crate::ast::Invocation],
    registry: &Registry,
    cwd: &Path,
    cache_directory: Option<&Path>,
) -> Result<()> {
    if !calls.iter().any(|call| call.cache) {
        return Ok(());
    }
    let directory = match cache_directory {
        Some(path) if path.is_absolute() => path.to_path_buf(),
        Some(path) => cwd.join(path),
        None => cwd.join(".flow-cache"),
    };
    for call in calls.iter().filter(|call| call.cache) {
        let manifest = registry.resolve_call(call)?;
        if call.direct {
            record_preflight_denial(registry, "direct.command", "command.execute");
            bail!("capability policy denies direct quoted commands");
        }
        // A cache entry is opened for reading and may be atomically replaced
        // after the applet runs. Keep that authority applet-scoped so another
        // applet's path grant cannot authorize this cache operation.
        authorize_applet_host_path(registry, &manifest.name, &directory, HostAccess::Read, cwd)?;
        authorize_applet_host_path(registry, &manifest.name, &directory, HostAccess::Write, cwd)?;
    }
    Ok(())
}

fn validate_policy_names(policy: &CapabilityPolicy, registry: &Registry) -> Result<()> {
    for name in policy.applets.keys() {
        let manifest = match registry.resolve(name) {
            Ok(manifest) => manifest,
            Err(error) => {
                record_preflight_denial(registry, name, "applet.invoke");
                return Err(error)
                    .with_context(|| format!("capability policy names unknown applet {name:?}"));
            }
        };
        if manifest.name != *name {
            record_preflight_denial(registry, name, "applet.invoke");
            bail!("capability policy applet names must use canonical manifest names");
        }
        let Some(contract) = manifest.execution_contract() else {
            record_preflight_denial(registry, name, "applet.invoke");
            bail!("capability policy grant for applet {name:?} has no version-1 contract");
        };
        if contract.version != 1 {
            record_preflight_denial(registry, name, "applet.invoke");
            bail!(
                "applet {name:?} has unsupported contract version {}",
                contract.version
            );
        }
    }
    Ok(())
}

fn preflight_invocations_with_policy<'a>(
    calls: impl IntoIterator<Item = &'a crate::ast::Invocation>,
    registry: &Registry,
    cwd: &Path,
    cwd_mode: CwdMode,
    policy: &CapabilityPolicy,
    probe_sandbox: bool,
) -> Result<()> {
    // Privilege is checked for every call before any grant is, so a privileged step is
    // reported as such wherever it sits in the program.
    let calls: Vec<&crate::ast::Invocation> = calls.into_iter().collect();
    let mut sandboxes = Vec::new();
    for call in &calls {
        let manifest = registry.resolve_call(call)?;
        let binary = manifest.binary_for(call);
        let resolved = crate::runtime::binary_path_for_applet(manifest, call, cwd)
            .unwrap_or_else(|_| PathBuf::from(binary));
        check_privileged_launch(registry, &[binary], &resolved)?;
    }
    for call in calls {
        if call.direct {
            record_policy_decision(
                registry,
                "direct.command",
                "command.execute",
                None,
                PolicyRisk::High,
                PolicyDecisionOutcome::Denied,
                PolicyDecisionReason::MissingGrant,
            );
            bail!("capability policy denies direct quoted commands");
        }
        let manifest = registry.resolve_call(call)?;
        if manifest.builtin == Some(crate::manifest::Builtin::Cd) {
            let Some(value) = call.parameters.get("path") else {
                record_preflight_denial(registry, &manifest.name, "filesystem.read");
                bail!("capability policy requires a literal path for the cd builtin");
            };
            let Value::String(path) = value else {
                record_preflight_denial(registry, &manifest.name, "filesystem.read");
                bail!(
                    "capability policy requires literal host filesystem paths that can be checked before effects"
                );
            };
            // A relative target after a working-directory change is authorized when the
            // step runs, joined onto the directory it actually names (`enter_directory`).
            if !cwd_mode.is_dynamic() || Path::new(path).is_absolute() {
                authorize_host_path(registry, Path::new(path), HostAccess::Read, cwd)?;
            }
            continue;
        }
        let name = &manifest.name;
        let Some(grant) = policy.applets.get(name) else {
            record_policy_decision(
                registry,
                name,
                "applet.invoke",
                None,
                PolicyRisk::Elevated,
                PolicyDecisionOutcome::Denied,
                PolicyDecisionReason::MissingGrant,
            );
            bail!("capability policy has no allowlist entry for applet {name:?}");
        };
        let Some(contract) = manifest.execution_contract() else {
            record_preflight_denial(registry, name, "applet.invoke");
            bail!("capability policy requires a version-1 contract for applet {name:?}");
        };
        if let Some(environment) = &contract.environment {
            for variable in environment.set.keys() {
                authorize_environment_override(registry, name, variable)?;
            }
        }
        let backend = manifest.execution_backend();
        let native_sandbox = matches!(
            backend,
            AppletBackend::Command | AppletBackend::JsonLinesWorker
        ) && sandbox_required(registry, grant);
        if native_sandbox {
            if let Err(error) = validate_native_enforcement(grant, &contract.effects) {
                record_preflight_denial(registry, name, "sandbox.enforce");
                return Err(error);
            }
        }
        match backend {
            AppletBackend::InProcess => {
                if grant.sandbox_required {
                    record_preflight_denial(registry, name, "sandbox.enforce");
                    bail!("required OS sandbox cannot isolate in-process applet {name:?}");
                }
                if grant.binary_sha256.is_some() {
                    record_preflight_denial(registry, name, "binary.identity");
                    bail!("binary_sha256 cannot pin an in-process applet implementation");
                }
                if !is_policy_safe_in_process(name) || !contract.effects.is_empty() {
                    record_preflight_denial(registry, name, "applet.invoke");
                    bail!(
                        "capability policy denies effectful or unreviewed in-process applet {name:?}"
                    );
                }
            }
            AppletBackend::ProgramModule => {
                record_preflight_denial(registry, name, "applet.invoke");
                bail!(
                    "capability policy cannot isolate or fully preflight program module applet {name:?}"
                );
            }
            AppletBackend::Remote => {
                if grant.sandbox_required {
                    record_preflight_denial(registry, name, "sandbox.enforce");
                    bail!("required OS sandbox cannot isolate remote applet {name:?}");
                }
                if grant.binary_sha256.is_some() {
                    record_preflight_denial(registry, name, "binary.identity");
                    bail!("binary_sha256 cannot pin a remote applet implementation");
                }
                authorize_backend_capability(registry, name, grant, "network.connect")?;
            }
            AppletBackend::Command | AppletBackend::JsonLinesWorker => {
                authorize_backend_capability(registry, name, grant, "process.exec")?;
            }
        }
        if grant.sandbox_required && !grant.network_origins.is_empty() {
            record_preflight_denial(registry, name, "sandbox.enforce");
            bail!(
                "required OS sandbox cannot enforce network origin restrictions for applet {name:?}"
            );
        }
        // Origin grants also cover custom model endpoints: the bundled
        // `@execute-model` helper is host-managed (its transport pins every
        // resolved address), so a listed origin can preserve a non-public
        // destination there too. Every other native backend keeps the refusal:
        // a generic child is not pinned, and required OS sandboxing cannot
        // enforce origin restrictions (see the `sandbox_required` check above).
        let model_origin_grant =
            backend != AppletBackend::Remote && manifest.binary == "@execute-model";
        if backend != AppletBackend::Remote
            && !model_origin_grant
            && !grant.network_origins.is_empty()
        {
            record_preflight_denial(registry, name, "network.connect");
            bail!("network_origins is supported only for host-managed remote applets");
        }
        if backend == AppletBackend::Remote {
            let Some(remote) = contract.remote.as_ref() else {
                record_preflight_denial(registry, name, "network.connect");
                bail!("remote applet {name:?} has no endpoint configuration");
            };
            authorize_network_endpoint(registry, name, &remote.endpoint)?;
            if let Some(auth) = &remote.auth {
                match auth {
                    crate::contracts::RemoteAuthSource::BearerEnv { name: variable } => {
                        authorize_environment_variable(registry, name, variable)?;
                    }
                    crate::contracts::RemoteAuthSource::BearerFile { path } => {
                        if !path.is_absolute() {
                            record_preflight_denial(registry, name, "filesystem.read");
                            bail!("strict policy requires remote bearer-file paths to be absolute");
                        }
                        authorize_applet_host_path(registry, name, path, HostAccess::Read, cwd)?;
                    }
                }
            }
        }
        // Model file reads happen in the child helper, which has no registry
        // access. Authorize literal paths now; references and relative paths
        // after a working-directory change are re-checked where the group
        // spawns, against the effective directory and bindings.
        authorize_model_file_params(
            registry,
            manifest,
            &call.parameters,
            &BTreeMap::<String, Value>::new(),
            cwd,
            cwd_mode.is_dynamic(),
        )?;
        let binary = if backend != AppletBackend::InProcess
            && (grant.binary_sha256.is_some()
                || manifest.binary_sha256().is_some()
                || native_sandbox)
        {
            let requested = manifest.binary_for(call);
            if cwd_mode.is_dynamic()
                && !requested.starts_with('@')
                && !Path::new(requested).is_absolute()
            {
                record_preflight_denial(registry, name, "process.exec");
                bail!(
                    "capability policy cannot resolve a relative or PATH executable after a dynamic working-directory change; use an absolute executable path"
                );
            }
            // Resolve exactly what launch resolves: the manifest-anchored
            // executable, never the cwd-anchored legacy path. The grant
            // authorization, manifest-pin hash, and sandbox preflight below
            // all bind this file, and launch executes it.
            let resolved = match crate::runtime::binary_path_for_applet(manifest, call, cwd) {
                Ok(resolved) => resolved,
                Err(error) => {
                    record_preflight_denial(registry, name, "process.exec");
                    return Err(error)
                        .with_context(|| format!("resolving executable for applet {name:?}"));
                }
            };
            Some(resolved)
        } else {
            None
        };
        policy.authorize_validated(
            name,
            false,
            binary.as_deref().unwrap_or_else(|| Path::new("")),
            Some(ContractView {
                version: contract.version,
                capabilities: &contract.capabilities,
                effects: &contract.effects,
            }),
            Some(registry),
        )?;
        if let Some(expected) = manifest.binary_sha256() {
            let pinned = binary.as_deref().ok_or_else(|| {
                anyhow!(
                    "manifest binary_sha256 requires a resolvable executable for applet {name:?}"
                )
            })?;
            let actual = sha256_file(pinned)
                .with_context(|| format!("hashing executable for applet {name:?}"))?;
            if !actual.eq_ignore_ascii_case(expected) {
                bail!("manifest binary hash mismatch for applet {name:?}");
            }
        }
        if native_sandbox {
            if cwd_mode.is_dynamic() {
                record_preflight_denial(registry, name, "sandbox.enforce");
                bail!(
                    "required sandbox cannot preflight a program with dynamic working-directory changes"
                );
            }
            let binary = binary
                .as_deref()
                .expect("sandbox preflight resolved binary");
            sandboxes.push((
                declared_sandbox_grant(grant, &contract.effects),
                binary.to_path_buf(),
                name,
            ));
        }
    }
    // Complete declaration authorization for the whole program before probing
    // any sandbox facility, even for an earlier, otherwise authorized applet.
    // A probe failure still denies the run, so it is recorded: otherwise a
    // recorded run could fail with no denied entry in its audit.
    for (grant, binary, name) in sandboxes {
        if probe_sandbox {
            if let Err(error) = preflight_native_sandbox(&grant, &binary, cwd) {
                record_preflight_denial(registry, name, "sandbox.enforce");
                return Err(error)
                    .with_context(|| format!("preflighting required sandbox for applet {name:?}"));
            }
        }
    }
    Ok(())
}

/// The name the child is launched as (argv[0]). Resolution canonicalizes the file that
/// runs, so a catalog-relative binary reached through a symlink would otherwise hand
/// the child its target's name. Multicall dispatch keys on argv[0], so a relative
/// binary keeps its manifest spelling, joined under the manifest directory. The
/// canonical `binary` still runs.
fn launch_argv0(binary: &Path, manifest: Option<&crate::manifest::Manifest>) -> PathBuf {
    let Some(manifest) = manifest else {
        return binary.to_path_buf();
    };
    let spelled = manifest.binary.as_str();
    if spelled.starts_with('@') || Path::new(spelled).is_absolute() || !spelled.contains('/') {
        return binary.to_path_buf();
    }
    match manifest.origin().and_then(Path::parent) {
        Some(parent) => parent.join(spelled),
        None => binary.to_path_buf(),
    }
}

#[cfg(unix)]
fn set_argv0(command: &mut Command, argv0: &Path) {
    use std::os::unix::process::CommandExt;
    command.arg0(argv0);
}

#[cfg(not(unix))]
fn set_argv0(_command: &mut Command, _argv0: &Path) {}

/// Build the child command, applying policy environment filtering and OS
/// sandboxing. Call this at every launch site, including persistent workers.
pub fn command_for<I, S>(
    binary: &Path,
    arguments: I,
    registry: &Registry,
    applet_name: &str,
    cwd: &crate::working_dir::WorkingDirectory,
) -> Result<Command>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    require_execution_policy(registry)?;
    // A confirmed review pins the exact bytes each spawn may run. Pin here —
    // the one check every spawn path reaches before a Command exists,
    // including direct quoted commands and background-job launches — so a
    // binary swapped after the review cannot launch. On Linux the pin holds
    // the hashed descriptor through `exec`; elsewhere it re-hashes by path
    // (SECURITY.md names the residual window). Runs without `--confirm`
    // install no pinning and skip this.
    let pinned = pin_confirmed_executable(registry, binary)?;
    #[cfg(feature = "failpoints")]
    if std::env::var("EXECUTE_TEST_PANIC_APPLET").is_ok_and(|name| name == applet_name) {
        panic!("injected native launch panic");
    }
    // The one check every spawn path reaches before a Command exists. It classifies the
    // manifest binary name, when the applet is registered, and the resolved path.
    // The applet is resolved once and borrowed through launch validation: the
    // privileged-launch check, the inherited-environment fast path, the
    // environment setup and the launch below share this lookup instead of
    // resolving (and cloning the manifest binary) again at each stage.
    let resolved_manifest = registry.resolve(applet_name);
    // Under a run-level model fixture policy or directory, enforce capture
    // restrictions and replay from the configured directory when the call
    // names no fixture of its own. The directory gets the same applet read
    // grant as a per-call `fixture` path, checked before any child spawns.
    let arguments: Vec<OsString> = arguments
        .into_iter()
        .map(|argument| argument.as_ref().to_os_string())
        .collect();
    let is_model_helper = resolved_manifest
        .as_ref()
        .ok()
        .is_some_and(|manifest| manifest.binary == "@execute-model");
    let arguments = if is_model_helper && !model_argv_names_fixture(&arguments) {
        if let Some(dir) = run_model_fixture_dir(registry) {
            authorize_applet_host_path(
                registry,
                applet_name,
                Path::new(&dir),
                HostAccess::Read,
                cwd.path(),
            )?;
            model_arguments_with_run_fixture(arguments, &dir)
        } else if run_model_fixture_policy(registry).is_some() {
            authorize_model_fixture_operation(registry, applet_name, cwd.path(), true)?;
            arguments
        } else {
            arguments
        }
    } else {
        arguments
    };
    let names: Vec<&str> = resolved_manifest
        .as_ref()
        .ok()
        .map(|manifest| manifest.binary.as_str())
        .into_iter()
        .collect();
    check_privileged_launch(registry, &names, binary)?;
    let argv0 = launch_argv0(binary, resolved_manifest.as_ref().ok().copied());
    let configured = registry.host_state::<Option<CapabilityPolicy>>();
    // With no capability policy, command overlay, manifest environment section or declared
    // secret variable, the child environment is exactly the inherited one. The command then
    // carries no environment changes, so std passes `environ` through instead of copying
    // and rebuilding the whole environment for every child.
    let allowlist = match child_environment_allowlist() {
        Ok(allowlist) => allowlist,
        Err(error) => {
            // A malformed ambient allowlist denies the launch before any
            // child exists. Record it so a recorded run names the denial.
            record_preflight_denial(registry, applet_name, "environment.read");
            return Err(error);
        }
    };
    let inherits_environment = configured.as_ref().is_none()
        && allowlist.is_none()
        && !command_overlay_active()
        && resolved_manifest
            .as_ref()
            .ok()
            .is_none_or(|manifest| manifest.environment().is_none())
        && !crate::security::declares_secret_environment(registry, applet_name);
    let environment = if inherits_environment {
        None
    } else {
        let environment = effective_environment_with_manifest(
            registry,
            applet_name,
            resolved_manifest.as_ref().ok().copied(),
        )?;
        Some(apply_command_overlay(registry, applet_name, environment)?)
    };
    let manifest = match resolved_manifest {
        Ok(manifest) => manifest,
        Err(_) if configured.as_ref().is_none() => {
            // Direct quoted commands use a synthetic manifest that is not in
            // the registry. Keep their legacy launch path when no strict
            // capability policy is active.
            let mut command = Command::new(
                pinned
                    .as_ref()
                    .map_or(binary, |pinned| pinned.program(binary)),
            );
            crate::platform::add_arguments(&mut command, arguments);
            set_argv0(&mut command, &argv0);
            if let Some(pinned) = pinned {
                pinned.attach(&mut command, &argv0);
            }
            apply_child_environment(registry, applet_name, &mut command, environment)?;
            cwd.apply(&mut command);
            return Ok(command);
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("resolving applet {applet_name:?} for launch"));
        }
    };
    let backend = manifest.execution_backend();
    if !matches!(
        backend,
        AppletBackend::Command | AppletBackend::JsonLinesWorker
    ) {
        bail!("command launch requested for non-process applet {applet_name:?}");
    }
    // A manifest-level pin is enforced on every launch, with or without a
    // capability policy. It never replaces the policy grant checks below.
    if let Some(expected) = manifest.binary_sha256() {
        let actual = sha256_file(binary)
            .with_context(|| format!("hashing executable for applet {applet_name:?}"))?;
        if !actual.eq_ignore_ascii_case(expected) {
            bail!("manifest binary hash mismatch for applet {applet_name:?}");
        }
    }
    if let Err(error) = validate_environment_backend(manifest) {
        record_preflight_denial(registry, &manifest.name, "environment.overlay");
        return Err(error);
    }
    let Some(policy) = configured.as_ref() else {
        let mut command = Command::new(
            pinned
                .as_ref()
                .map_or(binary, |pinned| pinned.program(binary)),
        );
        crate::platform::add_arguments(&mut command, arguments);
        set_argv0(&mut command, &argv0);
        if let Some(pinned) = pinned {
            pinned.attach(&mut command, &argv0);
        }
        apply_child_environment(registry, applet_name, &mut command, environment)?;
        cwd.apply(&mut command);
        return Ok(command);
    };
    if let Err(error) = policy.validate() {
        record_invalid_policy(registry, applet_name, "applet.invoke");
        return Err(error);
    }
    let Some(grant) = policy.applets.get(applet_name) else {
        record_preflight_denial(registry, applet_name, "applet.invoke");
        bail!("capability policy has no allowlist entry for applet {applet_name:?}");
    };
    authorize_backend_capability(registry, applet_name, grant, "process.exec")?;
    if manifest.name != applet_name {
        record_preflight_denial(registry, applet_name, "applet.invoke");
        bail!("capability policy applet names must use canonical manifest names");
    }
    let Some(contract) = manifest.execution_contract() else {
        record_preflight_denial(registry, applet_name, "applet.invoke");
        bail!("capability policy requires a version-1 contract for applet {applet_name:?}");
    };
    policy.authorize_validated(
        applet_name,
        false,
        binary,
        Some(ContractView {
            version: contract.version,
            capabilities: &contract.capabilities,
            effects: &contract.effects,
        }),
        Some(registry),
    )?;
    let native_sandbox = sandbox_required(registry, grant);
    let enforced;
    let grant = if native_sandbox {
        enforced = declared_sandbox_grant(grant, &contract.effects);
        &enforced
    } else {
        grant
    };
    // Resolve before preflight so an uninstallable bound (for example an
    // address-space limit on macOS) refuses fast, before any probe or child.
    let resource_limits = resolve_resource_limits(registry, applet_name, grant)?;
    if native_sandbox {
        validate_native_enforcement(grant, &contract.effects)?;
        preflight_native_sandbox(grant, binary, cwd)
            .with_context(|| format!("preflighting required sandbox for applet {applet_name:?}"))?;
    }
    let mut command = if native_sandbox {
        // The sandbox wrapper executes the binary by path inside the
        // sandbox, where a held descriptor of this process does not name
        // the file; the pin above still re-hashed the reviewed bytes, and
        // SECURITY.md names the residual hash-to-`exec` window here.
        // On Linux the pin owns an open descriptor, so release it before the
        // sandbox spawn. Elsewhere the pin is empty and `drop` would be a no-op.
        #[cfg(target_os = "linux")]
        drop(pinned);
        crate::platform::sandbox::command(binary, arguments, grant, cwd)
            .map_err(|error| SandboxRefused(format!("{error:#}")))?
    } else {
        let mut command = Command::new(
            pinned
                .as_ref()
                .map_or(binary, |pinned| pinned.program(binary)),
        );
        crate::platform::add_arguments(&mut command, arguments);
        set_argv0(&mut command, &argv0);
        if let Some(pinned) = pinned {
            pinned.attach(&mut command, &argv0);
        }
        command
    };
    #[cfg(unix)]
    if let Some(limits) = resource_limits {
        use std::os::unix::process::CommandExt;
        // SAFETY: the hook captures only the resolved `Copy` limits and calls
        // `install_child_resource_limits`, which performs only
        // async-signal-safe `setrlimit` calls on stack values. A failed
        // install fails the spawn, so the child never runs unbounded. Hooks
        // stack, so later `pre_exec` closures (terminal foreground setup)
        // still run.
        unsafe {
            command.pre_exec(move || install_child_resource_limits(&limits));
        }
    }
    #[cfg(not(unix))]
    let _ = resource_limits;
    apply_child_environment(registry, applet_name, &mut command, environment)?;
    cwd.apply(&mut command);
    Ok(command)
}

/// Give a child its computed environment, registering declared secret values first. `None`
/// means the child inherits the process environment unchanged.
fn apply_child_environment(
    registry: &Registry,
    applet_name: &str,
    command: &mut Command,
    environment: Option<Vec<(OsString, OsString)>>,
) -> Result<()> {
    let Some(environment) = environment else {
        return Ok(());
    };
    crate::security::capture_declared_environment_secrets(registry, applet_name, &environment)
        .map_err(|_| anyhow!("could not register declared child environment secrets"))?;
    command.env_clear().envs(environment);
    Ok(())
}

/// Whether an `and environment` / `and without environment` overlay is active for the
/// command being launched on this thread.
fn command_overlay_active() -> bool {
    COMMAND_ENV_OVERLAY.with(|cell| cell.borrow().is_some())
}

/// PATH supplied by the active command overlay, when it changes PATH. An unset
/// PATH is represented by an empty value so lookup cannot silently fall back to
/// the interpreter's inherited PATH.
pub(crate) fn command_overlay_path() -> Option<OsString> {
    COMMAND_ENV_OVERLAY.with(|cell| {
        let overlay = cell.borrow();
        let overlay = overlay.as_ref()?;
        if overlay
            .unset
            .iter()
            .any(|name| same_environment_name(OsStr::new(name), "PATH"))
        {
            return Some(OsString::new());
        }
        overlay
            .set
            .iter()
            .find(|(name, _)| same_environment_name(OsStr::new(name), "PATH"))
            .map(|(_, value)| OsString::from(value))
    })
}

pub use crate::home::expand_home_path;

/// Per-command environment changes from `and environment {...}` and
/// `and without environment [...]`. Set values are secrets for redaction: they
/// are registered as they are applied, and explain and trace show names only.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommandEnvOverlay {
    pub set: BTreeMap<String, String>,
    pub unset: Vec<String>,
}

thread_local! {
    static COMMAND_ENV_OVERLAY: std::cell::RefCell<Option<CommandEnvOverlay>> =
        const { std::cell::RefCell::new(None) };
}

/// Installs one command's overlay for the current thread. The previous overlay
/// is restored when the guard drops, even on error.
pub struct CommandEnvScope(Option<CommandEnvOverlay>);

impl CommandEnvScope {
    pub fn enter(overlay: Option<CommandEnvOverlay>) -> Self {
        Self(COMMAND_ENV_OVERLAY.with(|cell| cell.replace(overlay)))
    }
}

impl Drop for CommandEnvScope {
    fn drop(&mut self) {
        let previous = self.0.take();
        COMMAND_ENV_OVERLAY.with(|cell| {
            cell.replace(previous);
        });
    }
}

/// Apply the active overlay to a launch environment. Unsets remove names first.
/// Each set name must pass the applet's environment grant, and its value is
/// registered with the redactor before the child can receive it.
fn apply_command_overlay(
    registry: &Registry,
    applet_name: &str,
    mut environment: Vec<(OsString, OsString)>,
) -> Result<Vec<(OsString, OsString)>> {
    let Some(overlay) = COMMAND_ENV_OVERLAY.with(|cell| cell.borrow().clone()) else {
        return Ok(environment);
    };
    for name in &overlay.unset {
        environment.retain(|(existing, _)| !same_environment_name(existing, name));
    }
    for (name, value) in &overlay.set {
        authorize_environment_override(registry, applet_name, name)?;
        crate::security::secret_redactor(registry)
            .register(
                value.as_bytes(),
                &std::sync::atomic::AtomicBool::new(false),
                None,
            )
            .map_err(|_| anyhow!("could not register a command environment value as a secret"))?;
        environment.retain(|(existing, _)| !same_environment_name(existing, name));
        environment.push((OsString::from(name), OsString::from(value)));
    }
    environment.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(environment)
}

/// Resolve the complete per-applet child environment. The caller applies the
/// returned snapshot to one child only; this function never mutates the host
/// process environment. Values are intentionally not included in diagnostics.
pub fn effective_environment(
    registry: &Registry,
    applet_name: &str,
) -> Result<Vec<(OsString, OsString)>> {
    let configured = registry.host_state::<Option<CapabilityPolicy>>();
    let manifest = match registry.resolve(applet_name) {
        Ok(manifest) => Some(manifest),
        Err(error) if configured.as_ref().is_none() => {
            // Direct quoted commands have no registered manifest, but still use
            // the same ambient environment restrictions as named applets.
            let _ = error;
            None
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("resolving applet {applet_name:?} environment"));
        }
    };
    effective_environment_for_manifest(registry, applet_name, &configured, manifest)
}

/// The child environment a cached invocation launches with: the applet's
/// effective environment with the active command overlay (workflow-scoped or
/// per-command) applied exactly as `command_for` applies it. Cache identity
/// hashes this result, so overlay sets and unsets change the key.
pub(crate) fn effective_environment_for_cache(
    registry: &Registry,
    applet_name: &str,
) -> Result<Vec<(OsString, OsString)>> {
    let environment = effective_environment(registry, applet_name)?;
    apply_command_overlay(registry, applet_name, environment)
}

/// Environment setup for a manifest the caller already resolved: `command_for`
/// passes the applet it borrowed for launch validation so one spawn resolves
/// the registry once instead of again here. A missing manifest falls back to
/// the same registry lookup, so direct commands and diagnostics are unchanged.
fn effective_environment_with_manifest(
    registry: &Registry,
    applet_name: &str,
    cached: Option<&crate::manifest::Manifest>,
) -> Result<Vec<(OsString, OsString)>> {
    let configured = registry.host_state::<Option<CapabilityPolicy>>();
    let manifest = match cached {
        Some(manifest) => Some(manifest),
        None => match registry.resolve(applet_name) {
            Ok(manifest) => Some(manifest),
            Err(error) if configured.as_ref().is_none() => {
                let _ = error;
                None
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("resolving applet {applet_name:?} environment"));
            }
        },
    };
    effective_environment_for_manifest(registry, applet_name, &configured, manifest)
}

fn effective_environment_for_manifest(
    registry: &Registry,
    applet_name: &str,
    configured: &Option<CapabilityPolicy>,
    manifest: Option<&crate::manifest::Manifest>,
) -> Result<Vec<(OsString, OsString)>> {
    if let Some(manifest) = manifest {
        if let Err(error) = validate_environment_backend(manifest) {
            record_preflight_denial(registry, &manifest.name, "environment.overlay");
            return Err(error);
        }
    }

    let allowlist = match child_environment_allowlist() {
        Ok(allowlist) => allowlist,
        Err(error) => {
            record_policy_decision(
                registry,
                applet_name,
                "environment.read",
                None,
                PolicyRisk::High,
                PolicyDecisionOutcome::Denied,
                PolicyDecisionReason::CapabilityNotGranted,
            );
            return Err(error);
        }
    };
    let mut environment = std::env::vars_os()
        .filter(|(name, _)| {
            // Windows process blocks carry cmd-internal drive-cwd markers (`=C:`,
            // `=ExitCode`, ...). Win32 forbids `=` as the first character of a
            // real variable name, so these are never legitimate applet input;
            // worse, their values go stale when the child runs in another
            // directory, and the worker backend refuses `=` in key names.
            #[cfg(windows)]
            if name.as_encoded_bytes().starts_with(b"=") {
                return false;
            }
            environment_name_allowed(configured.as_ref(), applet_name, name)
                && allowlist.as_ref().is_none_or(|list| {
                    list.iter()
                        .any(|allowed| same_environment_name(name, allowed))
                })
        })
        .collect::<Vec<_>>();
    if let Some(policy) = configured.as_ref() {
        if let Err(error) = policy.validate() {
            record_invalid_policy(registry, applet_name, "environment.read");
            return Err(error);
        }
        if !policy.applets.contains_key(applet_name) {
            record_policy_decision(
                registry,
                applet_name,
                "environment.read",
                None,
                PolicyRisk::High,
                PolicyDecisionOutcome::Denied,
                PolicyDecisionReason::MissingGrant,
            );
            bail!("capability policy has no allowlist entry for applet {applet_name:?}");
        }
    }

    if let Some(overlay) = manifest.and_then(|manifest| manifest.environment()) {
        for name in &overlay.unset {
            environment.retain(|(existing, _)| !same_environment_name(existing, name));
        }
        for (name, value) in &overlay.set {
            authorize_environment_override(registry, applet_name, name)?;
            environment.retain(|(existing, _)| !same_environment_name(existing, name));
            environment.push((OsString::from(name), OsString::from(value)));
        }
    }
    environment.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(environment)
}

/// Optional ambient child-environment allowlist, selected by the host. An empty
/// value clears the ambient environment. A malformed value fails closed.
fn child_environment_allowlist() -> Result<Option<Vec<String>>> {
    let Some(value) = std::env::var_os("EXECUTE_CHILD_ENV_ALLOW") else {
        return Ok(None);
    };
    let value = value
        .to_str()
        .ok_or_else(|| anyhow!("EXECUTE_CHILD_ENV_ALLOW must be UTF-8"))?;
    parse_child_environment_allowlist(value).map(Some)
}

/// Parse and validate the host's comma-separated native child environment allowlist.
/// The empty string means clear the environment; command-line callers use
/// `--clear-env` for that case.
pub fn parse_child_environment_allowlist(value: &str) -> Result<Vec<String>> {
    if value.len() > 8192 {
        bail!("EXECUTE_CHILD_ENV_ALLOW exceeds the 8192-byte limit");
    }
    if value.is_empty() {
        return Ok(Vec::new());
    }
    let mut names = Vec::new();
    for name in value.split(',') {
        let mut bytes = name.bytes();
        let valid = bytes
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
            && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_');
        if !valid || is_loader_variable(name) {
            bail!("EXECUTE_CHILD_ENV_ALLOW contains an invalid or loader-sensitive name");
        }
        if names.len() == 256 {
            bail!("EXECUTE_CHILD_ENV_ALLOW exceeds the 256-name limit");
        }
        names.push(name.to_owned());
    }
    Ok(names)
}

/// Apply the host's optional ambient allowlist to a directly launched helper.
/// Unlike applet launches, these helpers have no per-applet policy or overlays.
/// A malformed allowlist fails closed without an audit entry: this helper
/// takes no registry, so there is no policy log to record into.
pub fn apply_host_child_environment(command: &mut Command) -> Result<()> {
    if let Some(allowlist) = child_environment_allowlist()? {
        let environment = std::env::vars_os().filter(|(name, _)| {
            allowlist
                .iter()
                .any(|allowed| same_environment_name(name, allowed))
        });
        command.env_clear().envs(environment);
    }
    Ok(())
}

fn environment_name_allowed(
    policy: Option<&CapabilityPolicy>,
    applet_name: &str,
    variable: &OsStr,
) -> bool {
    let Some(policy) = policy else {
        return true;
    };
    let Some(variable) = variable.to_str() else {
        return false;
    };
    policy
        .applets
        .get(applet_name)
        .is_some_and(|grant| environment_name_granted(grant, variable))
}

/// Variables the dynamic loader reads before the program runs.
fn is_loader_variable(name: &str) -> bool {
    name.starts_with("LD_") || name.starts_with("DYLD_")
}

fn environment_name_granted(grant: &AppletGrant, variable: &str) -> bool {
    grant.environment.iter().any(|allowed| {
        if cfg!(windows) {
            allowed.eq_ignore_ascii_case(variable)
        } else {
            allowed == variable
        }
    })
}

#[cfg(windows)]
fn same_environment_name(left: &OsStr, right: &str) -> bool {
    left.to_str()
        .is_some_and(|left| left.eq_ignore_ascii_case(right))
}

#[cfg(not(windows))]
fn same_environment_name(left: &OsStr, right: &str) -> bool {
    left == OsStr::new(right)
}

fn authorize_environment_override(
    registry: &Registry,
    applet_name: &str,
    variable_name: &str,
) -> Result<()> {
    let allowlist = match child_environment_allowlist() {
        Ok(allowlist) => allowlist,
        Err(error) => {
            // A malformed ambient allowlist denies the override before any
            // policy is consulted. Record it so a recorded run names the
            // denial instead of failing silent.
            record_policy_decision(
                registry,
                applet_name,
                "environment.set",
                None,
                PolicyRisk::High,
                PolicyDecisionOutcome::Denied,
                PolicyDecisionReason::CapabilityNotGranted,
            );
            return Err(error);
        }
    };
    if let Some(allowlist) = allowlist {
        if !allowlist
            .iter()
            .any(|name| same_environment_name(OsStr::new(name), variable_name))
        {
            // The ambient allowlist refused the override before any policy is
            // consulted. The denial is still an audit entry, so the log states
            // what happened instead of staying silent about it.
            record_policy_decision(
                registry,
                applet_name,
                "environment.set",
                None,
                PolicyRisk::High,
                PolicyDecisionOutcome::Denied,
                PolicyDecisionReason::CapabilityNotGranted,
            );
            bail!("environment override {variable_name:?} is not in EXECUTE_CHILD_ENV_ALLOW");
        }
    }
    let configured = registry.host_state::<Option<CapabilityPolicy>>();
    let Some(policy) = configured.as_ref() else {
        // Without a policy, every other name is the author's choice (the Bash trust
        // model). The dynamic loader's variables change code that runs before the
        // program starts, so a binding or a manifest cannot set them. Both the
        // denial and the allowance are audit entries, so the log states what
        // happened instead of staying silent about it.
        if is_loader_variable(variable_name) {
            record_policy_decision(
                registry,
                applet_name,
                "environment.set",
                None,
                PolicyRisk::High,
                PolicyDecisionOutcome::Denied,
                PolicyDecisionReason::MissingGrant,
            );
            bail!(
                "{variable_name} is read by the dynamic loader before the program starts; a program cannot set it"
            );
        }
        record_policy_decision(
            registry,
            applet_name,
            "environment.set",
            None,
            PolicyRisk::Low,
            PolicyDecisionOutcome::Approved,
            PolicyDecisionReason::NoPolicyConfigured,
        );
        return Ok(());
    };
    if let Err(error) = policy.validate() {
        record_invalid_policy(registry, applet_name, "environment.set");
        return Err(error);
    }
    let allowed = policy
        .applets
        .get(applet_name)
        .is_some_and(|grant| environment_name_granted(grant, variable_name));
    record_policy_decision(
        registry,
        applet_name,
        "environment.set",
        None,
        PolicyRisk::High,
        if allowed {
            PolicyDecisionOutcome::Approved
        } else {
            PolicyDecisionOutcome::Denied
        },
        if allowed {
            PolicyDecisionReason::PolicyMatched
        } else {
            PolicyDecisionReason::CapabilityNotGranted
        },
    );
    if allowed {
        Ok(())
    } else {
        bail!(
            "capability policy denies setting an environment variable for applet {applet_name:?}"
        );
    }
}

impl CapabilityPolicy {
    /// Canonical content digest of the parsed policy: the SHA-256 of its
    /// canonical JSON encoding. Run records store this digest so a reviewer
    /// can tell which policy produced an allow/deny log. The digest records
    /// no grant, path, or other policy content, but it is an unsalted hash:
    /// it cannot be reversed, yet it confirms a guessed policy (cheap for a
    /// small policy space), so it names the policy without hiding it from
    /// someone who can guess it.
    pub fn canonical_digest(&self) -> String {
        let encoded =
            serde_json::to_vec(self).expect("a validated capability policy is serializable");
        crate::security::hex_encode(Sha256::digest(encoded).as_slice())
    }
}

/// Stable per-applet policy identity for persistent-worker cache keys. A
/// replaced registry grant must never reuse a worker spawned under old rights.
pub fn policy_fingerprint(registry: &Registry, applet_name: &str) -> Result<Option<[u8; 32]>> {
    let configured = registry.host_state::<Option<CapabilityPolicy>>();
    let Some(policy) = configured.as_ref() else {
        return Ok(None);
    };
    if let Err(error) = policy.validate() {
        record_invalid_policy(registry, applet_name, "applet.invoke");
        return Err(error);
    }
    let Some(grant) = policy.applets.get(applet_name) else {
        record_preflight_denial(registry, applet_name, "applet.invoke");
        bail!("capability policy has no allowlist entry for applet {applet_name:?}");
    };
    let encoded = serde_json::to_vec(grant).context("encoding capability grant identity")?;
    let digest = Sha256::digest(encoded);
    Ok(Some(digest.into()))
}

/// Filter a captured worker environment with the active applet grant. `None`
/// means no policy is active and preserves legacy full inheritance.
pub fn filter_environment<I>(
    registry: &Registry,
    applet_name: &str,
    environment: I,
) -> Result<Option<Vec<(OsString, OsString)>>>
where
    I: IntoIterator<Item = (OsString, OsString)>,
{
    let configured = registry.host_state::<Option<CapabilityPolicy>>();
    let Some(policy) = configured.as_ref() else {
        return Ok(None);
    };
    if let Err(error) = policy.validate() {
        record_invalid_policy(registry, applet_name, "environment.read");
        return Err(error);
    }
    let Some(grant) = policy.applets.get(applet_name) else {
        record_preflight_denial(registry, applet_name, "environment.read");
        bail!("capability policy has no allowlist entry for applet {applet_name:?}");
    };
    let mut filtered = Vec::new();
    for (name, value) in environment {
        if name
            .to_str()
            .is_some_and(|name| environment_name_granted(grant, name))
        {
            filtered.push((name, value));
        }
    }
    Ok(Some(filtered))
}

/// Check permission before host code reads one environment variable for an
/// applet, including explicit remote bearer credentials. Values are never
/// included in diagnostics.
pub fn authorize_environment_variable(
    registry: &Registry,
    applet_name: &str,
    variable_name: &str,
) -> Result<()> {
    let configured = registry.host_state::<Option<CapabilityPolicy>>();
    let Some(policy) = configured.as_ref() else {
        record_policy_decision(
            registry,
            applet_name,
            "environment.read",
            None,
            PolicyRisk::Low,
            PolicyDecisionOutcome::Approved,
            PolicyDecisionReason::NoPolicyConfigured,
        );
        return Ok(());
    };
    if let Err(error) = policy.validate() {
        record_invalid_policy(registry, applet_name, "environment.read");
        return Err(error);
    }
    let allowed = policy
        .applets
        .get(applet_name)
        .is_some_and(|grant| environment_name_granted(grant, variable_name));
    record_policy_decision(
        registry,
        applet_name,
        "environment.read",
        None,
        PolicyRisk::High,
        if allowed {
            PolicyDecisionOutcome::Approved
        } else {
            PolicyDecisionOutcome::Denied
        },
        if allowed {
            PolicyDecisionReason::PolicyMatched
        } else {
            PolicyDecisionReason::CapabilityNotGranted
        },
    );
    if allowed {
        Ok(())
    } else {
        bail!("capability policy denies environment access for applet {applet_name:?}");
    }
}

/// Authorize the scheme/host/effective-port origin used by a host-managed
/// remote applet. Redirects and proxy behavior must remain disabled by the
/// transport layer.
pub fn authorize_network_endpoint(
    registry: &Registry,
    applet_name: &str,
    endpoint: &str,
) -> Result<()> {
    let configured = registry.host_state::<Option<CapabilityPolicy>>();
    let Some(policy) = configured.as_ref() else {
        record_policy_decision(
            registry,
            applet_name,
            "network.connect",
            None,
            PolicyRisk::Low,
            PolicyDecisionOutcome::Approved,
            PolicyDecisionReason::NoPolicyConfigured,
        );
        return Ok(());
    };
    if let Err(error) = policy.validate() {
        record_invalid_policy(registry, applet_name, "network.connect");
        return Err(error);
    }
    let Some(grant) = policy.applets.get(applet_name) else {
        record_policy_decision(
            registry,
            applet_name,
            "network.connect",
            None,
            PolicyRisk::High,
            PolicyDecisionOutcome::Denied,
            PolicyDecisionReason::MissingGrant,
        );
        bail!("capability policy has no allowlist entry for applet {applet_name:?}");
    };
    let manifest = registry
        .resolve(applet_name)
        .with_context(|| format!("resolving applet {applet_name:?} for network access"))?;
    if manifest.name != applet_name || manifest.execution_backend() != AppletBackend::Remote {
        // No grant covers a non-canonical or non-remote applet, so the denial
        // is recorded with the same outcome as a missing grant.
        record_policy_decision(
            registry,
            applet_name,
            "network.connect",
            None,
            PolicyRisk::High,
            PolicyDecisionOutcome::Denied,
            PolicyDecisionReason::MissingGrant,
        );
        bail!("network endpoint authorization applies only to canonical remote applets");
    }
    let contract = manifest.execution_contract().ok_or_else(|| {
        anyhow!("capability policy requires a version-1 contract for applet {applet_name:?}")
    })?;
    if contract.version != 1 || !grant.capabilities.contains("network.connect") || !grant.network {
        record_policy_decision(
            registry,
            applet_name,
            "network.connect",
            None,
            PolicyRisk::High,
            PolicyDecisionOutcome::Denied,
            PolicyDecisionReason::CapabilityNotGranted,
        );
        bail!("capability policy denies network access for applet {applet_name:?}");
    }
    let parsed_endpoint = match parse_http_url(endpoint, "remote endpoint") {
        Ok(endpoint) => endpoint,
        Err(error) => {
            record_policy_decision(
                registry,
                applet_name,
                "network.connect",
                None,
                PolicyRisk::High,
                PolicyDecisionOutcome::Denied,
                PolicyDecisionReason::NetworkOriginNotGranted,
            );
            return Err(error);
        }
    };
    if parsed_endpoint.fragment {
        record_policy_decision(
            registry,
            applet_name,
            "network.connect",
            None,
            PolicyRisk::High,
            PolicyDecisionOutcome::Denied,
            PolicyDecisionReason::NetworkOriginNotGranted,
        );
        bail!("remote endpoint must not contain a fragment");
    }
    let origin = canonical_http_origin(endpoint)?;
    let allowed = network_origin_is_granted(grant, &origin);
    record_policy_decision(
        registry,
        applet_name,
        "network.connect",
        Some(&origin),
        PolicyRisk::High,
        if allowed {
            PolicyDecisionOutcome::Approved
        } else {
            PolicyDecisionOutcome::Denied
        },
        if allowed {
            PolicyDecisionReason::PolicyMatched
        } else {
            PolicyDecisionReason::NetworkOriginNotGranted
        },
    );
    if !allowed {
        bail!("capability policy denies the remote endpoint origin");
    }
    // Fail fast on non-public literal hosts even though the transport pins
    // the resolved set again at connect time. Only an explicitly listed
    // origin preserves a private destination; a broad empty-list grant does
    // not. Hostnames that look benign pass here and are pinned at the
    // resolver, which stops DNS rebinding.
    let granted = if grant.network_origins.contains(&origin) {
        BTreeSet::from([origin.clone()])
    } else {
        BTreeSet::new()
    };
    // An active policy is the only authority over private destinations: the
    // manifest's allow_loopback_http_fixture flag never authorizes loopback
    // here. A loopback origin passes only through the explicit grant above.
    let allow_loopback = false;
    if let Err(denied) =
        ssrf::check_endpoint_host(&parsed_endpoint.host, &origin, allow_loopback, &granted)
    {
        record_policy_decision(
            registry,
            applet_name,
            "network.connect",
            Some(&origin),
            PolicyRisk::High,
            PolicyDecisionOutcome::Denied,
            PolicyDecisionReason::NetworkOriginNotGranted,
        );
        bail!("capability policy refuses non-public remote endpoint host: {denied}");
    }
    Ok(())
}

/// Canonical names of the in-process HTTP applets governed by network
/// capability grants, origin allowlists, and data-flow policies.
pub const HTTP_APPLET_NAMES: &[&str] = &["http.request", "http.get", "http.download"];

/// Standard HTTP header names whose values carry credentials or session state.
/// Matched case-insensitively for redaction, data-flow promotion, and
/// cross-origin redirect stripping.
const SENSITIVE_HTTP_HEADERS: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "cookie",
    "set-cookie",
    "x-api-key",
    "api-key",
    "x-auth-token",
    "x-access-token",
    "x-secret",
    "x-session-token",
    "x-csrf-token",
    "x-xsrf-token",
    "private-token",
    "www-authenticate",
    "proxy-authenticate",
];

/// Canonical placeholder used when redacting sensitive HTTP header values.
pub const REDACTED_HEADER_VALUE: &str = "[REDACTED]";

/// Whether `name` is a standard credential-bearing HTTP header (case-insensitive).
pub fn is_sensitive_http_header(name: &str) -> bool {
    SENSITIVE_HTTP_HEADERS
        .iter()
        .any(|header| header.eq_ignore_ascii_case(name))
}

/// Whether `name` is a standard credential-bearing HTTP header or explicitly
/// listed in `extra_secret_headers` (case-insensitive).
pub fn is_sensitive_http_header_with_extra(name: &str, extra_secret_headers: &[String]) -> bool {
    is_sensitive_http_header(name)
        || extra_secret_headers
            .iter()
            .any(|header| header.eq_ignore_ascii_case(name))
}

/// Return a copy of `headers` with every sensitive header value replaced by
/// [`REDACTED_HEADER_VALUE`]. Header names and order are preserved.
pub fn redact_http_headers(
    headers: &[(String, String)],
    extra_secret_headers: &[String],
) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(name, value)| {
            if is_sensitive_http_header_with_extra(name, extra_secret_headers) {
                (name.clone(), REDACTED_HEADER_VALUE.to_owned())
            } else {
                (name.clone(), value.clone())
            }
        })
        .collect()
}

/// Authorize one HTTP(S) request URL made by an in-process HTTP applet
/// (`http.request`, `http.get`, `http.download`), before any connection to its
/// origin. The rules match `authorize_network_endpoint` (grant, origin
/// allowlist, by-name SSRF check, data-flow sink), but the applet has no
/// remote-backend manifest, so the grant is looked up by `applet_name` alone.
/// The caller runs this once for the request and once per redirect hop.
///
/// `allow_loopback` is true only for the loopback fixture switch. Returns
/// whether this origin is listed explicitly in `network_origins`: only a
/// listed origin preserves a non-public destination at connect time.
/// Like the remote path, an absent policy approves the origin here while the
/// connect-time SSRF guard still applies.
pub fn authorize_http_origin(
    registry: &Registry,
    applet_name: &str,
    url: &str,
    allow_loopback: bool,
    sensitivities: &SensitivitySet,
) -> Result<bool> {
    let configured = registry.host_state::<Option<CapabilityPolicy>>();
    let Some(policy) = configured.as_ref() else {
        record_policy_decision(
            registry,
            applet_name,
            "network.connect",
            None,
            PolicyRisk::Low,
            PolicyDecisionOutcome::Approved,
            PolicyDecisionReason::NoPolicyConfigured,
        );
        crate::security::authorize_data_flow_set(registry, applet_name, url, sensitivities)?;
        return Ok(false);
    };
    if let Err(error) = policy.validate() {
        record_invalid_policy(registry, applet_name, "network.connect");
        return Err(error);
    }
    let Some(grant) = policy.applets.get(applet_name) else {
        record_policy_decision(
            registry,
            applet_name,
            "network.connect",
            None,
            PolicyRisk::High,
            PolicyDecisionOutcome::Denied,
            PolicyDecisionReason::MissingGrant,
        );
        bail!("capability policy has no allowlist entry for applet {applet_name:?}");
    };
    if !grant.network || !grant.capabilities.contains("network.connect") {
        record_policy_decision(
            registry,
            applet_name,
            "network.connect",
            None,
            PolicyRisk::High,
            PolicyDecisionOutcome::Denied,
            PolicyDecisionReason::CapabilityNotGranted,
        );
        bail!("capability policy denies network access for applet {applet_name:?}");
    }
    let parsed = parse_http_url(url, "HTTP request URL")?;
    if parsed.fragment {
        bail!("HTTP request URL must not contain a fragment");
    }
    let origin = parsed.origin.clone();
    let allowed = network_origin_is_granted(grant, &origin);
    record_policy_decision(
        registry,
        applet_name,
        "network.connect",
        Some(&origin),
        PolicyRisk::High,
        if allowed {
            PolicyDecisionOutcome::Approved
        } else {
            PolicyDecisionOutcome::Denied
        },
        if allowed {
            PolicyDecisionReason::PolicyMatched
        } else {
            PolicyDecisionReason::NetworkOriginNotGranted
        },
    );
    if !allowed {
        bail!("capability policy denies the HTTP request origin {origin}");
    }
    let listed = grant.network_origins.contains(&origin);
    let granted = if listed {
        BTreeSet::from([origin.clone()])
    } else {
        BTreeSet::new()
    };
    if let Err(denied) = ssrf::check_endpoint_host(&parsed.host, &origin, allow_loopback, &granted)
    {
        record_policy_decision(
            registry,
            applet_name,
            "network.connect",
            Some(&origin),
            PolicyRisk::High,
            PolicyDecisionOutcome::Denied,
            PolicyDecisionReason::NetworkOriginNotGranted,
        );
        bail!("capability policy refuses non-public HTTP request host: {denied}");
    }
    crate::security::authorize_data_flow_set(registry, applet_name, url, sensitivities)?;
    Ok(listed)
}

/// Authorize one HTTP(S) request URL while automatically promoting the
/// data-flow sensitivity set to include [`Sensitivity::Secret`] whenever any
/// outgoing header is credential-bearing or listed in `extra_secret_headers`.
pub fn authorize_http_origin_with_headers(
    registry: &Registry,
    applet_name: &str,
    url: &str,
    allow_loopback: bool,
    sensitivities: &SensitivitySet,
    request_headers: &[(String, String)],
    extra_secret_headers: &[String],
) -> Result<bool> {
    let mut effective = sensitivities.clone();
    if request_headers
        .iter()
        .any(|(name, _)| is_sensitive_http_header_with_extra(name, extra_secret_headers))
    {
        effective.insert(Sensitivity::Secret);
    }
    authorize_http_origin(registry, applet_name, url, allow_loopback, &effective)
}

/// Authorize a custom `@execute-model` endpoint against the same policy grants
/// as a remote origin: the applet's `network_origins`, the data-flow sinks for
/// the call's sensitivity, and the fail-closed SSRF guard.
///
/// Only an explicitly listed origin succeeds for a non-public destination; a
/// broad empty-list grant allows the origin for metadata-policy checks but
/// does not preserve it, exactly as for remote applets. Unlisted public
/// origins are denied here too: stdin plus any `api_key_env` credential would
/// otherwise exfiltrate to an arbitrary host. The default provider endpoint
/// (no custom `endpoint` parameter) needs no network-origin grant: reaching
/// the provider is the applet's declared function, and default keys already
/// stay on the default host. Its data-flow sink is still checked, by
/// `authorize_default_model_sink`.
///
/// Returns the canonical origin when the policy explicitly listed it, so the
/// spawn site can convey the grant to the helper; `None` means allowed without
/// an origin grant (or no policy was configured, in which case the helper's
/// own SSRF guard still refuses non-public destinations). Runs before any
/// child spawns and fails closed: an unparsable endpoint, a missing grant, or
/// a resolution-shaped refusal never reaches the transport.
///
/// `allow_loopback` is true only for hermetic `--fixture` runs, which never
/// open a socket: the endpoint selects no transport, so only the fail-fast
/// SSRF by-name refusal applies and loopback literals stay usable without an
/// origin grant, mirroring the helper. Live requests always pass false and
/// need an explicit listing for any non-public destination.
pub fn authorize_model_endpoint(
    registry: &Registry,
    applet_name: &str,
    endpoint: &str,
    sensitivities: &SensitivitySet,
    allow_loopback: bool,
) -> Result<Option<String>> {
    let configured = registry.host_state::<Option<CapabilityPolicy>>();
    let Some(policy) = configured.as_ref() else {
        if !allow_loopback
            && (local_sink_policy(registry).is_some()
                || crate::security::data_flow_policy_active(registry))
        {
            authorize_model_sink(registry, applet_name, endpoint, false, sensitivities)?;
            return Ok(None);
        }
        record_policy_decision(
            registry,
            applet_name,
            "network.connect",
            None,
            PolicyRisk::Low,
            PolicyDecisionOutcome::Approved,
            PolicyDecisionReason::NoPolicyConfigured,
        );
        return Ok(None);
    };
    if let Err(error) = policy.validate() {
        record_invalid_policy(registry, applet_name, "network.connect");
        return Err(error);
    }
    let Some(grant) = policy.applets.get(applet_name) else {
        record_policy_decision(
            registry,
            applet_name,
            "network.connect",
            None,
            PolicyRisk::High,
            PolicyDecisionOutcome::Denied,
            PolicyDecisionReason::MissingGrant,
        );
        bail!("capability policy has no allowlist entry for applet {applet_name:?}");
    };
    let manifest = registry
        .resolve(applet_name)
        .with_context(|| format!("resolving applet {applet_name:?} for network access"))?;
    if manifest.name != applet_name || manifest.binary != "@execute-model" {
        // No grant covers a non-canonical or non-model applet, so the denial
        // is recorded with the same outcome as a missing grant.
        record_policy_decision(
            registry,
            applet_name,
            "network.connect",
            None,
            PolicyRisk::High,
            PolicyDecisionOutcome::Denied,
            PolicyDecisionReason::MissingGrant,
        );
        bail!("model endpoint authorization applies only to canonical model applets");
    }
    if !grant.network || !grant.capabilities.contains("network.connect") {
        record_policy_decision(
            registry,
            applet_name,
            "network.connect",
            None,
            PolicyRisk::High,
            PolicyDecisionOutcome::Denied,
            PolicyDecisionReason::CapabilityNotGranted,
        );
        bail!("capability policy denies network access for applet {applet_name:?}");
    }
    let parsed_endpoint = match parse_http_url(endpoint, "model endpoint") {
        Ok(endpoint) => endpoint,
        Err(error) => {
            record_policy_decision(
                registry,
                applet_name,
                "network.connect",
                None,
                PolicyRisk::High,
                PolicyDecisionOutcome::Denied,
                PolicyDecisionReason::NetworkOriginNotGranted,
            );
            return Err(error);
        }
    };
    if parsed_endpoint.fragment {
        record_policy_decision(
            registry,
            applet_name,
            "network.connect",
            None,
            PolicyRisk::High,
            PolicyDecisionOutcome::Denied,
            PolicyDecisionReason::NetworkOriginNotGranted,
        );
        bail!("model endpoint must not contain a fragment");
    }
    let origin = parsed_endpoint.origin.clone();
    if allow_loopback {
        // Hermetic fixture mode never opens a socket: the endpoint selects no
        // transport, so only the fail-fast SSRF by-name check applies. It
        // still refuses non-public literals, mirroring the helper, while
        // loopback literals stay usable without an origin grant. Network and
        // data-flow grants govern effects that never occur here.
        if let Err(denied) =
            ssrf::check_endpoint_host(&parsed_endpoint.host, &origin, true, &BTreeSet::new())
        {
            record_policy_decision(
                registry,
                applet_name,
                "network.connect",
                Some(&origin),
                PolicyRisk::High,
                PolicyDecisionOutcome::Denied,
                PolicyDecisionReason::NetworkOriginNotGranted,
            );
            bail!("capability policy refuses non-public model endpoint host: {denied}");
        }
        return Ok(None);
    }
    let allowed = network_origin_is_granted(grant, &origin);
    record_policy_decision(
        registry,
        applet_name,
        "network.connect",
        Some(&origin),
        PolicyRisk::High,
        if allowed {
            PolicyDecisionOutcome::Approved
        } else {
            PolicyDecisionOutcome::Denied
        },
        if allowed {
            PolicyDecisionReason::PolicyMatched
        } else {
            PolicyDecisionReason::NetworkOriginNotGranted
        },
    );
    if !allowed {
        bail!("capability policy denies the model endpoint origin");
    }
    // Fail fast on non-public literal hosts even though the helper pins the
    // resolved set again at connect time. Only an explicitly listed origin
    // preserves a private destination; a broad empty-list grant does not.
    // Hostnames that look benign pass here and are pinned by the helper's
    // resolver, which stops DNS rebinding.
    let granted = if grant.network_origins.contains(&origin) {
        BTreeSet::from([origin.clone()])
    } else {
        BTreeSet::new()
    };
    if let Err(denied) =
        ssrf::check_endpoint_host(&parsed_endpoint.host, &origin, allow_loopback, &granted)
    {
        record_policy_decision(
            registry,
            applet_name,
            "network.connect",
            Some(&origin),
            PolicyRisk::High,
            PolicyDecisionOutcome::Denied,
            PolicyDecisionReason::NetworkOriginNotGranted,
        );
        bail!("capability policy refuses non-public model endpoint host: {denied}");
    }
    // The request body plus any explicit credential travels to this origin, so
    // the data-flow policy must authorize the sink for the call's labels.
    // Loopback origins use the `local` sink class when configured.
    authorize_model_sink(registry, applet_name, endpoint, false, sensitivities)?;
    Ok(grant.network_origins.contains(&origin).then_some(origin))
}

/// Authorize the resolved custom `endpoint` parameter of an `@execute-model`
/// applet before its child spawns. Other binaries need no check; an absent
/// endpoint selects the provider default, which needs no origin grant here.
///
/// References resolve through `bindings`; unbound names return `Ok(None)` here
/// and argument resolution rejects them before any spawn. A named `fixture`
/// means the helper replays it without opening a socket, so loopback literals
/// stay usable there, mirroring the helper. Returns the explicitly granted
/// origin, if any, for the spawn site to convey to the helper.
pub fn authorize_model_endpoint_params(
    registry: &Registry,
    manifest: &crate::manifest::Manifest,
    parameters: &BTreeMap<String, Value>,
    bindings: &BTreeMap<String, Value>,
    sensitivities: &SensitivitySet,
) -> Result<Option<String>> {
    if manifest.binary != "@execute-model" {
        return Ok(None);
    }
    let Some(value) = parameters.get("endpoint") else {
        authorize_default_model_sink(registry, manifest, parameters, bindings, sensitivities)?;
        return Ok(None);
    };
    let text = match value {
        Value::String(text) => text.as_str(),
        Value::Reference(binding) => match bindings.get(binding) {
            Some(Value::String(text)) => text.as_str(),
            Some(_) => bail!("model parameter \"endpoint\" must be text"),
            // Unbound here; argument resolution rejects it before spawn.
            None => return Ok(None),
        },
        // Manifest validation rejects non-text values before execution.
        _ => bail!("model parameter \"endpoint\" must be text"),
    };
    // A call replays (hermetic) when it names its own fixture or the run names
    // a fixture directory that the call then uses (no own `fixture` parameter).
    let allow_loopback =
        parameters.contains_key("fixture") || run_model_fixture_dir(registry).is_some();
    authorize_model_endpoint(
        registry,
        &manifest.name,
        text,
        sensitivities,
        allow_loopback,
    )
}

/// Provider default endpoints of the bundled `execute-model` helper, used when a
/// call names no `endpoint`. They must equal `JEV_ENDPOINT` and `OPENAI_ENDPOINT`
/// in `src/models.rs`; that module's tests pin the same literals. This table is
/// not feature-gated, so the data-flow check holds in every build.
const MODEL_PROVIDER_DEFAULT_ENDPOINTS: [(&str, &str); 2] = [
    ("jev", "https://api.typesafe.ai/v1/systemone"),
    ("openai", "https://api.openai.com/v1/responses"),
];

/// Data-flow sink classification for `@execute-model` destinations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelSinkClass {
    /// Loopback-only origins (`127.0.0.0/8`, `::1`, `localhost`).
    Local,
    /// Non-loopback network origins (including provider default hosts).
    Remote,
    /// Hermetic `--fixture` or `--fixture-dir` replay (no egress).
    Fixture,
}

impl ModelSinkClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Remote => "remote",
            Self::Fixture => "fixture",
        }
    }
}

/// Sensitivity labels permitted at loopback-only (`local`) model sinks.
///
/// Loopback origins (`127.0.0.0/8`, `::1`, `localhost`) form a separate sink
/// class from `remote_sinks` so a policy can allow confidential data to a
/// local model server without allowing it to leave the host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalSinkGrant {
    pub allow: BTreeSet<Sensitivity>,
}

impl LocalSinkGrant {
    /// Construct a `local` sink grant from an iterator of allowed labels.
    pub fn new(allow: impl IntoIterator<Item = Sensitivity>) -> Self {
        Self {
            allow: allow.into_iter().collect(),
        }
    }

    /// Parse a strict `{"allow": [...]}` grant object.
    pub fn from_json(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_CAPABILITY_POLICY_BYTES {
            bail!("local sink policy exceeds size limit");
        }
        let grant: Self = serde_json::from_slice(bytes).context("invalid local sink grant JSON")?;
        if grant.allow.is_empty() {
            bail!("local sink grant allow list must not be empty");
        }
        Ok(grant)
    }
}

/// Extract and strictly validate the optional `"local"` sink section from a
/// data-flow policy JSON document. Returns `Ok(None)` when `"local"` is absent.
pub fn parse_local_sink_from_policy_json(bytes: &[u8]) -> Result<Option<LocalSinkGrant>> {
    if bytes.len() > MAX_CAPABILITY_POLICY_BYTES {
        bail!("data-flow policy exceeds size limit");
    }
    let root: serde_json::Value =
        serde_json::from_slice(bytes).context("invalid data-flow policy JSON")?;
    let object = root
        .as_object()
        .ok_or_else(|| anyhow!("data-flow policy root must be a JSON object"))?;
    let Some(local) = object.get("local") else {
        return Ok(None);
    };
    let grant: LocalSinkGrant =
        serde_json::from_value(local.clone()).context("invalid \"local\" sink policy entry")?;
    if grant.allow.is_empty() {
        bail!("local sink grant allow list must not be empty");
    }
    Ok(Some(grant))
}

/// Install or clear the host-configured `local` sink grant for loopback model
/// endpoints on `registry`.
pub fn set_local_sink_policy(registry: &Registry, grant: Option<LocalSinkGrant>) {
    registry.set_host_state(grant);
}

/// Return the host-configured `local` sink grant, if any.
pub fn local_sink_policy(registry: &Registry) -> Option<LocalSinkGrant> {
    registry
        .host_state::<Option<LocalSinkGrant>>()
        .as_ref()
        .clone()
}

/// True when `endpoint` is a valid HTTP(S) URL without fragments whose host is
/// strictly loopback (`127.0.0.0/8`, `::1`, or `localhost` case-insensitively,
/// with an optional trailing dot).
pub fn is_loopback_origin(endpoint: &str) -> bool {
    let Ok(parsed) = parse_http_url(endpoint, "model endpoint") else {
        return false;
    };
    if parsed.fragment {
        return false;
    }
    match ssrf::classify_host(&parsed.host) {
        ssrf::HostClass::LoopbackName => true,
        ssrf::HostClass::BlockedLiteral(ip) => ip.is_loopback(),
        ssrf::HostClass::PublicLiteral(_) | ssrf::HostClass::OtherName => false,
    }
}

/// Classify an `@execute-model` destination into `fixture`, `local`, or `remote`.
pub fn classify_model_sink(endpoint: &str, hermetic: bool) -> ModelSinkClass {
    if hermetic {
        ModelSinkClass::Fixture
    } else if is_loopback_origin(endpoint) {
        ModelSinkClass::Local
    } else {
        ModelSinkClass::Remote
    }
}

/// Data-flow sink decision metadata for one model call, reusable by audit and
/// `explain --json` renderers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelSinkDecision {
    pub origin: String,
    pub sink_class: ModelSinkClass,
    pub labels: Vec<String>,
    pub allowed: bool,
}

fn sensitivity_label_name(label: Sensitivity) -> &'static str {
    match label {
        Sensitivity::Public => "public",
        Sensitivity::Internal => "internal",
        Sensitivity::Confidential => "confidential",
        Sensitivity::Secret => "secret",
        Sensitivity::Unknown => "unknown",
    }
}

fn effective_model_labels(sensitivities: &SensitivitySet) -> BTreeSet<Sensitivity> {
    let labels: BTreeSet<Sensitivity> = sensitivities.iter().collect();
    if labels.is_empty() {
        BTreeSet::from([Sensitivity::Unknown])
    } else {
        labels
    }
}

/// Authorize one `@execute-model` call against the data-flow policy, applying
/// the `local` sink class to loopback origins (`127.0.0.0/8`, `::1`, `localhost`)
/// and exempting hermetic fixture replays (no egress).
///
/// When a `LocalSinkGrant` is installed:
/// - `Fixture` calls are always allowed without egress.
/// - `Local` calls must satisfy `labels ⊆ local.allow`.
/// - `Remote` calls never inherit `local.allow`; if a `DataFlowPolicy` is also
///   active they are checked against `remote_sinks`, and otherwise they fail
///   closed with `PolicyError::DataFlowDenied`.
///
/// When no `LocalSinkGrant` is installed, both `Local` and `Remote` calls
/// delegate directly to [`crate::security::authorize_data_flow_set`].
pub fn authorize_model_sink(
    registry: &Registry,
    subject: &str,
    endpoint: &str,
    hermetic: bool,
    sensitivities: &SensitivitySet,
) -> Result<ModelSinkDecision> {
    let labels_set = effective_model_labels(sensitivities);
    let labels: Vec<String> = labels_set
        .iter()
        .copied()
        .map(sensitivity_label_name)
        .map(str::to_owned)
        .collect();
    if hermetic {
        let origin = canonical_http_origin(endpoint).unwrap_or_else(|_| endpoint.to_owned());
        return Ok(ModelSinkDecision {
            origin,
            sink_class: ModelSinkClass::Fixture,
            labels,
            allowed: true,
        });
    }
    let origin = match canonical_http_origin(endpoint) {
        Ok(origin) => origin,
        Err(_) => {
            record_policy_decision(
                registry,
                subject,
                "network.egress",
                None,
                PolicyRisk::High,
                PolicyDecisionOutcome::Denied,
                PolicyDecisionReason::NetworkOriginNotGranted,
            );
            return Err(crate::security::PolicyError::InvalidOrigin.into());
        }
    };
    let sink_class = classify_model_sink(endpoint, false);
    let local_grant = local_sink_policy(registry);
    match (sink_class, local_grant) {
        (ModelSinkClass::Local, Some(grant)) => {
            let allowed = labels_set.iter().all(|label| grant.allow.contains(label));
            let reason = if allowed {
                PolicyDecisionReason::DataFlowGranted
            } else if labels_set.contains(&Sensitivity::Unknown) {
                PolicyDecisionReason::UnclassifiedDataDenied
            } else {
                PolicyDecisionReason::DataFlowDenied
            };
            record_policy_decision(
                registry,
                subject,
                "network.egress",
                Some(&origin),
                PolicyRisk::Elevated,
                if allowed {
                    PolicyDecisionOutcome::Approved
                } else {
                    PolicyDecisionOutcome::Denied
                },
                reason,
            );
            if allowed {
                Ok(ModelSinkDecision {
                    origin,
                    sink_class,
                    labels,
                    allowed: true,
                })
            } else {
                Err(crate::security::PolicyError::DataFlowDenied.into())
            }
        }
        (ModelSinkClass::Remote, Some(_))
            if !crate::security::data_flow_policy_active(registry) =>
        {
            let reason = if labels_set.contains(&Sensitivity::Unknown) {
                PolicyDecisionReason::UnclassifiedDataDenied
            } else {
                PolicyDecisionReason::DataFlowDenied
            };
            record_policy_decision(
                registry,
                subject,
                "network.egress",
                Some(&origin),
                PolicyRisk::High,
                PolicyDecisionOutcome::Denied,
                reason,
            );
            Err(crate::security::PolicyError::DataFlowDenied.into())
        }
        _ => {
            crate::security::authorize_data_flow_set(registry, subject, endpoint, sensitivities)?;
            Ok(ModelSinkDecision {
                origin,
                sink_class,
                labels,
                allowed: true,
            })
        }
    }
}

/// Enforce data-flow policy rules before persisting labeled values (including
/// model inputs/outputs) to a checkpoint or cache sink.
pub fn authorize_model_persistence(
    registry: &Registry,
    subject: &str,
    kind: crate::security::PersistenceKind,
    sensitivities: &SensitivitySet,
) -> Result<()> {
    crate::security::authorize_persistence_set(registry, subject, kind, sensitivities)?;
    Ok(())
}

/// Enforce `persistence.checkpoint` data-flow policy checks on labeled values.
pub fn authorize_checkpoint_persistence(
    registry: &Registry,
    subject: &str,
    sensitivities: &SensitivitySet,
) -> Result<()> {
    authorize_model_persistence(
        registry,
        subject,
        crate::security::PersistenceKind::Checkpoint,
        sensitivities,
    )
}

/// Enforce `persistence.cache` data-flow policy checks on labeled values.
pub fn authorize_cache_persistence(
    registry: &Registry,
    subject: &str,
    sensitivities: &SensitivitySet,
) -> Result<()> {
    authorize_model_persistence(
        registry,
        subject,
        crate::security::PersistenceKind::Cache,
        sensitivities,
    )
}

/// Authorize the data-flow sink of a model call that uses the provider default
/// endpoint (no `endpoint` parameter). The request body and any provider key
/// travel to the provider's default origin, so an active data-flow policy must
/// grant the call's labels there. Hermetic `fixture` replays never open a
/// socket and are not checked.
///
/// The provider and any `--endpoint` are read from the argv the helper will
/// receive. Every named provider's default origin and every `--endpoint` value
/// are checked, so the decision covers whichever destination the helper uses.
fn authorize_default_model_sink(
    registry: &Registry,
    manifest: &crate::manifest::Manifest,
    parameters: &BTreeMap<String, Value>,
    bindings: &BTreeMap<String, Value>,
    sensitivities: &SensitivitySet,
) -> Result<()> {
    let hermetic = parameters.contains_key("fixture") || run_model_fixture_dir(registry).is_some();
    if hermetic
        || (!crate::security::data_flow_policy_active(registry)
            && local_sink_policy(registry).is_none())
    {
        return Ok(());
    }
    let mut values = BTreeMap::new();
    for (name, value) in parameters {
        let resolved = match value {
            Value::Reference(binding) => match bindings.get(binding) {
                Some(bound) => bound.clone(),
                None => bail!("model parameter {name:?} references an unbound name"),
            },
            other => other.clone(),
        };
        values.insert(name.clone(), resolved);
    }
    let argv = manifest.build_arguments(&values)?;
    let mut providers: Vec<&str> = argv
        .windows(2)
        .filter(|pair| pair[0] == "--provider")
        .map(|pair| pair[1].as_str())
        .collect();
    // The helper's own default provider when no `--provider` argument is given.
    if providers.is_empty() {
        providers.push("jev");
    }
    for provider in providers {
        // Unknown provider names are refused by the helper's argument parser
        // before any socket opens, so only the known defaults need a sink.
        if let Some((_, endpoint)) = MODEL_PROVIDER_DEFAULT_ENDPOINTS
            .iter()
            .find(|(name, _)| *name == provider)
        {
            authorize_model_sink(registry, &manifest.name, endpoint, false, sensitivities)?;
        }
    }
    for endpoint in argv
        .windows(2)
        .filter(|pair| pair[0] == "--endpoint")
        .map(|pair| pair[1].as_str())
    {
        authorize_model_sink(registry, &manifest.name, endpoint, false, sensitivities)?;
    }
    Ok(())
}

/// Environment variable carrying one explicitly granted model origin to the
/// bundled `execute-model` helper.
///
/// The spawn site sets this only after [`authorize_model_endpoint`] authorized
/// the endpoint's origin against the applet's `network_origins` grant and the
/// data-flow policy. The helper honors only the value that equals the
/// endpoint's own canonical origin. Under a capability policy or host
/// environment filter the variable must additionally be allowlisted to reach
/// the helper, mirroring `EXECUTE_MODEL_ALLOW_LOOPBACK`.
pub(crate) const MODEL_GRANTED_ORIGIN_ENV: &str = "EXECUTE_MODEL_GRANTED_ORIGIN";

/// Maximum encoded byte size accepted for a single model fixture file.
/// Matches `DEFAULT_MAX_BYTES * 4 + 4096` in `src/models.rs`.
pub const MAX_MODEL_FIXTURE_BYTES: usize = 4 * 1024 * 1024 + 4096;

/// Policy mode governing how model fixtures are used during a run (issue #374).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelFixtureMode {
    /// Replay recorded `<request-hash>.json` fixtures only; live network
    /// capture is always denied.
    Replay,
    /// Record fixtures once into the configured directory. Live network
    /// capture still requires `allow_live_capture: true`.
    Record,
    /// Read-only validation of recorded fixtures; live network capture and
    /// writes are always denied.
    Lint,
}

impl ModelFixtureMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Replay => "replay",
            Self::Record => "record",
            Self::Lint => "lint",
        }
    }
}

/// Run-scoped policy controlling model fixture replay, capture, and linting.
///
/// Even in `Record` mode, live network capture is denied unless
/// `allow_live_capture` is explicitly `true`, preventing accidental paid or
/// leaking network calls during fixture workflows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelFixturePolicy {
    pub mode: ModelFixtureMode,
    pub dir: String,
    #[serde(default)]
    pub allow_live_capture: bool,
}

impl ModelFixturePolicy {
    /// Construct a replay-only policy. Live network capture is always disabled.
    pub fn replay(dir: &str) -> Result<Self> {
        validate_fixture_dir(dir)?;
        Ok(Self {
            mode: ModelFixtureMode::Replay,
            dir: dir.to_owned(),
            allow_live_capture: false,
        })
    }

    /// Construct a record policy. Pass `allow_live_capture: true` only when
    /// live provider calls are explicitly authorized to capture fixtures.
    pub fn record(dir: &str, allow_live_capture: bool) -> Result<Self> {
        validate_fixture_dir(dir)?;
        Ok(Self {
            mode: ModelFixtureMode::Record,
            dir: dir.to_owned(),
            allow_live_capture,
        })
    }

    /// Construct a read-only lint policy. Live network capture and writes are
    /// always disabled.
    pub fn lint(dir: &str) -> Result<Self> {
        validate_fixture_dir(dir)?;
        Ok(Self {
            mode: ModelFixtureMode::Lint,
            dir: dir.to_owned(),
            allow_live_capture: false,
        })
    }
}

fn validate_fixture_dir(dir: &str) -> Result<()> {
    if dir.is_empty() {
        bail!("model fixture directory must not be empty");
    }
    if dir.contains('\0') {
        bail!("model fixture directory must not contain NUL");
    }
    Ok(())
}

/// Install or clear the run-scoped model fixture policy.
///
/// Setting `Replay` also installs `RunModelFixtureDir` so model calls without
/// their own `fixture` replay hermetically. Setting `Record` or `Lint` clears
/// `RunModelFixtureDir` so live capture is never misclassified as hermetic.
pub fn set_run_model_fixture_policy(
    registry: &Registry,
    policy: Option<ModelFixturePolicy>,
) -> Result<()> {
    if let Some(policy) = &policy {
        validate_fixture_dir(&policy.dir)?;
    }
    match &policy {
        Some(policy) if policy.mode == ModelFixtureMode::Replay => {
            registry.set_host_state(Some(RunModelFixtureDir(policy.dir.clone())));
        }
        _ => {
            registry.set_host_state::<Option<RunModelFixtureDir>>(None);
        }
    }
    registry.set_host_state(policy);
    Ok(())
}

/// Return the active run-scoped model fixture policy, if any.
pub fn run_model_fixture_policy(registry: &Registry) -> Option<ModelFixturePolicy> {
    registry
        .host_state::<Option<ModelFixturePolicy>>()
        .as_ref()
        .clone()
}

/// Authorize a model fixture operation against the active fixture policy and
/// applet filesystem grants.
///
/// Fails closed when `requires_live_network` is `true` and:
/// - a replay-only fixture directory or `Replay` / `Lint` policy is active, or
/// - a `Record` policy is active without `allow_live_capture: true`.
pub fn authorize_model_fixture_operation(
    registry: &Registry,
    applet_name: &str,
    cwd: &Path,
    requires_live_network: bool,
) -> Result<()> {
    let Some(policy) = run_model_fixture_policy(registry) else {
        if requires_live_network && run_model_fixture_dir(registry).is_some() {
            record_preflight_denial(registry, applet_name, "model.fixture_capture");
            bail!("model fixture replay directory is active; live network capture is denied");
        }
        return Ok(());
    };
    let dir = Path::new(&policy.dir);
    match policy.mode {
        ModelFixtureMode::Replay => {
            if requires_live_network {
                record_preflight_denial(registry, applet_name, "model.fixture_capture");
                bail!("model fixture replay mode denies live network capture");
            }
            authorize_applet_host_path(registry, applet_name, dir, HostAccess::Read, cwd)
        }
        ModelFixtureMode::Lint => {
            if requires_live_network {
                record_preflight_denial(registry, applet_name, "model.fixture_capture");
                bail!("model fixture lint mode denies live network capture");
            }
            authorize_applet_host_path(registry, applet_name, dir, HostAccess::Read, cwd)
        }
        ModelFixtureMode::Record => {
            if requires_live_network && !policy.allow_live_capture {
                record_preflight_denial(registry, applet_name, "model.fixture_capture");
                bail!(
                    "model fixture capture denies live network access unless explicitly permitted"
                );
            }
            authorize_applet_host_path(registry, applet_name, dir, HostAccess::Read, cwd)?;
            authorize_applet_host_path(registry, applet_name, dir, HostAccess::Write, cwd)?;
            if requires_live_network {
                record_policy_decision(
                    registry,
                    applet_name,
                    "model.fixture_capture",
                    None,
                    PolicyRisk::Elevated,
                    PolicyDecisionOutcome::Approved,
                    PolicyDecisionReason::PolicyMatched,
                );
            }
            Ok(())
        }
    }
}

/// Authorize live model fixture capture, combining the fixture mode policy
/// (`allow_live_capture: true` required under `Record`), applet filesystem
/// grants, and `PersistenceKind::Record` data-flow checks (which always refuse
/// plaintext `Sensitivity::Secret` persistence).
pub fn authorize_model_fixture_capture(
    registry: &Registry,
    applet_name: &str,
    cwd: &Path,
    sensitivities: &SensitivitySet,
) -> Result<()> {
    authorize_model_fixture_operation(registry, applet_name, cwd, true)?;
    authorize_model_persistence(
        registry,
        applet_name,
        crate::security::PersistenceKind::Record,
        sensitivities,
    )
}

/// Canonical form of a semantic model request: every object's keys sorted
/// recursively so hashing is independent of map insertion order. Matches
/// `canonical_json` in `src/models.rs`.
pub fn canonical_model_request_json(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let sorted: BTreeMap<&str, serde_json::Value> = map
                .iter()
                .map(|(key, item)| (key.as_str(), canonical_model_request_json(item)))
                .collect();
            serde_json::Value::Object(
                sorted
                    .into_iter()
                    .map(|(key, item)| (key.to_owned(), item))
                    .collect(),
            )
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(canonical_model_request_json).collect())
        }
        other => other.clone(),
    }
}

/// Lowercase SHA-256 hex digest of the canonical JSON encoding of `request`.
/// Matches `request_hash` in `src/models.rs` byte-for-byte.
pub fn model_request_hash(request: &serde_json::Value) -> Result<String> {
    let bytes = serde_json::to_vec(&canonical_model_request_json(request))
        .context("encoding canonical model request")?;
    Ok(Sha256::digest(&bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// Deterministic `<dir>/<request-hash>.json` path for a model fixture.
pub fn model_fixture_path(dir: &Path, request: &serde_json::Value) -> Result<PathBuf> {
    let hash = model_request_hash(request)?;
    Ok(dir.join(format!("{hash}.json")))
}

/// Structural failure classification returned by fixture linting. Never
/// carries fixture file contents, request values, or response bodies.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FixtureLintKind {
    NotRegularFile,
    NotJsonFile,
    InvalidName,
    Unreadable,
    InvalidJson,
    InvalidShape,
    HashMismatch,
}

impl FixtureLintKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotRegularFile => "not_regular_file",
            Self::NotJsonFile => "not_json_file",
            Self::InvalidName => "invalid_name",
            Self::Unreadable => "unreadable",
            Self::InvalidJson => "invalid_json",
            Self::InvalidShape => "invalid_shape",
            Self::HashMismatch => "hash_mismatch",
        }
    }
}

/// One lint finding for a single directory entry. Contains only the file name
/// and failure class; file contents are never echoed.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct FixtureLintIssue {
    pub file_name: String,
    pub kind: FixtureLintKind,
}

fn is_lowercase_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Validate one fixture entry's filename and raw JSON bytes without echoing
/// contents. Checks `.json` extension, lowercase 64-hex SHA-256 stem, strict
/// unique-key JSON parsing, envelope shape, and canonical request hash match.
pub fn verify_model_fixture_bytes(
    file_name: &str,
    bytes: &[u8],
) -> std::result::Result<(), FixtureLintKind> {
    let Some(stem) = file_name.strip_suffix(".json") else {
        return Err(FixtureLintKind::NotJsonFile);
    };
    if !is_lowercase_sha256_hex(stem) {
        return Err(FixtureLintKind::InvalidName);
    }
    if bytes.len() > MAX_MODEL_FIXTURE_BYTES {
        return Err(FixtureLintKind::Unreadable);
    }
    let parsed =
        crate::model_schema::parse_unique_json(bytes).map_err(|_| FixtureLintKind::InvalidJson)?;
    let Some(object) = parsed.as_object() else {
        return Err(FixtureLintKind::InvalidShape);
    };
    if object.len() != 2
        || !object.contains_key("expected_request")
        || !object
            .get("response")
            .is_some_and(serde_json::Value::is_object)
    {
        return Err(FixtureLintKind::InvalidShape);
    }
    let Ok(actual_hash) = model_request_hash(&object["expected_request"]) else {
        return Err(FixtureLintKind::InvalidShape);
    };
    if actual_hash != stem {
        return Err(FixtureLintKind::HashMismatch);
    }
    Ok(())
}

#[cfg(unix)]
fn open_fixture_no_follow(path: &Path) -> Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .context("opening model fixture")?;
    if !file
        .metadata()
        .context("reading model fixture metadata")?
        .is_file()
    {
        bail!("model fixture is not a regular file");
    }
    Ok(file)
}

#[cfg(windows)]
fn open_fixture_no_follow(path: &Path) -> Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .context("opening model fixture")?;
    let metadata = file.metadata().context("reading model fixture metadata")?;
    if !metadata.is_file() || crate::platform::windows::is_reparse(&metadata) {
        bail!("model fixture is not a regular file");
    }
    Ok(file)
}

#[cfg(not(any(unix, windows)))]
fn open_fixture_no_follow(path: &Path) -> Result<File> {
    if std::fs::symlink_metadata(path)
        .context("opening model fixture")?
        .file_type()
        .is_symlink()
    {
        bail!("model fixture is not a regular file");
    }
    let file = File::open(path).context("opening model fixture")?;
    if !file
        .metadata()
        .context("reading model fixture metadata")?
        .is_file()
    {
        bail!("model fixture is not a regular file");
    }
    Ok(file)
}

fn read_fixture_bounded(path: &Path) -> std::result::Result<Vec<u8>, FixtureLintKind> {
    let file_type = std::fs::symlink_metadata(path)
        .map_err(|_| FixtureLintKind::Unreadable)?
        .file_type();
    if !file_type.is_file() {
        return Err(FixtureLintKind::NotRegularFile);
    }
    let mut file = open_fixture_no_follow(path).map_err(|_| FixtureLintKind::NotRegularFile)?;
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match file.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                if bytes.len().saturating_add(read) > MAX_MODEL_FIXTURE_BYTES {
                    return Err(FixtureLintKind::Unreadable);
                }
                bytes.extend_from_slice(&chunk[..read]);
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(FixtureLintKind::Unreadable),
        }
    }
    Ok(bytes)
}

/// Lint every entry in `dir` without contacting any provider or echoing file
/// contents. Findings are sorted deterministically by file name and kind.
pub fn lint_model_fixture_dir(dir: &Path) -> Result<Vec<FixtureLintIssue>> {
    let mut issues = Vec::new();
    for entry in std::fs::read_dir(dir).context("reading model fixture directory")? {
        let entry = entry.context("reading model fixture directory entry")?;
        let file_name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        let file_type = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata.file_type(),
            Err(_) => {
                issues.push(FixtureLintIssue {
                    file_name,
                    kind: FixtureLintKind::Unreadable,
                });
                continue;
            }
        };
        if !file_type.is_file() {
            issues.push(FixtureLintIssue {
                file_name,
                kind: FixtureLintKind::NotRegularFile,
            });
            continue;
        }
        let result = match read_fixture_bounded(&path) {
            Ok(bytes) => verify_model_fixture_bytes(&file_name, &bytes),
            Err(kind) => Err(kind),
        };
        if let Err(kind) = result {
            issues.push(FixtureLintIssue { file_name, kind });
        }
    }
    issues.sort();
    Ok(issues)
}

/// Record one model fixture strictly once under `<dir>/<request-hash>.json`.
///
/// Enforces:
/// - `PersistenceKind::Record` data-flow authorization (plaintext
///   `Sensitivity::Secret` is always refused),
/// - active `ModelFixturePolicy` restrictions (refuses `Replay`, `Lint`, and
///   `Record` with `allow_live_capture: false`, and confines writes to the
///   policy's directory),
/// - applet filesystem write authorization,
/// - strict object envelope and byte limit, and
/// - `create_new` write semantics so existing fixtures are never overwritten.
pub fn record_model_fixture(
    registry: &Registry,
    applet_name: &str,
    cwd: &Path,
    dir: &Path,
    request: &serde_json::Value,
    response: &serde_json::Value,
    sensitivities: &SensitivitySet,
) -> Result<PathBuf> {
    use std::io::Write;
    if !request.is_object() {
        bail!("model fixture expected_request must be a JSON object");
    }
    if !response.is_object() {
        bail!("model fixture response must be a JSON object");
    }
    authorize_model_persistence(
        registry,
        applet_name,
        crate::security::PersistenceKind::Record,
        sensitivities,
    )?;
    if let Some(policy) = run_model_fixture_policy(registry) {
        if policy.mode != ModelFixtureMode::Record || !policy.allow_live_capture {
            record_preflight_denial(registry, applet_name, "model.fixture_record");
            bail!("model fixture policy denies recording fixtures without explicit record mode and live capture permission");
        }
        let allowed_root = canonicalize_for_grant(Path::new(&policy.dir), cwd)?;
        let target_dir = canonicalize_for_grant(dir, cwd)?;
        if !grant_contains(&allowed_root, &target_dir) {
            record_preflight_denial(registry, applet_name, "model.fixture_record");
            bail!("model fixture write target is outside the configured fixture directory");
        }
    }
    authorize_applet_host_path(registry, applet_name, dir, HostAccess::Write, cwd)?;
    let canonical_request = canonical_model_request_json(request);
    let hash = model_request_hash(&canonical_request)?;
    let path = dir.join(format!("{hash}.json"));
    let envelope = serde_json::json!({
        "expected_request": canonical_request,
        "response": response,
    });
    let encoded = serde_json::to_vec(&envelope).context("encoding model fixture")?;
    if encoded.len() > MAX_MODEL_FIXTURE_BYTES {
        bail!("encoded model fixture exceeds byte limit");
    }
    std::fs::create_dir_all(dir).context("creating model fixture directory")?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let mut file = match options.open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            bail!("model fixture already exists for request hash {hash}");
        }
        Err(error) => return Err(error).context("creating model fixture"),
    };
    if let Err(error) = file.write_all(&encoded).and_then(|()| file.flush()) {
        drop(file);
        let _ = std::fs::remove_file(&path);
        return Err(error).context("writing model fixture");
    }
    Ok(path)
}

/// Read and strictly validate a recorded model fixture for `request` from
/// `dir` by canonical request hash. Never echoes fixture contents on error.
pub fn replay_model_fixture_by_hash(
    dir: &Path,
    request: &serde_json::Value,
) -> Result<serde_json::Value> {
    let hash = model_request_hash(request)?;
    let file_name = format!("{hash}.json");
    let path = dir.join(&file_name);
    let bytes = read_fixture_bounded(&path)
        .map_err(|kind| anyhow!("model fixture unavailable: {}", kind.as_str()))?;
    verify_model_fixture_bytes(&file_name, &bytes)
        .map_err(|kind| anyhow!("model fixture validation failed: {}", kind.as_str()))?;
    let parsed = crate::model_schema::parse_unique_json(&bytes)
        .map_err(|_| anyhow!("model fixture validation failed: invalid_json"))?;
    if parsed.get("expected_request") != Some(request) {
        bail!("model fixture validation failed: hash_mismatch");
    }
    let response = parsed
        .get("response")
        .filter(|value| value.is_object())
        .cloned()
        .ok_or_else(|| anyhow!("model fixture validation failed: invalid_shape"))?;
    Ok(response)
}

/// Run-scoped model fixture directory, stored as registry host state.
///
/// While it is set, every `@execute-model` call in the run that names no
/// `fixture` of its own replays `<request-hash>.json` from this directory. The
/// call's own `fixture` parameter always wins. Command launch appends
/// `--fixture-dir` to such calls, and the authorization checks treat them as
/// hermetic replays exactly where they treat a per-call `fixture` as one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunModelFixtureDir(String);

/// Set the run's model fixture directory, or clear it with `None`. An empty
/// or NUL-containing directory is refused before any call can use it.
pub fn set_run_model_fixture_dir(registry: &Registry, dir: Option<&str>) -> Result<()> {
    let value = match dir {
        None => None,
        Some(dir) => {
            validate_fixture_dir(dir)?;
            Some(RunModelFixtureDir(dir.to_owned()))
        }
    };
    registry.set_host_state(value);
    Ok(())
}

/// The run's model fixture directory, when one is set.
pub(crate) fn run_model_fixture_dir(registry: &Registry) -> Option<String> {
    let configured = registry.host_state::<Option<RunModelFixtureDir>>();
    configured.as_ref().as_ref().map(|dir| dir.0.clone())
}

#[cfg(all(not(target_arch = "wasm32"), feature = "model"))]
/// Set the run's model budget, or clear it with `None`. While it is set, each
/// `@execute-model` call reserves against it before it spawns (see
/// [`reserve_model_call`]). With no budget set, no reservation is taken.
pub fn set_run_model_budget(registry: &Registry, budget: Option<crate::models::RunModelBudget>) {
    registry.set_host_state(budget.map(std::sync::Arc::new));
}

#[cfg(all(not(target_arch = "wasm32"), feature = "model"))]
/// The run's model budget, when one is set.
pub fn run_model_budget(
    registry: &Registry,
) -> Option<std::sync::Arc<crate::models::RunModelBudget>> {
    let configured = registry.host_state::<Option<std::sync::Arc<crate::models::RunModelBudget>>>();
    configured.as_ref().clone()
}

#[cfg(all(not(target_arch = "wasm32"), feature = "model"))]
/// Reserve one `@execute-model` call against the run budget before it spawns.
/// The reservation charges the helper's `--max-tokens` value (512 when the argv
/// names none). With no budget this returns `Ok(None)` and takes no lock.
///
/// The caller holds the reservation across the spawn and the wait. It settles
/// with [`model_call_outcome`] after the child exits, or releases it when the
/// spawn fails. A refusal is the typed `model_budget_exhausted` failure, and no
/// process has been started.
pub fn reserve_model_call<'budget>(
    budget: Option<&'budget crate::models::RunModelBudget>,
    arguments: &[OsString],
) -> Result<Option<crate::models::Reservation<'budget>>> {
    let Some(budget) = budget else {
        return Ok(None);
    };
    let max_tokens = model_argv_max_tokens(arguments);
    budget
        .reserve(crate::models::CallEstimate { max_tokens })
        .map(Some)
        .map_err(anyhow::Error::from)
}

#[cfg(all(not(target_arch = "wasm32"), feature = "model"))]
/// The output cap a helper argv asks for: the value after `--max-tokens`, or the
/// helper default of 512 when the option is absent or unreadable.
fn model_argv_max_tokens(arguments: &[OsString]) -> u64 {
    arguments
        .windows(2)
        .find(|pair| pair[0].to_str() == Some("--max-tokens"))
        .and_then(|pair| pair[1].to_str()?.parse::<u64>().ok())
        .unwrap_or(512)
}

#[cfg(all(not(target_arch = "wasm32"), feature = "model"))]
/// The settle outcome of one `@execute-model` call. `stdout` is the captured
/// result of a child that exited successfully, or `None` for a timeout, a failed
/// wait or a nonzero exit. A result that reports `usage.total_tokens` settles to
/// that count. Anything else is uncertain and keeps the full reservation.
pub fn model_call_outcome(stdout: Option<&[u8]>) -> crate::models::CallOutcome {
    let total = stdout
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(bytes).ok())
        .and_then(|result| result["usage"]["total_tokens"].as_u64());
    match total {
        Some(total_tokens) => crate::models::CallOutcome::Reported { total_tokens },
        None => crate::models::CallOutcome::Uncertain,
    }
}

/// The run's model budget as a group holds it while it spawns and waits: the
/// shared budget when the group has an `@execute-model` stage under a budget,
/// and nothing otherwise, so a run without a budget takes no lock.
#[cfg(all(not(target_arch = "wasm32"), feature = "model"))]
pub(crate) type ModelBudgetHold = Option<std::sync::Arc<crate::models::RunModelBudget>>;

/// Without the model feature no `@execute-model` stage exists, so nothing is held.
#[cfg(not(all(not(target_arch = "wasm32"), feature = "model")))]
#[derive(Clone, Copy)]
pub(crate) struct ModelBudgetHold;

/// Take the run's model budget for a group whose stages include `@execute-model`.
#[cfg(all(not(target_arch = "wasm32"), feature = "model"))]
pub(crate) fn hold_model_budget(registry: &Registry, model_stage: bool) -> ModelBudgetHold {
    if model_stage {
        run_model_budget(registry)
    } else {
        None
    }
}

/// Without the model feature no budget exists.
#[cfg(not(all(not(target_arch = "wasm32"), feature = "model")))]
pub(crate) fn hold_model_budget(_registry: &Registry, _model_stage: bool) -> ModelBudgetHold {
    ModelBudgetHold
}

/// One `@execute-model` spawn's hold on the run budget. It is reserved before
/// the child starts, released when the spawn fails (no call was made), and
/// settled after the wait with the helper's usage. A lease dropped unsettled
/// keeps its full reservation as uncertain: a timeout, a failed wait, a
/// nonzero exit, a cancelled or panicking run, and a child that was handed over
/// or detached all may have reached the provider.
#[cfg(all(not(target_arch = "wasm32"), feature = "model"))]
#[must_use = "a model call lease must be spawned under, then settled after the wait"]
pub(crate) struct ModelCallLease<'budget> {
    budget: &'budget crate::models::RunModelBudget,
    reservation: Option<crate::models::Reservation<'budget>>,
    started: std::time::Instant,
}

/// Without the model feature no lease is ever created.
#[cfg(not(all(not(target_arch = "wasm32"), feature = "model")))]
pub(crate) enum ModelCallLease<'budget> {
    #[allow(dead_code)] // Never constructed without the model feature.
    Never(
        std::convert::Infallible,
        std::marker::PhantomData<&'budget ()>,
    ),
}

#[cfg(all(not(target_arch = "wasm32"), feature = "model"))]
impl<'budget> ModelCallLease<'budget> {
    /// Reserve one call before its spawn. A refusal is the typed
    /// `model_budget_exhausted` failure and nothing has started.
    fn begin(
        budget: &'budget crate::models::RunModelBudget,
        arguments: &[OsString],
    ) -> Result<Self> {
        let reservation = budget
            .reserve(crate::models::CallEstimate {
                max_tokens: model_argv_max_tokens(arguments),
            })
            .map_err(anyhow::Error::from)?;
        Ok(Self {
            budget,
            reservation: Some(reservation),
            started: std::time::Instant::now(),
        })
    }

    /// Run the spawn under the reservation. A failed spawn gives the call back
    /// in full, so it consumes no call; a successful spawn returns the lease
    /// to be settled after the wait.
    pub(crate) fn spawn<T, E>(
        self,
        spawn: impl FnOnce() -> std::result::Result<T, E>,
    ) -> (std::result::Result<T, E>, Option<Self>) {
        match spawn() {
            Ok(value) => (Ok(value), Some(self)),
            Err(error) => {
                self.release();
                (Err(error), None)
            }
        }
    }

    fn release(mut self) {
        if let Some(reservation) = self.reservation.take() {
            self.budget.release(reservation);
        }
    }

    /// Settle after the wait. `stdout` is the helper's captured output for a
    /// child that exited successfully; `None` keeps the reservation uncertain.
    pub(crate) fn settle(mut self, stdout: Option<&[u8]>) {
        if let Some(reservation) = self.reservation.take() {
            self.budget.settle(
                reservation,
                model_call_outcome(stdout),
                self.started.elapsed(),
            );
        }
    }
}

#[cfg(all(not(target_arch = "wasm32"), feature = "model"))]
impl Drop for ModelCallLease<'_> {
    fn drop(&mut self) {
        if let Some(reservation) = self.reservation.take() {
            self.budget.settle(
                reservation,
                crate::models::CallOutcome::Uncertain,
                self.started.elapsed(),
            );
        }
    }
}

#[cfg(not(all(not(target_arch = "wasm32"), feature = "model")))]
impl ModelCallLease<'_> {
    pub(crate) fn spawn<T, E>(
        self,
        _spawn: impl FnOnce() -> std::result::Result<T, E>,
    ) -> (std::result::Result<T, E>, Option<Self>) {
        match self {
            Self::Never(never, _) => match never {},
        }
    }

    pub(crate) fn settle(self, _stdout: Option<&[u8]>) {
        match self {
            Self::Never(never, _) => match never {},
        }
    }
}

/// The lease for one spawn of a group stage. It is `Some` only for an
/// `@execute-model` stage under a run budget, and `arguments` is read only
/// then. A refusal returns `model_budget_exhausted`, and nothing is spawned.
#[cfg(all(not(target_arch = "wasm32"), feature = "model"))]
pub(crate) fn begin_model_call<'budget>(
    hold: &'budget ModelBudgetHold,
    model_stage: bool,
    arguments: impl FnOnce() -> Vec<OsString>,
) -> Result<Option<ModelCallLease<'budget>>> {
    let Some(budget) = hold.as_deref().filter(|_| model_stage) else {
        return Ok(None);
    };
    ModelCallLease::begin(budget, &arguments()).map(Some)
}

/// Without the model feature no stage is a model call, so no lease is taken.
#[cfg(not(all(not(target_arch = "wasm32"), feature = "model")))]
pub(crate) fn begin_model_call<'budget>(
    _hold: &'budget ModelBudgetHold,
    _model_stage: bool,
    _arguments: impl FnOnce() -> Vec<OsString>,
) -> Result<Option<ModelCallLease<'budget>>> {
    Ok(None)
}

/// Settle a group's leases after its wait. Only the final stage's lease takes
/// `stdout`, since only its output reaches the group; every earlier stage's
/// output went to the next stage, so its lease is dropped and stays uncertain.
pub(crate) fn settle_model_leases(
    leases: Vec<(usize, ModelCallLease<'_>)>,
    last: usize,
    stdout: Option<&[u8]>,
) {
    for (index, lease) in leases {
        if index == last {
            lease.settle(stdout);
        }
    }
}

/// Whether a model helper argv already names its own fixture (`--fixture` or
/// `--fixture-dir`). Walks the argv the way the helper's parser does: option
/// values are consumed in pairs and list options run to the next `--` token,
/// so a question or label whose text is `--fixture` is not mistaken for the
/// option.
pub(crate) fn model_argv_names_fixture(arguments: &[OsString]) -> bool {
    let mut index = 1;
    while index < arguments.len() {
        let flag = arguments[index].to_str().unwrap_or("");
        if flag == "--labels" || flag == "--levels" || flag == "--act-on" {
            index += 1;
            while index < arguments.len()
                && !arguments[index].to_str().unwrap_or("").starts_with("--")
            {
                index += 1;
            }
            continue;
        }
        if flag == "--fixture" || flag == "--fixture-dir" {
            return true;
        }
        index += 2;
    }
    false
}

/// The helper argv for one model call under a run-level fixture directory: the
/// argv unchanged when the call names its own fixture, otherwise the argv with
/// `--fixture-dir DIR` appended.
pub(crate) fn model_arguments_with_run_fixture(
    mut arguments: Vec<OsString>,
    dir: &str,
) -> Vec<OsString> {
    if !model_argv_names_fixture(&arguments) {
        arguments.push(OsString::from("--fixture-dir"));
        arguments.push(OsString::from(dir));
    }
    arguments
}

/// Whether a host path is being read or written, for filesystem policy checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostAccess {
    Read,
    Write,
}

/// Guard host-language file operations that otherwise bypass a child sandbox.
/// Host read/save can happen only inside a matching direction in the explicit
/// host grant; applet grants never authorize host-language file operations.
pub fn authorize_host_path(
    registry: &Registry,
    path: &Path,
    access: HostAccess,
    cwd: &Path,
) -> Result<()> {
    let configured = registry.host_state::<Option<CapabilityPolicy>>();
    let Some(policy) = configured.as_ref() else {
        record_policy_decision(
            registry,
            "host",
            if access == HostAccess::Write {
                "filesystem.write"
            } else {
                "filesystem.read"
            },
            None,
            PolicyRisk::Low,
            PolicyDecisionOutcome::Approved,
            PolicyDecisionReason::NoPolicyConfigured,
        );
        return Ok(());
    };
    if let Err(error) = policy.validate() {
        let action = if access == HostAccess::Write {
            "filesystem.write"
        } else {
            "filesystem.read"
        };
        record_invalid_policy(registry, "host", action);
        return Err(error);
    }
    let host = policy.host.as_ref();
    let capability = if access == HostAccess::Write {
        "filesystem.write"
    } else {
        "filesystem.read"
    };
    let paths = host.map(|grant| {
        if access == HostAccess::Write {
            &grant.filesystem.write
        } else {
            &grant.filesystem.read
        }
    });
    let allowed = host.is_some_and(|grant| grant.capabilities.contains(capability))
        && paths.into_iter().flatten().any(|root| {
            canonicalize_for_grant(path, cwd)
                .ok()
                .zip(canonicalize_for_grant(root, cwd).ok())
                .is_some_and(|(target, root)| grant_contains(&root, &target))
        });
    let (action, risk) = if access == HostAccess::Write {
        ("filesystem.write", PolicyRisk::High)
    } else {
        ("filesystem.read", PolicyRisk::Elevated)
    };
    record_policy_decision(
        registry,
        "host",
        action,
        None,
        risk,
        if allowed {
            PolicyDecisionOutcome::Approved
        } else {
            PolicyDecisionOutcome::Denied
        },
        if allowed {
            PolicyDecisionReason::PolicyMatched
        } else {
            PolicyDecisionReason::CapabilityNotGranted
        },
    );
    if allowed {
        Ok(())
    } else {
        bail!("capability policy denies host filesystem access");
    }
}

/// Check a file operation against one applet's own path grant. This is used
/// for applet-owned host reads such as a remote bearer-file credential; the
/// generic workflow `Read`/`Save` guard instead uses the policy-wide host
/// grants because those effects have no applet subject.
pub fn authorize_applet_host_path(
    registry: &Registry,
    applet_name: &str,
    path: &Path,
    access: HostAccess,
    cwd: &Path,
) -> Result<()> {
    let configured = registry.host_state::<Option<CapabilityPolicy>>();
    let Some(policy) = configured.as_ref() else {
        record_policy_decision(
            registry,
            applet_name,
            if access == HostAccess::Write {
                "filesystem.write"
            } else {
                "filesystem.read"
            },
            None,
            PolicyRisk::Low,
            PolicyDecisionOutcome::Approved,
            PolicyDecisionReason::NoPolicyConfigured,
        );
        return Ok(());
    };
    if let Err(error) = policy.validate() {
        let action = if access == HostAccess::Write {
            "filesystem.write"
        } else {
            "filesystem.read"
        };
        record_invalid_policy(registry, applet_name, action);
        return Err(error);
    }
    let Some(grant) = policy.applets.get(applet_name) else {
        record_policy_decision(
            registry,
            applet_name,
            if access == HostAccess::Write {
                "filesystem.write"
            } else {
                "filesystem.read"
            },
            None,
            if access == HostAccess::Write {
                PolicyRisk::High
            } else {
                PolicyRisk::Elevated
            },
            PolicyDecisionOutcome::Denied,
            PolicyDecisionReason::MissingGrant,
        );
        bail!("capability policy has no allowlist entry for applet {applet_name:?}");
    };
    let target = canonicalize_for_grant(path, cwd).ok();
    let paths = if access == HostAccess::Write {
        &grant.filesystem.write
    } else {
        &grant.filesystem.read
    };
    let allowed = target.as_ref().is_some_and(|target| {
        paths.iter().any(|path| {
            canonicalize_for_grant(path, cwd).is_ok_and(|root| grant_contains(&root, target))
        })
    });
    let (action, risk) = if access == HostAccess::Write {
        ("filesystem.write", PolicyRisk::High)
    } else {
        ("filesystem.read", PolicyRisk::Elevated)
    };
    record_policy_decision(
        registry,
        applet_name,
        action,
        None,
        risk,
        if allowed {
            PolicyDecisionOutcome::Approved
        } else {
            PolicyDecisionOutcome::Denied
        },
        if allowed {
            PolicyDecisionReason::PolicyMatched
        } else {
            PolicyDecisionReason::CapabilityNotGranted
        },
    );
    if allowed {
        Ok(())
    } else {
        bail!("capability policy denies applet filesystem access");
    }
}

/// File parameters of the bundled model helper that name host files read by
/// the `execute-model` child: `fixture` replay input and `env_file`
/// credentials. Kept for custom manifests that still declare them as
/// `string`; the bundled manifests declare both as `path` so the generic
/// path-parameter loop below covers them without relying on names.
const MODEL_FILE_PARAMETERS: [&str; 2] = ["env_file", "fixture"];

/// Authorize the host files a model applet will read through the bundled
/// `execute-model` helper. The helper runs as a normal child process with no
/// registry access, so the parent checks resolved path values against the
/// applet's own filesystem grant before spawn; the child additionally opens
/// the fixture without following its final link and requires a private file
/// for `env_file`.
///
/// This is advisory against a concurrent ancestor swap: the parent
/// canonicalizes (follows links) at check time while the child pins only the
/// final component at open time. A directory renamed between the two can
/// redirect the open. Do not treat a granted check as proof of what was
/// opened on paths a concurrent actor can rename above. Final-component
/// links fail closed in the child; ancestor swaps do not.
///
/// `bindings` resolves result references; unbound names are skipped here and
/// rejected when the group resolves its arguments. With no capability policy
/// this is a no-op, matching `authorize_applet_host_path`. When
/// `defer_relative` is set, relative literals are skipped: the effective
/// working directory is not yet known (preflight of a program that changes
/// directories) and the spawn path re-checks every value.
///
/// Coverage is generic, not name-locked: every parameter the manifest declares
/// as `path` is authorized, so a renamed helper binary or a new file
/// parameter declared as `path` stays covered. The explicit `env_file` /
/// `fixture` names remain as a fallback for custom manifests that still
/// declare them as `string`.
///
/// A named `fixture` means the helper replays it without reading `env_file`,
/// so only the fixture needs a grant when one is named.
pub fn authorize_model_file_params(
    registry: &Registry,
    manifest: &crate::manifest::Manifest,
    parameters: &BTreeMap<String, Value>,
    bindings: &BTreeMap<String, Value>,
    cwd: &Path,
    defer_relative: bool,
) -> Result<()> {
    // Generic path-parameter coverage plus the legacy string-typed names for
    // `@execute-model`. A different binary with `path` file parameters is
    // still covered; a file parameter declared as `string` is not.
    let mut names: BTreeSet<&str> = BTreeSet::new();
    for name in parameters.keys() {
        if manifest.is_path_parameter(name) {
            names.insert(name.as_str());
        }
    }
    if manifest.binary == "@execute-model" {
        for name in MODEL_FILE_PARAMETERS {
            if parameters.contains_key(name) {
                names.insert(name);
            }
        }
    } else if names.is_empty() {
        return Ok(());
    }
    for name in names {
        if name == "env_file" && parameters.contains_key("fixture") {
            continue;
        }
        let Some(value) = parameters.get(name) else {
            continue;
        };
        let text = match value {
            Value::String(text) => text.as_str(),
            Value::Reference(binding) => match bindings.get(binding) {
                Some(Value::String(text)) => text.as_str(),
                Some(_) => bail!("model parameter {name:?} must be text"),
                // Unbound here; argument resolution rejects it before spawn.
                None => continue,
            },
            // Manifest validation rejects non-text values before execution.
            _ => bail!("model parameter {name:?} must be text"),
        };
        if text.is_empty() {
            // The helper rejects empty paths fail-closed; nothing to authorize.
            continue;
        }
        let path = Path::new(text);
        if defer_relative && path.is_relative() {
            continue;
        }
        authorize_applet_host_path(registry, &manifest.name, path, HostAccess::Read, cwd)?;
    }
    Ok(())
}

fn collect_invocations<'a>(steps: &'a [Step], calls: &mut Vec<&'a crate::ast::Invocation>) {
    for step in steps {
        match &step.kind {
            StepKind::Invoke { call, .. } => calls.push(call),
            StepKind::TaskGroup { tasks, .. } => calls.extend(tasks),
            StepKind::SpawnJob { stages, .. } => {
                calls.extend(stages.iter().map(|stage| &stage.call))
            }
            StepKind::IfCommand { call, .. }
            | StepKind::Loop {
                kind: crate::ast::LoopKind::WhileCommand { call, .. },
                ..
            } => calls.push(call),
            _ => {}
        }
    }
}

fn contains_cwd_change(program: &Program, registry: &Registry) -> Result<bool> {
    fn changed(steps: &[Step], registry: &Registry) -> Result<bool> {
        for step in steps {
            match &step.kind {
                StepKind::UseFolder { .. } => return Ok(true),
                StepKind::Invoke { call, .. }
                    if !call.direct
                        && registry.resolve_call(call)?.builtin
                            == Some(crate::manifest::Builtin::Cd) =>
                {
                    return Ok(true);
                }
                StepKind::TaskGroup { tasks, .. }
                    if tasks.iter().any(|call| {
                        !call.direct
                            && registry.resolve_call(call).is_ok_and(|manifest| {
                                manifest.builtin == Some(crate::manifest::Builtin::Cd)
                            })
                    }) =>
                {
                    return Ok(true);
                }
                _ => {}
            }
        }
        Ok(false)
    }
    if changed(&program.steps, registry)? {
        return Ok(true);
    }
    for definition in program.definitions.values() {
        if changed(&definition.steps, registry)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn preflight_host_paths(
    program: &Program,
    registry: &Registry,
    policy: &CapabilityPolicy,
    cwd: &Path,
    cwd_mode: CwdMode,
) -> Result<()> {
    authorize_environment_inputs(&program.inputs, registry)?;
    fn check_steps(
        steps: &[Step],
        registry: &Registry,
        policy: &CapabilityPolicy,
        cwd: &Path,
        cwd_mode: CwdMode,
    ) -> Result<()> {
        for step in steps {
            // A temporary scope creates its path under the system temporary directory,
            // so the policy must allow writing there before any scope is created.
            if matches!(step.kind, StepKind::TempScope { .. }) {
                authorize_host_path(registry, &std::env::temp_dir(), HostAccess::Write, cwd)?;
                continue;
            }
            let (path, access) = match &step.kind {
                StepKind::UseFolder { path } | StepKind::Read { path, .. } => {
                    (path, HostAccess::Read)
                }
                StepKind::Save { path, .. } => (path, HostAccess::Write),
                StepKind::Append { path } => (path, HostAccess::Write),
                StepKind::Redirect {
                    path: Some(path), ..
                } => (path, HostAccess::Write),
                StepKind::LaunchDetached {
                    output: Some(path), ..
                } => (path, HostAccess::Write),
                StepKind::Invoke { call, .. }
                    if !call.direct
                        && registry.resolve_call(call)?.builtin
                            == Some(crate::manifest::Builtin::Cd) =>
                {
                    let Some(path) = call.parameters.get("path") else {
                        record_preflight_denial(registry, "host", "filesystem.read");
                        bail!("capability policy requires a literal path for the cd builtin");
                    };
                    (path, HostAccess::Read)
                }
                _ => continue,
            };
            let Value::String(path) = path else {
                record_preflight_denial(registry, "host", "filesystem.read");
                bail!("capability policy requires literal host filesystem paths that can be checked before effects");
            };
            let path = match expand_home_path(path) {
                Ok(path) => path,
                Err(error) => {
                    record_preflight_denial(registry, "host", "filesystem.read");
                    return Err(error);
                }
            };
            if !cwd_mode.is_dynamic() || path.is_absolute() {
                authorize_host_path(registry, &path, access, cwd)?;
            }
        }
        let _ = policy;
        Ok(())
    }
    check_steps(&program.steps, registry, policy, cwd, cwd_mode)?;
    for definition in program.definitions.values() {
        check_steps(&definition.steps, registry, policy, cwd, cwd_mode)?;
    }
    Ok(())
}

/// Check environment-backed entry inputs against the configured capability policy.
/// Graph and module entrypoints call this before resolving inputs.
pub fn authorize_environment_inputs(
    declarations: &[crate::ast::InputDeclaration],
    registry: &Registry,
) -> Result<()> {
    let configured = registry.host_state::<Option<CapabilityPolicy>>();
    let Some(policy) = configured.as_ref() else {
        // Without a policy every declared environment input is accepted, and
        // the audit carries that baseline instead of implying a check ran.
        record_policy_decision(
            registry,
            "<workflow>",
            "environment.read",
            None,
            PolicyRisk::Low,
            PolicyDecisionOutcome::Approved,
            PolicyDecisionReason::NoPolicyConfigured,
        );
        return Ok(());
    };
    if let Err(error) = policy.validate() {
        record_invalid_policy(registry, "<workflow>", "environment.read");
        return Err(error);
    }
    for declaration in declarations {
        if let Some(name) = declaration
            .source
            .as_ref()
            .and_then(crate::ast::InputSource::environment_name)
        {
            let allowed = policy.host_environment.contains(name);
            record_policy_decision(
                registry,
                "<workflow>",
                "environment.read",
                None,
                PolicyRisk::Elevated,
                if allowed {
                    PolicyDecisionOutcome::Approved
                } else {
                    PolicyDecisionOutcome::Denied
                },
                if allowed {
                    PolicyDecisionReason::PolicyMatched
                } else {
                    PolicyDecisionReason::CapabilityNotGranted
                },
            );
            if !allowed {
                bail!("capability policy denies reading environment variable {name:?}");
            }
        }
    }
    Ok(())
}

pub(crate) fn canonicalize_for_grant(path: &Path, cwd: &Path) -> Result<PathBuf> {
    if path.as_os_str().is_empty() || path.as_os_str().as_encoded_bytes().contains(&0) {
        bail!("filesystem path grant is empty or invalid");
    }
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    if let Ok(canonical) = std::fs::canonicalize(&absolute) {
        return Ok(canonical);
    }
    let mut ancestor = absolute.as_path();
    let mut suffix = Vec::new();
    while !ancestor.exists() {
        let name = ancestor
            .file_name()
            .ok_or_else(|| anyhow!("filesystem path cannot be safely resolved"))?;
        suffix.push(name.to_os_string());
        ancestor = ancestor
            .parent()
            .ok_or_else(|| anyhow!("filesystem path cannot be safely resolved"))?;
    }
    let mut resolved =
        std::fs::canonicalize(ancestor).context("canonicalizing filesystem path parent")?;
    for component in suffix.iter().rev() {
        match component.as_os_str().to_str() {
            Some(".") => {}
            Some("..") => {
                if resolved != Path::new("/") {
                    resolved.pop();
                }
            }
            _ => resolved.push(component),
        }
    }
    Ok(resolved)
}

fn validate_policy_path(path: &Path) -> Result<()> {
    if path.as_os_str().is_empty() || path.as_os_str().as_encoded_bytes().contains(&0) {
        bail!("path must be nonempty and contain no NUL byte");
    }
    // A drive prefix must be followed by the root, so `C:data` is refused.
    if let Some(Component::Prefix(prefix)) = path.components().next() {
        if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
            && !matches!(path.components().nth(1), Some(Component::RootDir))
        {
            bail!("drive-relative paths are not supported; use an absolute drive path");
        }
    }
    Ok(())
}

/// Whether `target` lies at or under the canonical grant `root`. Matching is
/// exact: components compare case-sensitively, so a directory whose on-disk
/// name differs from the grant is a different directory. The only folding is
/// the verbatim `\\?\` prefix, the drive letter, and `/` versus `\`.
#[cfg(windows)]
fn grant_contains(root: &Path, target: &Path) -> bool {
    let root = windows_grant_key(root);
    let target = windows_grant_key(target);
    if target == root {
        return true;
    }
    let separator = u16::from(b'\\');
    target.starts_with(&root)
        && (root.last() == Some(&separator) || target[root.len()] == separator)
}

#[cfg(not(windows))]
fn grant_contains(root: &Path, target: &Path) -> bool {
    target == root || target.starts_with(root)
}

#[cfg(windows)]
fn windows_grant_key(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    let separator = u16::from(b'\\');
    let mut units = path.as_os_str().encode_wide().collect::<Vec<u16>>();
    // `\\?\C:` is the verbatim spelling of `C:`; canonicalize returns the former.
    let verbatim = [separator, separator, u16::from(b'?'), separator];
    if units.len() >= 6 && units[..4] == verbatim && units[5] == u16::from(b':') {
        units.drain(..4);
    }
    for unit in &mut units {
        if *unit == u16::from(b'/') {
            *unit = separator;
        }
    }
    // Only the drive letter folds; every other component keeps its exact spelling.
    if units.len() >= 2
        && units[1] == u16::from(b':')
        && (u16::from(b'a')..=u16::from(b'z')).contains(&units[0])
    {
        units[0] -= u16::from(b'a' - b'A');
    }
    units
}

fn validate_digest(value: &str) -> Result<()> {
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("expected exactly 64 hexadecimal characters");
    }
    Ok(())
}

struct ParsedHttpUrl {
    origin: String,
    /// Unbracketed, lowercased host spelling (IPv6 without brackets).
    host: String,
    path: String,
    query: bool,
    fragment: bool,
}

pub(crate) fn canonical_http_origin(value: &str) -> Result<String> {
    let parsed = parse_http_url(value, "HTTP(S) URL")?;
    if parsed.fragment {
        bail!("HTTP(S) URL must not contain a fragment");
    }
    Ok(parsed.origin)
}

pub(crate) fn canonical_http_policy_origin(value: &str) -> Result<String> {
    let parsed = parse_http_url(value, "HTTP(S) origin")?;
    if parsed.path != "/" || parsed.query || parsed.fragment {
        bail!("HTTP(S) origin must not contain a path, query, or fragment");
    }
    Ok(parsed.origin)
}

/// Whether the endpoint origin passes the grant's origin allowlist. An empty
/// list allows broad access for metadata-policy checks; only a listed origin
/// counts as an explicit grant for SSRF purposes.
pub(crate) fn network_origin_is_granted(grant: &AppletGrant, origin: &str) -> bool {
    grant.network_origins.is_empty() || grant.network_origins.contains(origin)
}

/// True only when the capability policy explicitly lists this endpoint's
/// origin in `network_origins`. A broad empty-list grant and an absent policy
/// do not preserve non-public destinations; only a listed origin reaches the
/// transport as an explicit SSRF grant.
#[cfg(feature = "remote")]
pub(crate) fn remote_origin_is_explicitly_granted(
    registry: &Registry,
    applet_name: &str,
    endpoint: &str,
) -> bool {
    let configured = registry.host_state::<Option<CapabilityPolicy>>();
    let Some(policy) = configured.as_ref() else {
        return false;
    };
    let Some(grant) = policy.applets.get(applet_name) else {
        return false;
    };
    canonical_http_origin(endpoint)
        .map(|origin| grant.network_origins.contains(&origin))
        .unwrap_or(false)
}

fn parse_http_url(value: &str, context: &str) -> Result<ParsedHttpUrl> {
    let invalid = || anyhow!("invalid {context}");
    if value
        .bytes()
        .any(|byte| byte.is_ascii_control() || byte == b'\\')
    {
        return Err(invalid());
    }
    let (scheme, remainder) = value.split_once("://").ok_or_else(invalid)?;
    let scheme = scheme.to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https") {
        bail!("{context} must be an HTTP(S) URL without embedded credentials");
    }
    let authority_end = remainder.find(['/', '?', '#']).unwrap_or(remainder.len());
    let authority = &remainder[..authority_end];
    if !authority.is_ascii() {
        bail!("{context} host must use ASCII spelling");
    }
    if authority.is_empty() || authority.contains('@') {
        bail!("{context} must be an HTTP(S) URL without embedded credentials");
    }
    let (host, port, is_ipv6) = if let Some(bracketed) = authority.strip_prefix('[') {
        let (address, tail) = bracketed.split_once(']').ok_or_else(invalid)?;
        let address = address
            .parse::<std::net::Ipv6Addr>()
            .map_err(|_| invalid())?;
        let port = if tail.is_empty() {
            None
        } else {
            Some(parse_url_port(tail.strip_prefix(':').ok_or_else(invalid)?)?)
        };
        (address.to_string(), port, true)
    } else {
        if authority.matches(':').count() > 1 {
            return Err(invalid());
        }
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) => (host, Some(parse_url_port(port)?)),
            None => (authority, None),
        };
        let labels = host.split('.').collect::<Vec<_>>();
        let has_trailing_dot = host.ends_with('.');
        if host.is_empty()
            || !host
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
            || labels.iter().enumerate().any(|(index, label)| {
                (label.is_empty() && !(has_trailing_dot && index + 1 == labels.len()))
                    || label.starts_with('-')
                    || label.ends_with('-')
                    || label.len() > 63
            })
        {
            return Err(invalid());
        }
        let final_label = labels.last().copied().unwrap_or_default();
        let looks_like_ipv4 = !final_label.is_empty()
            && (final_label.bytes().all(|byte| byte.is_ascii_digit())
                || final_label
                    .get(..2)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("0x"))
                    && final_label[2..]
                        .bytes()
                        .all(|byte| byte.is_ascii_hexdigit()));
        if looks_like_ipv4
            && host
                .parse::<std::net::Ipv4Addr>()
                .is_ok_and(|address| address.to_string() != host)
        {
            return Err(invalid());
        }
        if looks_like_ipv4 && host.parse::<std::net::Ipv4Addr>().is_err() {
            return Err(invalid());
        }
        (host.to_ascii_lowercase(), port, false)
    };
    let default_port = if scheme == "https" { 443 } else { 80 };
    let rendered_host = if is_ipv6 {
        format!("[{host}]")
    } else {
        host.clone()
    };
    let origin = match port {
        Some(port) if port != default_port => format!("{scheme}://{rendered_host}:{port}"),
        _ => format!("{scheme}://{rendered_host}"),
    };
    let tail = &remainder[authority_end..];
    let fragment = tail.contains('#');
    let before_fragment = tail.split('#').next().unwrap_or_default();
    let query = before_fragment.contains('?');
    let path = before_fragment.split('?').next().unwrap_or_default();
    Ok(ParsedHttpUrl {
        origin,
        host,
        path: if path.is_empty() {
            "/".to_owned()
        } else {
            path.to_owned()
        },
        query,
        fragment,
    })
}

fn parse_url_port(value: &str) -> Result<u16> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        bail!("invalid URL port");
    }
    value.parse::<u16>().context("invalid URL port")
}

fn validate_network_origin(value: &str) -> Result<()> {
    if canonical_http_policy_origin(value)? != value {
        bail!("network origin must use canonical scheme, host, and port spelling");
    }
    Ok(())
}

fn validate_applet_name(value: &str) -> bool {
    !value.is_empty()
        && value.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'_' | b'-')
        })
}

fn validate_capability_id(value: &str) -> Result<()> {
    let mut segments = value.split('.');
    let first = segments.next().unwrap_or_default();
    let mut namespaced = false;
    if first.is_empty()
        || !first.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
        })
        || !segments.all(|segment| {
            namespaced = true;
            !segment.is_empty()
                && segment.bytes().all(|byte| {
                    byte.is_ascii_lowercase()
                        || byte.is_ascii_digit()
                        || matches!(byte, b'_' | b'-')
                })
        })
        || !namespaced
    {
        bail!("expected a namespaced lowercase identifier");
    }
    Ok(())
}

fn validate_environment_name(value: &str) -> Result<()> {
    let mut bytes = value.bytes();
    if !bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_uppercase() || byte == b'_')
        || !bytes.all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
    {
        bail!("expected an environment variable name using A-Z, 0-9, and underscore");
    }
    Ok(())
}

/// Only host-owned, side-effect-free transformations may run in process when a
/// strict policy is active. This exact-name list prevents a custom manifest
/// from labelling `fs.read` or another effectful dispatcher branch as pure.
fn is_policy_safe_in_process(name: &str) -> bool {
    matches!(
        name,
        "color.parse_rgb"
            | "color.parse_rgb.result"
            | "color.rgb_to_hex"
            | "number.add"
            | "number.subtract"
            | "number.multiply"
            | "number.divide"
            | "number.compare"
            | "number.parse_integer"
            | "number.parse_integer.result"
            | "number.to_text"
            | "path.basename"
            | "path.dirname"
            | "path.remove_suffix"
            | "text.concat"
            | "text.default_if_empty"
            | "text.join"
            | "text.lines"
            | "text.lower"
            | "text.matches"
            | "text.replace"
            | "text.split"
            | "text.strip_prefix"
            | "text.strip_suffix"
            | "text.trim_final_lf"
            | "text.upper"
            | "path.join"
            | "yaml.parse"
            | "yaml.stringify"
            | "toml.parse"
            | "toml.stringify"
            | "ini.parse"
            | "ini.stringify"
            | "env.load"
            | "json.parse"
            | "json.stringify"
            | "json.get"
            | "json.set"
            | "json.map"
            | "json.filter"
            | "jsonc.edit_content"
    )
}

#[cfg(all(test, windows))]
mod windows_grant_path_tests {
    use super::*;

    #[test]
    fn drive_grants_are_accepted_and_drive_relative_paths_are_refused() {
        assert!(validate_policy_path(Path::new(r"C:\data")).is_ok());
        assert!(validate_policy_path(Path::new(r"\\?\C:\data")).is_ok());
        assert!(validate_policy_path(Path::new(r"C:data")).is_err());
    }

    #[test]
    fn a_drive_grant_allows_its_tree_in_verbatim_and_plain_spelling() {
        let grant = Path::new(r"C:\Data");
        assert!(grant_contains(grant, Path::new(r"C:\Data\x")));
        assert!(grant_contains(grant, Path::new(r"\\?\C:\Data\x")));
        assert!(grant_contains(grant, Path::new(r"C:\Data")));
    }

    #[test]
    fn a_drive_grant_refuses_siblings_that_share_a_prefix_or_differ() {
        let grant = Path::new(r"C:\Data");
        assert!(!grant_contains(grant, Path::new(r"C:\DataX")));
        assert!(!grant_contains(grant, Path::new(r"C:\Other")));
        assert!(!grant_contains(grant, Path::new(r"\\?\C:\DataX\x")));
    }

    #[test]
    fn components_match_exactly_but_the_drive_letter_and_separators_do_not() {
        // A different-case component is a different directory unless canonicalize produced it.
        assert!(!grant_contains(
            Path::new(r"C:\Data"),
            Path::new(r"C:\data\x")
        ));
        assert!(grant_contains(
            Path::new(r"c:\Data"),
            Path::new(r"C:\Data\x")
        ));
        assert!(grant_contains(
            Path::new(r"C:/Data"),
            Path::new(r"C:\Data\x")
        ));
        assert!(grant_contains(Path::new(r"C:\"), Path::new(r"C:\anything")));
    }

    #[test]
    fn unc_and_device_targets_need_an_exact_unc_or_device_grant() {
        assert!(validate_policy_path(Path::new(r"\\server\share\data")).is_ok());
        assert!(grant_contains(
            Path::new(r"\\server\share\Data"),
            Path::new(r"\\server\share\Data\x")
        ));
        assert!(!grant_contains(
            Path::new(r"C:\Data"),
            Path::new(r"\\server\share\Data\x")
        ));
        assert!(!grant_contains(
            Path::new(r"\\server\share\Data"),
            Path::new(r"\\server\share\data\x")
        ));
    }
}
