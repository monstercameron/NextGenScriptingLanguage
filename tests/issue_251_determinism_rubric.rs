//! Comprehensive verification suite for GitHub issue #251
//! (Rubric: raise Determinism to 8/10 — canonical JSON/formatting, deterministic
//! hashing/fingerprints, offline model fixtures, deterministic schedule catch-up,
//! sorted discovery, cross-distro capability resolution, and checkpoint
//! idempotency key derivation).
//!
//! Every test exercises only public `flow` APIs that exist on the current crate
//! surface. Note: `canonical_model_request_json`, `model_request_hash`, and
//! `node_attempt_idempotency_key` are not currently exported as public items;
//! those invariants are verified end-to-end through `flow::models` offline
//! fixture hashing/replay and `flow::runtime::run_checkpointed` delivery of
//! `EXECUTE_IDEMPOTENCY_KEY`.

use flow::format::{format_diff, format_program, full_document_text_edit, FormatError};

#[test]
fn format_program_is_byte_identical_idempotent_and_normalizes_line_endings() {
    let source = "\u{feff}# execute-description: Canonical layout fixture\r\n\
                  \r\n\
                  \r\n\
                  accept live as boolean with default false   \r\n\
                  if live is true\t\r\n\
                  \x20\x20\x20\x20use value [\r\n\
                  \"a\",\r\n\
                  {\r\n\
                  \"k\": \"v\"\r\n\
                  }\r\n\
                  \x20\x20\x20\x20\x20\x20]\r\n\
                  \r\n\
                  \r\n\
                  #   trailing comment preserved\r\n\
                  use value \"\"\"\r\n\
                  \x20\x20keep   exact  bytes\r\n\
                  \"\"\"\r\n";

    let first = format_program(source).expect("valid program formats cleanly");
    let second = format_program(source).expect("repeated format succeeds");
    let third = format_program(&first).expect("formatting canonical text succeeds");

    assert_eq!(first, second, "repeated formatting must be byte-identical");
    assert_eq!(
        first, third,
        "formatting canonical output must be idempotent"
    );
    assert!(!first.contains('\r'), "CRLF must normalize to LF");
    assert!(
        first.contains("  keep   exact  bytes\n"),
        "raw block string bytes must be preserved:\n{first}"
    );
    assert!(
        first.contains("#   trailing comment preserved\n"),
        "comment bytes must be preserved:\n{first}"
    );
    assert_eq!(format_diff(&first, &second), "");
    assert_eq!(full_document_text_edit(&first), Ok(None));
    assert!(full_document_text_edit(source)
        .expect("edit computation succeeds")
        .is_some());
}

#[test]
fn format_program_rejects_invalid_input_without_output() {
    let result = format_program("run \"printf\" with values [\"unterminated\n");
    assert!(
        matches!(result, Err(FormatError::Input(_))),
        "expected FormatError::Input, got {result:?}"
    );
}

#[cfg(not(target_arch = "wasm32"))]
mod native_determinism {
    use flow::agent::{explain, help};
    use flow::format::format_program;
    use flow::manifest::{CapabilityProviderMap, CapabilityWhen, Registry, ResolutionSource};
    use flow::parser;
    use flow::schedule::{
        compute_due_runs, MissedRunPolicy, ScheduleState, MAX_SCHEDULE_CATCH_UP_RUNS,
        SCHEDULE_STATE_VERSION,
    };
    use flow::sysfacts::{
        AudioStack, DisplayServer, DistroFamily, Facts, HostCapabilityProfile, HostProbeHints,
        NotificationDaemon, Os, PackageManager, ServiceManager,
    };
    use serde_json::{json, Value};

    fn pure_fixture_registry() -> Registry {
        let pure_applet = json!({
            "name": "fixture.pure",
            "binary": "@execute-applet",
            "accepts_stdin": false,
            "parameters": {
                "text": { "type": "string", "required": true }
            },
            "arguments": [{ "parameter": "text" }],
            "contract": {
                "version": 1,
                "backend": "in_process",
                "lifecycle": { "kind": "oneshot" },
                "capabilities": [],
                "effects": []
            }
        });
        Registry::from_sources(&[pure_applet.to_string()]).expect("fixture registry parses")
    }

    fn strip_line_numbers(value: &mut Value) {
        match value {
            Value::Object(map) => {
                map.remove("line");
                for child in map.values_mut() {
                    strip_line_numbers(child);
                }
            }
            Value::Array(items) => {
                for item in items {
                    strip_line_numbers(item);
                }
            }
            _ => {}
        }
    }

