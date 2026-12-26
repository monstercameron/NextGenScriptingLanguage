//! Failure-family triage for issue #383: `examples/omarchy-triage/triage.program` must
//! parse, format idempotently, and pass the static checker with no errors; every detector
//! in `detectors.json` must appear verbatim as a quoted fixed phrase in the program and map
//! to a safe, read-first entry in `remediations.json`; the 20-log offline corpus must
//! classify 20/20 accurately; failing-step window extraction must bound output to <= 200
//! lines between `Starting:` and `Failed:`; and `redact.text` must strip planted secrets
//! from `TRIAGE` headers and evidence while keeping detector phrases intact.

use flow::manifest::Registry;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

fn triage_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/omarchy-triage")
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// The detector table as `(family, phrase)` pairs, in table order.
fn detectors() -> Vec<(String, String)> {
    let table: serde_json::Value =
        serde_json::from_str(&read(&triage_dir().join("detectors.json"))).unwrap();
    table
        .as_array()
        .expect("detectors.json is an array")
        .iter()
        .map(|entry| {
            assert_eq!(entry["match"], "fixed", "stage 1 uses fixed phrases only");
            assert_eq!(
                entry["source"], "deterministic",
                "stage 1 detectors are deterministic"
            );
            (
                entry["family"].as_str().unwrap().to_string(),
                entry["phrase"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

/// The family of the first detector, in table order, whose phrase occurs in the log text.
fn triage(log: &str, table: &[(String, String)]) -> Option<String> {
    table
        .iter()
        .find(|(_, phrase)| log.contains(phrase.as_str()))
        .map(|(family, _)| family.clone())
}

/// Mirrors the bounded `Starting:`..`Failed:` awk extractor in `triage.program`:
/// selects the latest completed failing step (`Starting:`..`Failed:`), falling back
/// to the open `Starting:` step or the whole log, and keeps at most the last 200 lines.
fn extract_failing_window(log: &str) -> Vec<&str> {
    let lines: Vec<&str> = log.lines().collect();
    let mut step: Vec<&str> = Vec::new();
    let mut fail: Vec<&str> = Vec::new();
    let mut in_step = false;

    for &line in &lines {
        if line.starts_with("Starting:") {
            in_step = true;
            step.clear();
        }
        if in_step {
            step.push(line);
            if line.starts_with("Failed:") {
                fail = step.clone();
                in_step = false;
            }
        }
    }

    let chosen = if !fail.is_empty() {
        fail
    } else if !step.is_empty() {
        step
    } else {
        lines
    };
    let start = chosen.len().saturating_sub(200);
    chosen[start..].to_vec()
}

#[test]
fn triage_program_parses_and_passes_static_checks() {
    let path = triage_dir().join("triage.program");
    let source = read(&path);
    flow::parser::parse(&source).unwrap_or_else(|error| panic!("{error:#}"));
    let manifests_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
    let registry = Registry::load(&manifests_dir).expect("load manifests");
    let diagnostics = flow::diagnostics::analyze_source_at(&source, Some(&path), &registry);
    let errors: Vec<String> = diagnostics
        .iter()
        .map(|diagnostic| serde_json::to_value(diagnostic).expect("diagnostic serializes"))
        .filter(|value| value["severity"] == "error")
        .map(|value| value.to_string())
        .collect();
    assert!(errors.is_empty(), "static errors: {errors:?}");
}

#[test]
fn triage_program_formats_cleanly_and_wires_window_redaction_and_stage2() {
    let source = read(&triage_dir().join("triage.program"));
    let formatted = flow::format::format_program(&source)
        .unwrap_or_else(|error| panic!("format failed: {error}"));
    let twice = flow::format::format_program(&formatted)
        .unwrap_or_else(|error| panic!("second format failed: {error}"));
    assert_eq!(formatted, twice, "triage.program formatting is idempotent");

    for required in [
        "Starting:",
        "Failed:",
        "200",
        "redact.text",
        "jev.classify",
        "minimum 80",
        "TRIAGE family=",
        "confidence=100 source=deterministic",
        "source=jev",
        "family=unclassified",
    ] {
        assert!(
            source.contains(required),
            "triage.program is missing expected contract token: {required}"
        );
    }
}

#[test]
fn every_detector_phrase_is_in_the_program() {
    let source = read(&triage_dir().join("triage.program"));
    for (family, phrase) in detectors() {
        assert!(
            source.contains(&format!("\"{phrase}\"")),
            "detector {family} phrase is not in triage.program: {phrase}"
        );
    }
}

#[test]
fn fixtures_give_the_expected_family_and_clean_log_gives_none() {
    let table = detectors();
    let fixtures = [
        ("pacman-conflict.log", Some("package-conflict")),
        ("disk-full.log", Some("disk-space")),
    ];
    for (name, expected) in fixtures {
        let log = read(&triage_dir().join("fixtures").join(name));
        assert_eq!(triage(&log, &table).as_deref(), expected, "fixture {name}");
    }

    let clean = "Starting: update-system-pkgs\n:: Synchronizing package databases...\n\
                 Completed: update-system-pkgs\n";
    assert_eq!(triage(clean, &table), None);
}

#[test]
fn every_detector_family_has_safe_read_first_remediation() {
    let remediations: serde_json::Value =
        serde_json::from_str(&read(&triage_dir().join("remediations.json"))).unwrap();
    let catalog = remediations
        .as_object()
        .expect("remediations.json is an object");

    let mut families: BTreeSet<String> = detectors().into_iter().map(|(f, _)| f).collect();
    families.insert("unclassified".to_string());

    for family in &families {
        let entry = catalog
            .get(family)
            .unwrap_or_else(|| panic!("missing remediation for family {family}"));
        assert_eq!(entry["family"].as_str(), Some(family.as_str()));
        for field in ["title", "category", "summary"] {
            assert!(
                entry[field].as_str().is_some_and(|s| !s.trim().is_empty()),
                "remediation {family}.{field} must be non-empty"
            );
        }
        for list_field in ["read_first", "guidance", "verify", "existing_commands"] {
            let items = entry[list_field]
                .as_array()
                .unwrap_or_else(|| panic!("remediation {family}.{list_field} must be an array"));
            assert!(
                !items.is_empty(),
                "remediation {family}.{list_field} must not be empty"
            );
            for item in items {
                assert!(
                    item.as_str().is_some_and(|s| !s.trim().is_empty()),
                    "remediation {family}.{list_field} items must be non-empty strings"
                );
            }
        }
        for cmd_field in ["read_first", "verify"] {
            for cmd in entry[cmd_field].as_array().unwrap() {
                let text = cmd.as_str().unwrap();
                for unsafe_pattern in ["rm -rf", "--overwrite '*'", "chmod 777", "curl -k"] {
                    assert!(
                        !text.contains(unsafe_pattern),
                        "remediation {family}.{cmd_field} must stay safe/read-first: {text}"
                    );
                }
            }
        }
    }
}

#[test]
fn corpus_has_twenty_logs_and_all_classify_as_expected() {
    let table = detectors();
    let corpus_dir = triage_dir().join("corpus");
    let mut actual_files: Vec<String> = std::fs::read_dir(&corpus_dir)
        .expect("read corpus directory")
        .map(|entry| entry.expect("corpus entry").file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".log"))
        .collect();
    actual_files.sort();
    assert_eq!(actual_files.len(), 20, "expected 20 corpus logs");

    let expected = [
        ("01-file-conflict.log", "file-conflict"),
        ("02-package-conflict.log", "package-conflict"),
        ("03-disk-space.log", "disk-space"),
        ("04-pacman-lock.log", "pacman-lock"),
        ("05-pacman-mirror.log", "pacman-mirror"),
        ("06-pacman-keyring.log", "pacman-keyring"),
        ("07-pacman-dependency.log", "pacman-dependency"),
        ("08-systemd-failed.log", "systemd-failed"),
        ("09-systemd-masked.log", "systemd-masked"),
        ("10-hyprland-config.log", "hyprland-config"),
        ("11-hyprland-ipc.log", "hyprland-ipc"),
        ("12-network-unreachable.log", "network-unreachable"),
        ("13-dns-resolution.log", "dns-resolution"),
        ("14-tls-error.log", "tls-error"),
        ("15-gpu-driver.log", "gpu-driver"),
        ("16-dkms-build.log", "dkms-build"),
        ("17-initramfs-failure.log", "initramfs-failure"),
        ("18-sudoers-error.log", "sudoers-error"),
        ("19-permission-denied.log", "permission-denied"),
        ("20-interrupted.log", "interrupted"),
    ];
    let expected_names: Vec<String> = expected.iter().map(|(n, _)| (*n).to_string()).collect();
    assert_eq!(actual_files, expected_names, "corpus filenames match table");

    let mut matched_phrases = BTreeSet::new();
    for (name, family) in expected {
        let log = read(&corpus_dir.join(name));
        let window = extract_failing_window(&log).join("\n");
        let got = triage(&window, &table);
        assert_eq!(got.as_deref(), Some(family), "corpus fixture {name}");
        if let Some((_, phrase)) = table.iter().find(|(_, p)| window.contains(p.as_str())) {
            matched_phrases.insert(phrase.clone());
        }
    }

    // Cover the second pacman-keyring variant (`is unknown trust`) as well.
    let unknown_trust = "Starting: update-system-pkgs\n\
        error: foo: signature from \"Maintainer\" is unknown trust\n\
        Failed: update-system-pkgs (exit code: 1)\n";
    assert_eq!(
        triage(unknown_trust, &table).as_deref(),
        Some("pacman-keyring")
    );
    matched_phrases.insert("is unknown trust".to_string());

    for (family, phrase) in &table {
        assert!(
            matched_phrases.contains(phrase),
            "detector {family} phrase was never exercised: {phrase}"
        );
    }

    let off_pattern = "Starting: custom-hook\n\
        unexpected widget fizzle in phase 7\n\
        Failed: custom-hook (exit code: 42)\n";
    assert_eq!(triage(off_pattern, &table), None);
}

#[test]
fn failing_step_window_is_bounded_to_last_200_lines() {
    // Case 1: completed step 1, 250-line failing step 2, completed step 3.
    let mut multi = String::from("Starting: step-1\nok line\nCompleted: step-1\n");
    multi.push_str("Starting: step-2\n");
    for i in 1..=248 {
        multi.push_str(&format!("step-2 detail {i}\n"));
    }
    multi.push_str("error: No space left on device\n");
    multi.push_str("Failed: step-2 (exit code: 1)\n");
    multi.push_str("Starting: step-3\npost cleanup\nCompleted: step-3\n");

    let win = extract_failing_window(&multi);
    assert_eq!(win.len(), 200);
    assert_eq!(win.first().copied(), Some("step-2 detail 51"));
    assert_eq!(win.last().copied(), Some("Failed: step-2 (exit code: 1)"));
    assert!(!win
        .iter()
        .any(|l| l.contains("step-1") || l.contains("step-3")));
    assert_eq!(
        triage(&win.join("\n"), &detectors()).as_deref(),
        Some("disk-space")
    );

    // Case 2: open Starting: step with no Failed: line still caps at 200 lines.
    let mut open = String::from("Starting: open-step\n");
    for i in 1..=240 {
        open.push_str(&format!("open line {i}\n"));
    }
    let open_win = extract_failing_window(&open);
    assert_eq!(open_win.len(), 200);
    assert_eq!(open_win.last().copied(), Some("open line 240"));

    // Case 3: markerless log caps at last 200 lines.
    let mut raw = String::new();
    for i in 1..=260 {
        raw.push_str(&format!("raw line {i}\n"));
    }
    let raw_win = extract_failing_window(&raw);
    assert_eq!(raw_win.len(), 200);
    assert_eq!(raw_win.first().copied(), Some("raw line 61"));
    assert_eq!(raw_win.last().copied(), Some("raw line 260"));

    // Case 4: short failing step keeps every line intact.
    let short = "Starting: s\nboom\nFailed: s (exit code: 1)\n";
    assert_eq!(
        extract_failing_window(short),
        vec!["Starting: s", "boom", "Failed: s (exit code: 1)"]
    );
}

#[test]
fn triage_header_and_evidence_redact_planted_secrets() {
    let table = detectors();
    let ssid = "HomeOffice-5G-Secret";
    let hostname = "cam-thinkpad-lab";
    let mac = "AA:BB:CC:DD:EE:FF";
    let ipv4 = "192.0.2.42";
    let ipv6 = "2001:db8::42";
    let email = "ops@example.com";
    let url_pass = "s3cr3tPassw0rd";
    let token = format!("ghp_{}", "a1b2c3d4e5".repeat(3));
    let literals = [ssid, hostname];

    let raw_log = format!(
        "Starting: network-sync\n\
         host={hostname} ssid={ssid} mac={mac} ip={ipv4} ip6={ipv6}\n\
         contact={email} proxy=https://user:{url_pass}@proxy.example.org/auth\n\
         Authorization: Bearer {token}\n\
         curl: (7) Failed to connect: Network is unreachable\n\
         Failed: network-sync (exit code: 1)\n"
    );

    let window = extract_failing_window(&raw_log).join("\n");
    let redacted = flow::redact::redact_text(&window, &literals).expect("redact_text succeeds");
    assert!(
        redacted.counts.literal >= 2,
        "expected SSID and hostname literals redacted: {:?}",
        redacted.counts
    );
    assert!(redacted.counts.mac >= 1);
    assert!(redacted.counts.ipv4 >= 1);
    assert!(redacted.counts.ipv6 >= 1);
    assert!(redacted.counts.email >= 1);
    assert!(redacted.counts.url_credential >= 1);
    assert!(redacted.counts.token >= 1);

    let family = triage(&redacted.text, &table).expect("detector survives redaction");
    assert_eq!(family, "network-unreachable");
    let evidence = redacted
        .text
        .lines()
        .enumerate()
        .filter(|(_, line)| line.contains("Network is unreachable"))
        .map(|(idx, line)| format!("{}:{line}", idx + 1))
        .collect::<Vec<_>>()
        .join("\n");
    let output = format!("TRIAGE family={family} confidence=100 source=deterministic\n{evidence}");

    assert!(
        flow::redact::require_clean(&output, &literals),
        "TRIAGE output must be clean after redaction: {output}"
    );
    for secret in [ssid, hostname, mac, ipv4, ipv6, email, url_pass, &token] {
        assert!(!output.contains(secret), "leaked secret {secret}");
    }

    // Verify no detector phrase itself is altered by redact.text.
    for (det_family, phrase) in &table {
        let pass = flow::redact::redact_text(phrase, &[]).expect("redact phrase");
        assert_eq!(
            pass.text, *phrase,
            "redact.text altered detector {det_family} phrase: {phrase}"
        );
    }
}
