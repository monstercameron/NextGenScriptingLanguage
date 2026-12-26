//! Issue #385: three-way hunk selection and composition over config-like line lists.

use flow::merge3::{
    apply_confidence_threshold, compose_with_classifications, is_composed_from, merge,
    validate_json_file, AllowlistedConfigPath, Decision, HunkClassification, PathValidationError,
    SafeMergeError, SafeMergePlan, DEFAULT_CONFIDENCE_THRESHOLD, MARKER_DEFAULT, MARKER_SPLIT,
    MARKER_USER,
};
use proptest::collection::vec;
use proptest::prelude::*;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

const BASE: [&str; 3] = [
    "bind = SUPER, Q, killactive",
    "bind = SUPER, T, exec, terminal",
    "monitor = , preferred, auto, 1",
];

type Lines = Vec<&'static str>;
type Case = (Lines, Lines, Lines, Vec<Decision>, Lines);

/// Each case: base, user, default, expected decisions per hunk, expected composed lines.
fn fixtures() -> Vec<Case> {
    use Decision::{Human, KeepUser, TakeDefault};
    let b = BASE.to_vec();
    vec![
        // 1. The user adds a binding: keep it.
        (
            b.clone(),
            vec![BASE[0], BASE[1], "bind = SUPER, G, exec, git", BASE[2]],
            b.clone(),
            vec![KeepUser],
            vec![BASE[0], BASE[1], "bind = SUPER, G, exec, git", BASE[2]],
        ),
        // 2. The new default changes the monitor line and the user did not: take it.
        (
            b.clone(),
            b.clone(),
            vec![BASE[0], BASE[1], "monitor = , preferred, auto, 2"],
            vec![TakeDefault],
            vec![BASE[0], BASE[1], "monitor = , preferred, auto, 2"],
        ),
        // 3. Both sides make the same change: keep the user's copy.
        (
            b.clone(),
            vec![BASE[0], "bind = SUPER, T, exec, kitty", BASE[2]],
            vec![BASE[0], "bind = SUPER, T, exec, kitty", BASE[2]],
            vec![KeepUser],
            vec![BASE[0], "bind = SUPER, T, exec, kitty", BASE[2]],
        ),
        // 4. Both sides change the same line differently: a human decides.
        (
            b.clone(),
            vec![BASE[0], "bind = SUPER, T, exec, foot", BASE[2]],
            vec![BASE[0], "bind = SUPER, T, exec, alacritty", BASE[2]],
            vec![Human],
            vec![
                BASE[0],
                MARKER_USER,
                "bind = SUPER, T, exec, foot",
                MARKER_SPLIT,
                "bind = SUPER, T, exec, alacritty",
                MARKER_DEFAULT,
                BASE[2],
            ],
        ),
        // 5. Separate hunks: the user edits line one, the default edits line three.
        (
            b.clone(),
            vec!["bind = SUPER, Q, close", BASE[1], BASE[2]],
            vec![BASE[0], BASE[1], "monitor = , preferred, auto, 2"],
            vec![KeepUser, TakeDefault],
            vec![
                "bind = SUPER, Q, close",
                BASE[1],
                "monitor = , preferred, auto, 2",
            ],
        ),
        // 6. The default rewrites the whole file and the user did not touch it.
        (
            b.clone(),
            b.clone(),
            vec!["theme = dark", "gaps = 4"],
            vec![TakeDefault],
            vec!["theme = dark", "gaps = 4"],
        ),
        // 7. The user deletes a line: keep the deletion.
        (
            b.clone(),
            vec![BASE[0], BASE[2]],
            b.clone(),
            vec![KeepUser],
            vec![BASE[0], BASE[2]],
        ),
        // 8. The default appends a line: take the addition.
        (
            b.clone(),
            b.clone(),
            vec![BASE[0], BASE[1], BASE[2], "bind = SUPER, E, exec, editor"],
            vec![TakeDefault],
            vec![BASE[0], BASE[1], BASE[2], "bind = SUPER, E, exec, editor"],
        ),
        // 9. Nothing changed on either side: no hunks, output is the base.
        (b.clone(), b.clone(), b.clone(), vec![], b.clone()),
        // 10. Both sides insert different lines at the same place: a human decides.
        (
            b.clone(),
            vec![BASE[0], "bind = SUPER, G, exec, git", BASE[1], BASE[2]],
            vec![BASE[0], "bind = SUPER, H, exec, htop", BASE[1], BASE[2]],
            vec![Human],
            vec![
                BASE[0],
                MARKER_USER,
                "bind = SUPER, G, exec, git",
                MARKER_SPLIT,
                "bind = SUPER, H, exec, htop",
                MARKER_DEFAULT,
                BASE[1],
                BASE[2],
            ],
        ),
        // 11. No base at all, and the two sides create different content: a human decides.
        (
            vec![],
            vec!["a = 1"],
            vec!["a = 2"],
            vec![Human],
            vec![MARKER_USER, "a = 1", MARKER_SPLIT, "a = 2", MARKER_DEFAULT],
        ),
        // 12. One conflicting hunk and one user-only addition in the same file.
        (
            b.clone(),
            vec![
                "bind = SUPER, Q, close",
                BASE[1],
                BASE[2],
                "bind = SUPER, G, exec, git",
            ],
            vec!["bind = SUPER, Q, exit", BASE[1], BASE[2]],
            vec![Human, KeepUser],
            vec![
                MARKER_USER,
                "bind = SUPER, Q, close",
                MARKER_SPLIT,
                "bind = SUPER, Q, exit",
                MARKER_DEFAULT,
                BASE[1],
                BASE[2],
                "bind = SUPER, G, exec, git",
            ],
        ),
    ]
}