    #[test]
    fn explain_json_and_help_describe_are_byte_identical_across_repeated_runs() {
        let source = "\
# execute-description: Summarize a greeting deterministically
# execute-example: execute demo.program --input name=Ada
accept name as text described as \"Person to greet\"
accept shout as boolean from flag \"--shout\" described as \"Uppercase output\"
produce text described as \"Formatted greeting\"

if shout is true
    run fixture.pure with text name
otherwise
    run fixture.pure with text \"hello\"
";
        let registry = pure_fixture_registry();
        let program = parser::parse(source).expect("fixture program parses");

        let baseline_explain = serde_json::to_string(
            &explain::explain_json(&program, &registry, "demo.program").expect("explain succeeds"),
        )
        .expect("explain serializes");
        let baseline_structure = serde_json::to_string(
            &explain::explain_json_with_structure(
                &program,
                &registry,
                "demo.program",
                &Default::default(),
            )
            .expect("explain structure succeeds"),
        )
        .expect("explain structure serializes");
        let baseline_tree = serde_json::to_string(
            &explain::explain_tree(&program, &registry, "demo.program", &Default::default())
                .expect("explain tree succeeds"),
        )
        .expect("explain tree serializes");
        let baseline_text =
            explain::explain_text(&program, &registry, "demo.program", &Default::default())
                .expect("explain text succeeds");

        let baseline_help =
            serde_json::to_string(&help::describe(&program, "demo.program")).expect("help json");
        let baseline_help_src = serde_json::to_string(
            &help::describe_with_source(&program, "demo.program", source)
                .expect("help with source succeeds"),
        )
        .expect("help with source serializes");

        let explain_value: Value = serde_json::from_str(&baseline_explain).unwrap();
        assert_eq!(explain_value["protocol"], explain::PROTOCOL);
        let help_value: Value = serde_json::from_str(&baseline_help_src).unwrap();
        assert_eq!(help_value["protocol"], help::PROTOCOL);
        assert_eq!(
            help_value["description"],
            "Summarize a greeting deterministically"
        );
        assert_eq!(
            help_value["examples"],
            json!(["execute demo.program --input name=Ada"])
        );

        for _ in 0..5 {
            let run_explain = serde_json::to_string(
                &explain::explain_json(&program, &registry, "demo.program")
                    .expect("explain succeeds"),
            )
            .unwrap();
            let run_structure = serde_json::to_string(
                &explain::explain_json_with_structure(
                    &program,
                    &registry,
                    "demo.program",
                    &Default::default(),
                )
                .expect("explain structure succeeds"),
            )
            .unwrap();
            let run_tree = serde_json::to_string(
                &explain::explain_tree(&program, &registry, "demo.program", &Default::default())
                    .expect("explain tree succeeds"),
            )
            .unwrap();
            let run_text =
                explain::explain_text(&program, &registry, "demo.program", &Default::default())
                    .unwrap();
            let run_help =
                serde_json::to_string(&help::describe(&program, "demo.program")).unwrap();
            let run_help_src = serde_json::to_string(
                &help::describe_with_source(&program, "demo.program", source).unwrap(),
            )
            .unwrap();

            assert_eq!(run_explain, baseline_explain);
            assert_eq!(run_structure, baseline_structure);
            assert_eq!(run_tree, baseline_tree);
            assert_eq!(run_text, baseline_text);
            assert_eq!(run_help, baseline_help);
            assert_eq!(run_help_src, baseline_help_src);
        }

        // Canonical formatting preserves semantic explain_json output (modulo line numbers).
        let formatted = format_program(source).expect("format succeeds");
        let reparsed = parser::parse(&formatted).expect("formatted program parses");
        let mut before = explain::explain_json(&program, &registry, "demo.program").unwrap();
        let mut after = explain::explain_json(&reparsed, &registry, "demo.program").unwrap();
        strip_line_numbers(&mut before);
        strip_line_numbers(&mut after);
        assert_eq!(before, after);
    }

    #[test]
    fn compute_due_runs_interval_policies_and_clock_jumps_are_deterministic() {
        let spec = "every:60s";
        let t0 = 1_700_000_000_i64;

        let init = compute_due_runs(
            spec,
            &ScheduleState::new(spec),
            t0,
            MissedRunPolicy::RunOnce,
        )
        .expect("initial interval evaluation succeeds");
        assert!(init.runs_to_fire.is_empty());
        assert_eq!(init.due_count, 0);
        assert_eq!(init.missed_count, 0);
        assert_eq!(init.next_due_epoch_secs, Some(t0 + 60));
        assert!(!init.clock_stepped_back);

        let seeded = init.next_state;
        let forward = t0 + 300; // 5 due ticks: t0+60, +120, +180, +240, +300

        let skip = compute_due_runs(spec, &seeded, forward, MissedRunPolicy::Skip).unwrap();
        let skip_repeat = compute_due_runs(spec, &seeded, forward, MissedRunPolicy::Skip).unwrap();
        assert_eq!(skip, skip_repeat);
        assert!(skip.runs_to_fire.is_empty());
        assert_eq!(skip.due_count, 5);
        assert_eq!(skip.missed_count, 5);
        assert_eq!(skip.next_due_epoch_secs, Some(t0 + 360));
        assert!(!skip.clock_stepped_back);

        let once = compute_due_runs(spec, &seeded, forward, MissedRunPolicy::RunOnce).unwrap();
        let once_repeat =
            compute_due_runs(spec, &seeded, forward, MissedRunPolicy::RunOnce).unwrap();
        assert_eq!(once, once_repeat);
        assert_eq!(once.runs_to_fire, vec![t0 + 300]);
        assert_eq!(once.due_count, 5);
        assert_eq!(once.missed_count, 4);
        assert_eq!(once.next_due_epoch_secs, Some(t0 + 360));

        // Double-fire prevention: re-evaluating at the same timestamp yields zero runs.
        let dedup =
            compute_due_runs(spec, &once.next_state, forward, MissedRunPolicy::RunOnce).unwrap();
        assert!(dedup.runs_to_fire.is_empty());
        assert_eq!(dedup.due_count, 0);

        let catch_up = compute_due_runs(
            spec,
            &seeded,
            forward,
            MissedRunPolicy::CatchUp { max_runs: 3 },
        )
        .unwrap();
        assert_eq!(catch_up.runs_to_fire, vec![t0 + 60, t0 + 120, t0 + 180]);
        assert_eq!(catch_up.due_count, 5);
        assert_eq!(catch_up.missed_count, 2);
        assert_eq!(catch_up.next_due_epoch_secs, Some(t0 + 360));

        // Catch-up is bounded by MAX_SCHEDULE_CATCH_UP_RUNS.
        let long_outage = t0 + ((MAX_SCHEDULE_CATCH_UP_RUNS as i64) + 10) * 60;
        let capped = compute_due_runs(
            spec,
            &seeded,
            long_outage,
            MissedRunPolicy::CatchUp {
                max_runs: MAX_SCHEDULE_CATCH_UP_RUNS + 5,
            },
        )
        .unwrap();
        assert_eq!(capped.runs_to_fire.len(), MAX_SCHEDULE_CATCH_UP_RUNS);
        assert!(capped.runs_to_fire.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(capped.missed_count, 10);

        // Backward clock jump relative to last_fired lowers high-water mark and emits zero runs.
        let back_from_fired =
            compute_due_runs(spec, &once.next_state, t0 + 120, MissedRunPolicy::RunOnce).unwrap();
        assert!(back_from_fired.clock_stepped_back);
        assert!(back_from_fired.runs_to_fire.is_empty());
        assert_eq!(
            back_from_fired.next_state.last_fired_epoch_secs,
            Some(t0 + 120)
        );
        assert_eq!(back_from_fired.next_due_epoch_secs, Some(t0 + 180));

        // Backward clock jump relative to next_due when last_fired is absent.
        let back_from_next =
            compute_due_runs(spec, &seeded, t0 - 10, MissedRunPolicy::RunOnce).unwrap();
        assert!(back_from_next.clock_stepped_back);
        assert!(back_from_next.runs_to_fire.is_empty());
        assert_eq!(back_from_next.next_due_epoch_secs, Some(t0 + 50));

        // Spec change resets prior counters cleanly.
        let changed = compute_due_runs(
            "every:120s",
            &once.next_state,
            forward,
            MissedRunPolicy::RunOnce,
        )
        .unwrap();
        assert!(changed.runs_to_fire.is_empty());
        assert_eq!(changed.next_state.schedule_spec, "every:120s");
        assert_eq!(changed.next_state.missed_count, 0);
        assert_eq!(changed.next_state.total_runs, 0);
        assert_eq!(changed.next_state.version, SCHEDULE_STATE_VERSION);
    }

    #[test]
    fn compute_due_runs_cron_policies_clock_jump_and_state_round_trip() {
        let spec = "*/5 * * * *";
        let anchor = 1_700_000_100_i64; // Nov 2023, well clear of DST transitions.
        let init = compute_due_runs(
            spec,
            &ScheduleState::new(spec),
            anchor,
            MissedRunPolicy::RunOnce,
        )
        .expect("initial cron evaluation succeeds");
        let first_due = init
            .next_due_epoch_secs
            .expect("cron schedule yields next due timestamp");
        let seeded = init.next_state;
        let now = first_due + 4 * 5 * 60;

        let skip = compute_due_runs(spec, &seeded, now, MissedRunPolicy::Skip).unwrap();
        let once = compute_due_runs(spec, &seeded, now, MissedRunPolicy::RunOnce).unwrap();
        let catch_up =
            compute_due_runs(spec, &seeded, now, MissedRunPolicy::CatchUp { max_runs: 2 }).unwrap();
        let catch_up_repeat =
            compute_due_runs(spec, &seeded, now, MissedRunPolicy::CatchUp { max_runs: 2 }).unwrap();

        assert_eq!(catch_up, catch_up_repeat);
        assert!(skip.runs_to_fire.is_empty());
        assert_eq!(skip.missed_count, skip.due_count);
        assert!(skip.due_count >= 5);

        assert_eq!(once.runs_to_fire.len(), 1);
        assert_eq!(once.missed_count, once.due_count - 1);
        assert_eq!(once.next_due_epoch_secs, skip.next_due_epoch_secs);

        assert_eq!(catch_up.runs_to_fire.len(), 2);
        assert_eq!(catch_up.runs_to_fire[0], first_due);
        assert!(catch_up.runs_to_fire[0] < catch_up.runs_to_fire[1]);
        assert_eq!(catch_up.missed_count, catch_up.due_count - 2);

        // Backward clock jump across cron minutes emits no runs and re-anchors.
        let stepped_back = compute_due_runs(
            spec,
            &once.next_state,
            first_due - 600,
            MissedRunPolicy::RunOnce,
        )
        .unwrap();
        assert!(stepped_back.clock_stepped_back);
        assert!(stepped_back.runs_to_fire.is_empty());
        assert!(stepped_back.next_due_epoch_secs.is_some());

        // Atomic persistence round-trip and tamper detection.
        let dir = tempfile::tempdir().unwrap();
        let state_path = dir.path().join("schedule.json");
        once.next_state
            .save_atomic(&state_path)
            .expect("save_atomic succeeds");
        let loaded = ScheduleState::load(&state_path).expect("load verifies checksum");
        assert_eq!(loaded, once.next_state);

        let mut envelope: Value =
            serde_json::from_slice(&std::fs::read(&state_path).unwrap()).unwrap();
        envelope["state"]["total_runs"] = json!(loaded.total_runs + 99);
        std::fs::write(&state_path, serde_json::to_vec(&envelope).unwrap()).unwrap();
        assert!(
            ScheduleState::load(&state_path).is_err(),
            "tampered schedule state must fail checksum verification"
        );
    }

    fn facts_for_os(id: &str, id_like: &[&str]) -> Facts {
        Facts {
            os: Os {
                id: Some(id.to_owned()),
                id_like: (!id_like.is_empty())
                    .then(|| id_like.iter().map(|entry| (*entry).to_owned()).collect()),
                ..Os::default()
            },
            ..Facts::default()
        }
    }

    fn stub_manifest(name: &str, provides: Option<&str>, when: Option<Value>) -> String {
        let mut obj = json!({
            "name": name,
            "binary": name,
            "parameters": {},
            "arguments": [],
        });
        if let Some(cap) = provides {
            obj["provides"] = json!(cap);
        }
        if let Some(predicate) = when {
            obj["when"] = predicate;
        }
        obj.to_string()
    }

    #[test]
    fn cross_distro_capability_resolution_is_deterministic_and_rejects_ambiguous_ties() {
        let arch_facts = facts_for_os("omarchy", &["arch"]);
        let arch_hints = HostProbeHints::new().with_binaries([
            "pacman",
            "systemctl",
            "wpctl",
            "hyprctl",
            "makoctl",
        ]);
        let arch_profile = HostCapabilityProfile::from_facts_with_hints(&arch_facts, &arch_hints);
        let arch_repeat = HostCapabilityProfile::from_facts_with_hints(&arch_facts, &arch_hints);
        assert_eq!(arch_profile, arch_repeat);
        assert_eq!(arch_profile.distro_family, DistroFamily::Arch);
        assert_eq!(arch_profile.package_manager, PackageManager::Pacman);
        assert_eq!(arch_profile.service_manager, ServiceManager::Systemd);
        assert_eq!(arch_profile.audio_stack, AudioStack::Pipewire);
        assert_eq!(arch_profile.display_server, DisplayServer::Hyprland);
        assert_eq!(arch_profile.notification_daemon, NotificationDaemon::Mako);

        let ubuntu_facts = facts_for_os("ubuntu", &["debian"]);
        let ubuntu_profile = HostCapabilityProfile::from_facts_with_hints(
            &ubuntu_facts,
            &HostProbeHints::new().with_binaries(["apt-get", "systemctl"]),
        );
        assert_eq!(ubuntu_profile.distro_family, DistroFamily::Debian);
        assert_eq!(ubuntu_profile.package_manager, PackageManager::Apt);

        let snap_profile = HostCapabilityProfile::from_facts_with_hints(
            &ubuntu_facts,
            &HostProbeHints::new().with_binaries(["snap", "systemctl"]),
        );
        assert_eq!(snap_profile.package_manager, PackageManager::Snap);

        let unknown_profile = HostCapabilityProfile::from_facts(&facts_for_os("mystery", &[]));
        assert_eq!(unknown_profile.distro_family, DistroFamily::Unknown);

        let sources = vec![
            stub_manifest("pkg.ensure", None, None),
            stub_manifest("apt.ensure", None, None),
            stub_manifest("snap.ensure", None, None),
            stub_manifest("pkg.list", None, None),
            stub_manifest("dpkg.list", None, None),
            stub_manifest("systemd.ensure", None, None),
            stub_manifest("hypr.monitors", None, None),
            stub_manifest("notify.send", None, None),
            // Specificity tie-break: same priority, more constraints wins.
            stub_manifest(
                "custom.general",
                Some("custom.spec"),
                Some(json!({ "distro_family": "arch", "priority": 5 })),
            ),
            stub_manifest(
                "custom.specific",
                Some("custom.spec"),
                Some(json!({
                    "distro_family": "arch",
                    "package_manager": "pacman",
                    "priority": 5
                })),
            ),
            // Ambiguous tie: identical priority & specificity on Arch.
            stub_manifest(
                "tie.beta",
                Some("custom.tie"),
                Some(json!({ "distro_family": "arch", "priority": 10 })),
            ),
            stub_manifest(
                "tie.alpha",
                Some("custom.tie"),
                Some(json!({ "distro_family": "arch", "priority": 10 })),
            ),
        ];
        let registry = Registry::from_sources(&sources).expect("registry builds");

        assert_eq!(
            registry
                .resolve_for_profile("package.ensure", &arch_profile)
                .unwrap()
                .name,
            "pkg.ensure"
        );
        assert_eq!(
            registry
                .resolve_for_profile("package.list", &arch_profile)
                .unwrap()
                .name,
            "pkg.list"
        );
        assert_eq!(
            registry
                .resolve_for_profile("service.ensure", &arch_profile)
                .unwrap()
                .name,
            "systemd.ensure"
        );
        assert_eq!(
            registry
                .resolve_for_profile("display.monitors", &arch_profile)
                .unwrap()
                .name,
            "hypr.monitors"
        );
        assert_eq!(
            registry
                .resolve_for_profile("notification.send", &arch_profile)
                .unwrap()
                .name,
            "notify.send"
        );

        let ubuntu_resolved = registry
            .resolve_for_profile_explained("package.ensure", &ubuntu_profile)
            .unwrap();
        assert_eq!(ubuntu_resolved.manifest.name, "apt.ensure");
        assert_eq!(ubuntu_resolved.source, ResolutionSource::ProviderMap);

        assert_eq!(
            registry
                .resolve_for_profile("package.ensure", &snap_profile)
                .unwrap()
                .name,
            "snap.ensure"
        );
        assert_eq!(
            registry
                .resolve_for_profile("package.list", &ubuntu_profile)
                .unwrap()
                .name,
            "dpkg.list"
        );

        // Specificity tie-break selects the more specific manifest.
        let spec_resolved = registry
            .resolve_for_profile_explained("custom.spec", &arch_profile)
            .unwrap();
        assert_eq!(spec_resolved.manifest.name, "custom.specific");
        assert_eq!(spec_resolved.source, ResolutionSource::ManifestProvides);

        // Unsupported distro fails closed.
        let unsupported = registry
            .resolve_for_profile("package.ensure", &unknown_profile)
            .unwrap_err();
        assert!(
            unsupported.to_string().contains("unsupported platform"),
            "unexpected error: {unsupported:#}"
        );

        // Ambiguous ties fail closed with sorted candidate names.
        let ambiguous = registry
            .resolve_for_profile("custom.tie", &arch_profile)
            .unwrap_err();
        let message = ambiguous.to_string();
        assert!(
            message.contains("ambiguous capability") && message.contains("tie.alpha, tie.beta"),
            "unexpected ambiguity error: {message}"
        );

        // Provider map ambiguity error is independent of rule insertion order.
        let rule_when = CapabilityWhen {
            distro_family: Some("arch".into()),
            priority: 1,
            ..CapabilityWhen::default()
        };
        let map_ab = CapabilityProviderMap::new()
            .with_rule("cap.tie", "alpha", rule_when.clone())
            .with_rule("cap.tie", "beta", rule_when.clone());
        let map_ba = CapabilityProviderMap::new()
            .with_rule("cap.tie", "beta", rule_when.clone())
            .with_rule("cap.tie", "alpha", rule_when);
        let err_ab = map_ab
            .resolve_name("cap.tie", &arch_profile)
            .unwrap_err()
            .to_string();
        let err_ba = map_ba
            .resolve_name("cap.tie", &arch_profile)
            .unwrap_err()
            .to_string();
        assert!(err_ab.contains("ambiguous capability"), "{err_ab}");
        assert_eq!(err_ab, err_ba);
    }
}

#[cfg(all(feature = "model", not(target_arch = "wasm32")))]
mod model_determinism {
    use flow::models::{
        diagnostic, fixture_miss_field, label_tree_level_request, lint_fixture_dir,
        parse_model_budget, route_label_tree_with_fixture_dir, run, LabelTreeOptions,
        RunModelBudget,
    };
    use serde_json::{json, Value};
    use sha2::{Digest, Sha256};
    use std::collections::BTreeMap;