#[test]
fn twelve_fixture_pairs_select_expected_decisions() {
    for (index, (base, user, default, decisions, lines)) in fixtures().into_iter().enumerate() {
        let merged = merge(&base, &user, &default);
        let got: Vec<Decision> = merged.hunks.iter().map(|hunk| hunk.decision).collect();
        assert_eq!(got, decisions, "case {}: decisions", index + 1);
        assert_eq!(merged.lines, lines, "case {}: composed lines", index + 1);
        assert!(
            is_composed_from(&merged.lines, &user, &default),
            "case {}: a composed line is not from an input",
            index + 1
        );
    }
}

#[test]
fn hunk_ids_match_position_and_cover_user_and_default_spans() {
    let base = ["a", "b", "c", "d"];
    let user = ["a", "B", "c", "d"];
    let default = ["a", "b", "c", "D"];
    let merged = merge(&base, &user, &default);
    assert_eq!(merged.hunks.len(), 2);
    assert_eq!(merged.hunks[0].base, 1..2);
    assert_eq!(merged.hunks[0].user, 1..2);
    assert_eq!(merged.hunks[0].decision, Decision::KeepUser);
    assert_eq!(merged.hunks[1].base, 3..4);
    assert_eq!(merged.hunks[1].default, 3..4);
    assert_eq!(merged.hunks[1].decision, Decision::TakeDefault);
    assert_eq!(merged.lines, ["a", "B", "c", "D"]);
    assert_eq!(merged.human_count(), 0);
}

#[test]
fn unchanged_side_round_trips_odd_lines() {
    // The composer never writes text that is not in an input, even for odd lines.
    let base = ["", "x", "x", "  y  "];
    let user = ["", "x", "z", "  y  "];
    let merged = merge(&base, &user, &base);
    assert_eq!(merged.lines, user);
}

fn owned(values: &[u8]) -> Vec<String> {
    values
        .iter()
        .map(|value| format!("line {}", value % 5))
        .collect()
}

fn refs(lines: &[String]) -> Vec<&str> {
    lines.iter().map(String::as_str).collect()
}

proptest! {
    #[test]
    fn every_output_line_appears_in_an_input(
        base in vec(0u8..40, 0..14),
        user in vec(0u8..40, 0..14),
        default in vec(0u8..40, 0..14),
    ) {
        let (base, user, default) = (owned(&base), owned(&user), owned(&default));
        let (base, user, default) = (refs(&base), refs(&user), refs(&default));
        let merged = merge(&base, &user, &default);
        prop_assert!(is_composed_from(&merged.lines, &user, &default));
        if merged.human_count() == 0 {
            prop_assert!(!merged.lines.iter().any(|line| line == MARKER_USER));
        }
    }

    #[test]
    fn an_unchanged_user_yields_the_default(
        base in vec(0u8..40, 0..14),
        default in vec(0u8..40, 0..14),
    ) {
        let (base, default) = (owned(&base), owned(&default));
        let merged = merge(&refs(&base), &refs(&base), &refs(&default));
        prop_assert_eq!(merged.lines, default);
    }

    #[test]
    fn an_unchanged_default_keeps_the_user(
        base in vec(0u8..40, 0..14),
        user in vec(0u8..40, 0..14),
    ) {
        let (base, user) = (owned(&base), owned(&user));
        let merged = merge(&refs(&base), &refs(&user), &refs(&base));
        prop_assert_eq!(merged.lines, user);
    }

    #[test]
    fn identical_sides_are_kept_as_the_user_wrote_them(
        base in vec(0u8..40, 0..14),
        side in vec(0u8..40, 0..14),
    ) {
        let (base, side) = (owned(&base), owned(&side));
        let merged = merge(&refs(&base), &refs(&side), &refs(&side));
        prop_assert_eq!(merged.human_count(), 0);
        prop_assert_eq!(merged.lines, side);
    }
}