    fn sha256_hex(bytes: &[u8]) -> String {
        use std::fmt::Write as _;
        Sha256::digest(bytes)
            .iter()
            .fold(String::with_capacity(64), |mut out, byte| {
                let _ = write!(out, "{byte:02x}");
                out
            })
    }

    #[test]
    fn model_fixture_hashing_and_replay_are_independent_of_json_key_order() {
        let canonical = br#"{"criteria":{"other":"Routine","urgent":"Needs action"},"kind":"classify","minimum":70,"model":"jev-latest","provider":"jev","question":"Is this urgent?","state":{"a":1,"b":2}}"#;
        let expected_hash = sha256_hex(canonical);

        // Intentionally write expected_request with reversed key ordering.
        let raw_fixture = r#"{
  "expected_request": {
    "state": {"b": 2, "a": 1},
    "question": "Is this urgent?",
    "provider": "jev",
    "model": "jev-latest",
    "minimum": 70,
    "kind": "classify",
    "criteria": {"urgent": "Needs action", "other": "Routine"}
  },
  "response": {
    "model": "jev-latest",
    "answers": {
      "decision": {
        "type": "choice",
        "choice": "urgent",
        "confidence": 0.91,
        "probabilities": {"urgent": 0.91, "other": 0.09}
      }
    },
    "usage": {"input_tokens": 8, "output_tokens": 2}
  }
}"#;