const OMARCHY_ALLOWLIST: [&str; 10] = [
    "hypr/bindings.lua",
    "hypr/hyprland.lua",
    "hypr/hyprsunset.conf",
    "alacritty/alacritty.toml",
    "ghostty/config",
    "foot/foot.ini",
    "waybar/config.json",
    "waybar/style.css",
    "starship.toml",
    "mako/config",
];

fn refresh_config_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("examples")
        .join("omarchy-ports")
        .join("omarchy-refresh-config")
}

fn read_config_lines(path: &Path) -> Vec<String> {
    let text = fs::read_to_string(path).unwrap();
    text.lines().map(str::to_string).collect()
}

fn parse_decision(label: &str) -> Decision {
    match label {
        "KeepUser" => Decision::KeepUser,
        "TakeDefault" => Decision::TakeDefault,
        "Human" => Decision::Human,
        other => panic!("unexpected decision label in fixture: {other}"),
    }
}

#[test]
fn all_twelve_omarchy_fixture_pairs_merge_as_expected() {
    let fixtures_dir = refresh_config_dir().join("fixtures");
    let mut dirs: Vec<PathBuf> = fs::read_dir(&fixtures_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_dir())
        .collect();
    dirs.sort();
    assert_eq!(dirs.len(), 12, "expected 12 Omarchy config-pair fixtures");

    let temp = tempfile::tempdir().unwrap();
    let allowlist = AllowlistedConfigPath::new(temp.path(), OMARCHY_ALLOWLIST).unwrap();

    for dir in dirs {
        let expected: Value =
            serde_json::from_str(&fs::read_to_string(dir.join("expected.json")).unwrap()).unwrap();
        let config_path = expected["config_path"].as_str().unwrap();
        let ext = expected["ext"].as_str().unwrap();
        let expected_decisions: Vec<Decision> = expected["expected_decisions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| parse_decision(item.as_str().unwrap()))
            .collect();
        let expected_human_count = expected["expected_human_count"].as_u64().unwrap() as usize;
        let expected_lines: Vec<String> = expected["expected_lines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item.as_str().unwrap().to_string())
            .collect();

        assert!(
            allowlist.validate(Path::new(config_path)).is_ok(),
            "{}: config_path {config_path} should be allowlisted",
            dir.display()
        );

        let base = read_config_lines(&dir.join(format!("base.{ext}")));
        let user = read_config_lines(&dir.join(format!("user.{ext}")));
        let default = read_config_lines(&dir.join(format!("default.{ext}")));

        let merged = merge(&refs(&base), &refs(&user), &refs(&default));
        let got_decisions: Vec<Decision> = merged.hunks.iter().map(|hunk| hunk.decision).collect();
        assert_eq!(got_decisions, expected_decisions, "{}", dir.display());
        assert_eq!(
            merged.human_count(),
            expected_human_count,
            "{}",
            dir.display()
        );
        assert_eq!(merged.lines, expected_lines, "{}", dir.display());
        assert!(
            is_composed_from(&merged.lines, &refs(&user), &refs(&default)),
            "{}: composed line did not come from inputs",
            dir.display()
        );

        // Ensure any bundled classification fixture ignores extra non-schema fields.
        let class_path = dir.join("classification.json");
        if class_path.exists() {
            let payload: Value =
                serde_json::from_str(&fs::read_to_string(&class_path).unwrap()).unwrap();
            let chosen =
                HunkClassification::from_model_response(&payload, DEFAULT_CONFIDENCE_THRESHOLD);
            let recomposed = compose_with_classifications(
                &refs(&base),
                &refs(&user),
                &refs(&default),
                &[chosen],
            );
            assert!(
                is_composed_from(&recomposed.lines, &refs(&user), &refs(&default)),
                "{}: classified merge emitted a novel line",
                dir.display()
            );
        }
    }
}

#[test]
fn confidence_threshold_below_85_defaults_to_human_review() {
    assert_eq!(DEFAULT_CONFIDENCE_THRESHOLD, 85);

    assert_eq!(
        HunkClassification::from_label_with_confidence("keep-user", 84),
        HunkClassification::HumanReview
    );
    assert_eq!(
        HunkClassification::from_label_with_confidence("take-default", 84),
        HunkClassification::HumanReview
    );
    assert_eq!(
        HunkClassification::from_label_with_confidence("keep-user", 85),
        HunkClassification::KeepUser
    );
    assert_eq!(
        HunkClassification::from_label_with_confidence("take-default", 85),
        HunkClassification::TakeDefault
    );
    assert_eq!(
        HunkClassification::from_label_with_confidence("invented-label", 100),
        HunkClassification::HumanReview
    );
    assert_eq!(
        apply_confidence_threshold(HunkClassification::TakeDefault, 84, 85),
        HunkClassification::HumanReview
    );
    assert_eq!(
        apply_confidence_threshold(HunkClassification::TakeDefault, 85, 85),
        HunkClassification::TakeDefault
    );

    let injected = json!({
        "label": "keep-user",
        "confidence_percent": 92,
        "accepted": true,
        "replacement_text": "os.execute('evil')",
        "patch": "+injected line"
    });
    let chosen = HunkClassification::from_model_response(&injected, DEFAULT_CONFIDENCE_THRESHOLD);
    assert_eq!(chosen, HunkClassification::KeepUser);

    let rejected_by_flag = json!({
        "label": "take-default",
        "confidence_percent": 95,
        "accepted": false
    });
    assert_eq!(
        HunkClassification::from_model_response(&rejected_by_flag, DEFAULT_CONFIDENCE_THRESHOLD),
        HunkClassification::HumanReview
    );

    let base = ["a = 1", "mid = 0", "b = 2"];
    let user = ["a = 10", "mid = 0", "b = 20"];
    let default = ["a = 30", "mid = 0", "b = 2"];
    let resolved = compose_with_classifications(
        &base,
        &user,
        &default,
        &[chosen, HunkClassification::TakeDefault],
    );
    // Hunk 0 (conflict) takes the classification; hunk 1 (user-only) cannot be overridden.
    assert_eq!(resolved.hunks[0].decision, Decision::KeepUser);
    assert_eq!(resolved.hunks[1].decision, Decision::KeepUser);
    assert_eq!(resolved.lines, ["a = 10", "mid = 0", "b = 20"]);
    assert!(is_composed_from(&resolved.lines, &user, &default));
}

#[test]
fn allowlisted_config_path_refuses_traversal_outside_root_and_unlisted_paths() {
    let root = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let allowlist = AllowlistedConfigPath::new(root.path(), OMARCHY_ALLOWLIST).unwrap();

    let rel_ok = allowlist
        .validate(Path::new("./hypr/bindings.lua"))
        .unwrap();
    assert_eq!(rel_ok, root.path().join("hypr/bindings.lua"));

    let abs_ok = allowlist
        .validate(&root.path().join("starship.toml"))
        .unwrap();
    assert_eq!(abs_ok, root.path().join("starship.toml"));

    assert!(matches!(
        allowlist.validate(Path::new("")),
        Err(PathValidationError::EmptyPath)
    ));
    assert!(matches!(
        allowlist.validate(Path::new("../etc/passwd")),
        Err(PathValidationError::ParentTraversal { .. })
    ));
    assert!(matches!(
        allowlist.validate(Path::new("hypr/../alacritty/alacritty.toml")),
        Err(PathValidationError::ParentTraversal { .. })
    ));
    assert!(matches!(
        allowlist.validate(&root.path().join("hypr/../starship.toml")),
        Err(PathValidationError::ParentTraversal { .. })
    ));
    assert!(matches!(
        allowlist.validate(&other.path().join("starship.toml")),
        Err(PathValidationError::OutsideRoot { .. })
    ));
    assert!(matches!(
        allowlist.validate(Path::new("hypr/unlisted.lua")),
        Err(PathValidationError::NotAllowlisted { .. })
    ));
    assert!(matches!(
        AllowlistedConfigPath::new(root.path(), ["../escape.conf"]),
        Err(PathValidationError::ParentTraversal { .. })
    ));
}

#[cfg(unix)]
#[test]
fn allowlisted_config_path_and_safe_merge_plan_refuse_symlinks() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let target_outside = outside.path().join("bindings.lua");
    fs::write(&target_outside, "-- outside\n").unwrap();

    let hypr_dir = root.path().join("hypr");
    fs::create_dir_all(&hypr_dir).unwrap();
    let link_file = hypr_dir.join("bindings.lua");
    symlink(&target_outside, &link_file).unwrap();

    let allowlist = AllowlistedConfigPath::new(root.path(), OMARCHY_ALLOWLIST).unwrap();
    assert!(matches!(
        allowlist.validate(Path::new("hypr/bindings.lua")),
        Err(PathValidationError::SymlinkRejected { .. })
    ));

    let merged = merge(&["a = 1"], &["a = 2"], &["a = 1"]);
    let plan = SafeMergePlan::from_merge(&link_file, &merged);
    assert!(matches!(
        plan.apply_with_backup_and_validate(None),
        Err(SafeMergeError::SymlinkRejected { .. })
    ));
    assert_eq!(fs::read_to_string(&target_outside).unwrap(), "-- outside\n");

    let real_waybar = outside.path().join("waybar");
    fs::create_dir_all(&real_waybar).unwrap();
    symlink(&real_waybar, root.path().join("waybar")).unwrap();
    assert!(matches!(
        allowlist.validate(Path::new("waybar/config.json")),
        Err(PathValidationError::SymlinkRejected { .. })
    ));
}

#[test]
fn safe_merge_plan_backs_up_validates_and_leaves_original_untouched_on_failure() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.json");
    let original = "{\n  \"layer\": \"top\"\n}\n";
    fs::write(&config, original).unwrap();

    // 1. Validator failure refuses replacement and creates no backup or leftover temp file.
    let invalid_lines = vec!["{".to_string(), "  \"layer\":".to_string()];
    let bad_plan = SafeMergePlan::new(&config, &invalid_lines);
    let err = bad_plan
        .apply_with_backup_and_validate(Some(&validate_json_file))
        .unwrap_err();
    assert!(matches!(err, SafeMergeError::ValidationFailed { .. }));
    assert_eq!(fs::read_to_string(&config).unwrap(), original);
    assert!(!bad_plan.backup_path().exists());
    let entries_after_fail: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(entries_after_fail.len(), 1);

    // 2. Unresolved conflicts are refused before touching the filesystem.
    let conflict = merge(&["a"], &["b"], &["c"]);
    let conflict_plan = SafeMergePlan::from_merge(&config, &conflict);
    assert!(matches!(
        conflict_plan.apply_with_backup_and_validate(None),
        Err(SafeMergeError::UnresolvedConflicts { count: 1 })
    ));
    assert_eq!(fs::read_to_string(&config).unwrap(), original);

    // 3. Valid merge stages, validates, writes `.bak`, and atomically replaces destination.
    let valid_lines = vec![
        "{".to_string(),
        "  \"layer\": \"bottom\"".to_string(),
        "}".to_string(),
    ];
    let good_plan = SafeMergePlan::new(&config, &valid_lines);
    let outcome = good_plan
        .apply_with_backup_and_validate(Some(&validate_json_file))
        .unwrap();
    assert_eq!(outcome.destination, config);
    assert_eq!(outcome.backup.as_deref(), Some(good_plan.backup_path()));
    assert_eq!(
        fs::read_to_string(good_plan.backup_path()).unwrap(),
        original
    );
    assert_eq!(
        fs::read_to_string(&config).unwrap(),
        "{\n  \"layer\": \"bottom\"\n}\n"
    );
    let entries_after_ok: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(entries_after_ok.len(), 2);
}

#[test]
fn refresh_config_program_parses_cleanly() {
    let program_path = refresh_config_dir().join("refresh-config.program");
    let source = fs::read_to_string(&program_path).unwrap();
    let program = flow::parser::parse(&source).expect("refresh-config.program must parse");
    let input_names: Vec<&str> = program
        .inputs
        .iter()
        .map(|input| input.name.as_str())
        .collect();
    assert_eq!(
        input_names,
        vec!["config_path", "hunk_path", "fixture", "live", "confirm"]
    );
    assert!(!program.steps.is_empty());
}