        let dir = tempfile::tempdir().unwrap();
        let dir_str = dir.path().to_str().unwrap();
        let fixture_path = dir.path().join(format!("{expected_hash}.json"));
        std::fs::write(&fixture_path, raw_fixture).unwrap();

        assert!(
            lint_fixture_dir(dir_str).unwrap().is_empty(),
            "reversed-key expected_request must hash to the same canonical filename"
        );

        let args: Vec<String> = [
            "classify",
            "--provider",
            "jev",
            "--model",
            "jev-latest",
            "--question",
            "Is this urgent?",
            "--criteria",
            r#"{"urgent":"Needs action","other":"Routine"}"#,
            "--minimum",
            "70",
            "--fixture-dir",
            dir_str,
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();

        // Both key orderings of input state must hit the exact same fixture and emit identical bytes.
        let mut out_ba = Vec::new();
        run(&args, &mut &br#"{"b":2,"a":1}"#[..], &mut out_ba)
            .expect("first key ordering replays fixture");
        let mut out_ab = Vec::new();
        run(&args, &mut &br#"{"a":1,"b":2}"#[..], &mut out_ab)
            .expect("second key ordering replays fixture");
        assert_eq!(out_ba, out_ab);

        let parsed: Value = serde_json::from_slice(&out_ba).unwrap();
        assert_eq!(parsed["transport"], "fixture");
        assert_eq!(parsed["label"], "urgent");
        assert_eq!(parsed["confidence_percent"], 91);
        assert_eq!(parsed["accepted"], true);

        // Changing a single field fails closed with fixture_missing and names the field.
        let mut changed_args = args.clone();
        changed_args[6] = "Is this routine?".to_owned();
        let miss_err = run(
            &changed_args,
            &mut &br#"{"a":1,"b":2}"#[..],
            &mut Vec::new(),
        )
        .expect_err("changed question must miss fixture");
        assert_eq!(diagnostic(&miss_err), "fixture_missing");
        assert_eq!(fixture_miss_field(&miss_err), Some("question"));

        // Editing expected_request inside the fixture file is detected by lint_fixture_dir.
        let tampered = raw_fixture.replace("Is this urgent?", "Tampered?");
        std::fs::write(&fixture_path, tampered).unwrap();
        assert_eq!(
            lint_fixture_dir(dir_str).unwrap(),
            vec![format!("{expected_hash}.json")]
        );
    }

    #[test]
    fn label_tree_level_request_and_offline_routing_are_deterministic() {
        let mut criteria_ab = BTreeMap::new();
        criteria_ab.insert("billing".to_owned(), "Billing questions".to_owned());
        criteria_ab.insert("tech".to_owned(), "Technical help".to_owned());
        criteria_ab.insert(
            "none".to_owned(),
            "none of the labels above fits the input".to_owned(),
        );

        let mut criteria_ba = BTreeMap::new();
        criteria_ba.insert("tech".to_owned(), "Technical help".to_owned());
        criteria_ba.insert(
            "none".to_owned(),
            "none of the labels above fits the input".to_owned(),
        );
        criteria_ba.insert("billing".to_owned(), "Billing questions".to_owned());

        let req_a = label_tree_level_request(
            "Route ticket",
            json!("invoice mismatch"),
            &criteria_ab,
            60,
            Some("jev-latest"),
        );
        let req_b = label_tree_level_request(
            "Route ticket",
            json!("invoice mismatch"),
            &criteria_ba,
            60,
            Some("jev-latest"),
        );
        let bytes_a = serde_json::to_vec(&req_a).unwrap();
        let bytes_b = serde_json::to_vec(&req_b).unwrap();
        assert_eq!(bytes_a, bytes_b);

        let dir = tempfile::tempdir().unwrap();
        let hash = sha256_hex(&bytes_a);
        let fixture = json!({
            "expected_request": req_a,
            "response": {
                "model": "jev-latest",
                "answers": {
                    "decision": {
                        "type": "choice",
                        "choice": "billing",
                        "confidence": 0.88,
                        "probabilities": {
                            "billing": 0.88,
                            "tech": 0.08,
                            "none": 0.04
                        }
                    }
                },
                "usage": { "input_tokens": 10, "output_tokens": 3 }
            }
        });
        std::fs::write(
            dir.path().join(format!("{hash}.json")),
            serde_json::to_vec(&fixture).unwrap(),
        )
        .unwrap();

        let tree = json!({
            "children": [
                { "id": "billing", "description": "Billing questions" },
                { "id": "tech", "description": "Technical help" }
            ]
        });
        let options = LabelTreeOptions {
            minimums: vec![60],
            ..LabelTreeOptions::default()
        };
        let dir_str = dir.path().to_str().unwrap();

        let budget_1 = RunModelBudget::new(parse_model_budget("calls=2,tokens=100").unwrap());
        let trace_1 = route_label_tree_with_fixture_dir(
            &tree,
            &options,
            "Route ticket",
            "invoice mismatch",
            dir_str,
            Some("jev-latest"),
            Some(&budget_1),
        )
        .expect("offline route succeeds");
        let budget_2 = RunModelBudget::new(parse_model_budget("calls=2,tokens=100").unwrap());
        let trace_2 = route_label_tree_with_fixture_dir(
            &tree,
            &options,
            "Route ticket",
            "invoice mismatch",
            dir_str,
            Some("jev-latest"),
            Some(&budget_2),
        )
        .expect("repeated offline route succeeds");

        assert!(trace_1.accepted);
        assert_eq!(trace_1.leaf.as_deref(), Some("billing"));
        assert_eq!(
            serde_json::to_string(&trace_1.to_json()).unwrap(),
            serde_json::to_string(&trace_2.to_json()).unwrap()
        );
        assert_eq!(budget_1.usage().calls, 1);
        assert_eq!(budget_1.usage().tokens, 13);
        assert_eq!(budget_1.usage(), budget_2.usage());
    }
}

#[cfg(all(feature = "tooling", not(target_arch = "wasm32")))]
mod discovery_determinism {
    use flow::discovery::{
        discover_programs, render_program_discovery_json, render_program_discovery_table,
        ProgramDiscoveryFilter, ProgramDiscoveryOptions, PROGRAM_DISCOVERY_PROTOCOL,
    };
    use flow::manifest::Registry;
    use flow::program_files::{ProgramKind, ProgramWalkLimits};

    #[test]
    fn discover_programs_json_and_table_output_are_sorted_and_deterministic() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir_all(&sub).unwrap();

        // Create files in intentionally unsorted order.
        std::fs::write(
            dir.path().join("zeta.program"),
            "# execute-description: Zeta tool\n# omarchy:group=ops\naccept name as text\nproduce text described as \"Out\"\nrun \"true\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("alpha.program"),
            "# execute-description: Alpha tool\n# omarchy:group=ops\naccept count as integer with default 1\nrun \"true\"\n",
        )
        .unwrap();
        std::fs::write(
            sub.join("middle.program"),
            "# execute-description: Middle tool\n# omarchy:group=dev\naccept verbose as boolean from flag \"--verbose\"\nrun \"true\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("broken.program"),
            "run \"printf\" with values [\"unterminated\n",
        )
        .unwrap();

        let registry = Registry::default();
        let options = ProgramDiscoveryOptions {
            roots: vec![dir.path().to_path_buf()],
            recursive: true,
            limits: ProgramWalkLimits::default(),
            filter: ProgramDiscoveryFilter::default(),
            show_errors: true,
        };

        let first = discover_programs(&options, Some(&registry)).expect("first discovery");
        let second = discover_programs(&options, Some(&registry)).expect("second discovery");
        assert_eq!(first, second);
        assert_eq!(first.protocol, PROGRAM_DISCOVERY_PROTOCOL);
        assert_eq!(first.total_scanned, 4);
        assert_eq!(first.matched, 3);
        assert_eq!(first.errors.len(), 1);
        assert_eq!(first.errors[0].path, "broken.program");

        let paths: Vec<String> = first
            .programs
            .iter()
            .map(|program| program.path.replace('\\', "/"))
            .collect();
        assert_eq!(
            paths,
            vec!["alpha.program", "sub/middle.program", "zeta.program"]
        );

        assert_eq!(
            render_program_discovery_json(&first, false).unwrap(),
            render_program_discovery_json(&second, false).unwrap()
        );
        assert_eq!(
            render_program_discovery_json(&first, true).unwrap(),
            render_program_discovery_json(&second, true).unwrap()
        );

        let table_a = render_program_discovery_table(&first);
        let table_b = render_program_discovery_table(&second);
        assert_eq!(table_a, table_b);
        let pos_alpha = table_a.find("alpha.program").expect("alpha in table");
        let pos_middle = table_a.find("middle.program").expect("middle in table");
        let pos_zeta = table_a.find("zeta.program").expect("zeta in table");
        assert!(pos_alpha < pos_middle && pos_middle < pos_zeta);

        // Filtered discovery stays deterministic and sorted.
        let filtered_opts = ProgramDiscoveryOptions {
            filter: ProgramDiscoveryFilter {
                kind: Some(ProgramKind::Finite),
                tag: Some("ops".to_owned()),
                ..ProgramDiscoveryFilter::default()
            },
            ..options
        };
        let filtered_1 = discover_programs(&filtered_opts, Some(&registry)).unwrap();
        let filtered_2 = discover_programs(&filtered_opts, Some(&registry)).unwrap();
        assert_eq!(filtered_1, filtered_2);
        let filtered_paths: Vec<&str> = filtered_1
            .programs
            .iter()
            .map(|program| program.path.as_str())
            .collect();
        assert_eq!(filtered_paths, vec!["alpha.program", "zeta.program"]);
    }

    #[cfg(unix)]
    #[test]
    fn inventory_search_paths_returns_sorted_commands() {
        use flow::discovery::inventory_search_paths;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        for name in ["z-tool", "a-tool", "m-tool"] {
            let path = dir.path().join(name);
            std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let first = inventory_search_paths(&[dir.path().to_path_buf()]);
        let second = inventory_search_paths(&[dir.path().to_path_buf()]);
        assert_eq!(first, second);
        let names: Vec<&str> = first.iter().map(|cmd| cmd.name.as_str()).collect();
        assert_eq!(names, vec!["a-tool", "m-tool", "z-tool"]);
    }
}

#[cfg(unix)]
mod checkpoint_idempotency {
    use flow::manifest::Registry;
    use flow::parser;
    use flow::runtime::{run_checkpointed, CheckpointOptions, RunOptions};
    use std::os::unix::fs::PermissionsExt;

    fn is_sha256_hex(value: &str) -> bool {
        value.len() == 64
            && value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    }

    #[test]
    fn checkpoint_idempotency_key_is_stable_across_retry_and_distinct_per_node_and_run() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().join("work");
        std::fs::create_dir_all(&cwd).unwrap();

        let probe = cwd.join("probe.sh");
        std::fs::write(
            &probe,
            "#!/bin/sh\n\
             printf '%s\\n' \"$EXECUTE_IDEMPOTENCY_KEY\" >> keys.log\n\
             if [ -f fail.once ]; then\n\
               rm fail.once\n\
               exit 1\n\
             fi\n\
             printf '%s' \"$EXECUTE_IDEMPOTENCY_KEY\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o755)).unwrap();

        let source = "run \"./probe.sh\"\nrun \"./probe.sh\"\n";
        let program_path = cwd.join("main.program");
        std::fs::write(&program_path, source).unwrap();
        let program = parser::parse(source).expect("checkpoint program parses");
        let registry = Registry::default();
        let options = RunOptions::new(cwd.clone());

        // Trigger a failure on node 0 attempt 1, then resume with retry_uncertain.
        std::fs::write(cwd.join("fail.once"), b"1").unwrap();
        let ckpt_a = temp.path().join("ckpt-a");
        let first_opts = CheckpointOptions {
            directory: ckpt_a.clone(),
            program_path: program_path.clone(),
            resume: false,
            retry_uncertain: false,
        };
        assert!(
            run_checkpointed(&program, &registry, &options, &first_opts).is_err(),
            "first attempt should fail on node 0"
        );

        let resume_opts = CheckpointOptions {
            directory: ckpt_a,
            program_path: program_path.clone(),
            resume: true,
            retry_uncertain: true,
        };
        let resumed = run_checkpointed(&program, &registry, &options, &resume_opts)
            .expect("resume with retry_uncertain succeeds");

        let log_a = std::fs::read_to_string(cwd.join("keys.log")).unwrap();
        let keys_a: Vec<&str> = log_a.lines().collect();
        assert_eq!(
            keys_a.len(),
            3,
            "expected node0 attempt1, node0 attempt2, and node1; got {keys_a:?}"
        );
        for key in &keys_a {
            assert!(is_sha256_hex(key), "invalid idempotency key: {key:?}");
        }
        assert_eq!(
            keys_a[0], keys_a[1],
            "retried node attempt must receive the identical idempotency key"
        );
        assert_ne!(
            keys_a[0], keys_a[2],
            "distinct nodes in the same run must receive distinct idempotency keys"
        );
        assert_eq!(resumed.output, keys_a[2].as_bytes());

        // A second fresh checkpoint run receives distinct run-scoped idempotency keys.
        std::fs::remove_file(cwd.join("keys.log")).unwrap();
        let ckpt_b = temp.path().join("ckpt-b");
        let fresh_opts = CheckpointOptions {
            directory: ckpt_b,
            program_path,
            resume: false,
            retry_uncertain: false,
        };
        let fresh = run_checkpointed(&program, &registry, &options, &fresh_opts)
            .expect("second fresh checkpoint run succeeds");

        let log_b = std::fs::read_to_string(cwd.join("keys.log")).unwrap();
        let keys_b: Vec<&str> = log_b.lines().collect();
        assert_eq!(keys_b.len(), 2, "got {keys_b:?}");
        for key in &keys_b {
            assert!(is_sha256_hex(key), "invalid idempotency key: {key:?}");
        }
        assert_ne!(keys_b[0], keys_b[1]);
        assert_ne!(
            keys_b[0], keys_a[0],
            "separate checkpoint runs must derive distinct idempotency keys"
        );
        assert_eq!(fresh.output, keys_b[1].as_bytes());
    }
}
