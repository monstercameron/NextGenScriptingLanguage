//! Issue #404: shell-quoted export lines for environment-producing programs.

use flow::env_export::{
    bash_export_line, bash_export_lines, dotenv_export_line, export_changes, export_lines,
    fish_export_line, fish_single_quote, fish_unset_line, format_export_line, format_unset_line,
    posix_unset_line, sh_single_quote, systemd_env_file_line, systemd_export_line,
    systemd_unset_line, EnvChange, ExportError, ExportFormat,
};

#[test]
fn values_with_spaces_quotes_and_newlines_are_single_quoted() {
    assert_eq!(sh_single_quote("two words"), "'two words'");
    assert_eq!(sh_single_quote("it's"), "'it'\\''s'");
    assert_eq!(sh_single_quote("say \"hi\""), "'say \"hi\"'");
    assert_eq!(sh_single_quote("first\nsecond"), "'first\nsecond'");
}

#[test]
fn shell_syntax_in_values_is_literal() {
    assert_eq!(sh_single_quote("$(rm -rf x); `id`"), "'$(rm -rf x); `id`'");
}

#[test]
fn bash_export_line_writes_one_assignment() {
    let line = bash_export_line("LANG", "C.UTF-8").unwrap();
    assert_eq!(line, "export LANG='C.UTF-8'");
}

#[test]
fn bash_export_line_rejects_bad_names() {
    for name in ["", "1X", "A B", "A=B", "X;rm"] {
        assert_eq!(
            bash_export_line(name, "v"),
            Err(ExportError::InvalidName(name.to_string())),
            "name {name:?} should be refused"
        );
    }
}

#[test]
fn bash_export_lines_quotes_every_value_and_ends_each_line() {
    let out = bash_export_lines([("A", "x y"), ("B", "q\"'\nz")]).unwrap();
    assert_eq!(out, "export A='x y'\nexport B='q\"'\\''\nz'\n");
}

#[test]
fn bash_export_lines_fails_on_first_bad_name() {
    assert!(bash_export_lines([("OK", "1"), ("bad name", "2")]).is_err());
}

#[test]
fn export_format_parses_and_formats_names() {
    for (name, expected) in [
        ("sh", ExportFormat::Sh),
        ("bash", ExportFormat::Bash),
        ("zsh", ExportFormat::Zsh),
        ("fish", ExportFormat::Fish),
        ("systemd", ExportFormat::Systemd),
        ("systemd-env-file", ExportFormat::SystemdEnvFile),
        ("dotenv", ExportFormat::Dotenv),
        ("json", ExportFormat::Json),
    ] {
        assert_eq!(ExportFormat::parse(name), Ok(expected));
        assert_eq!(name.parse::<ExportFormat>(), Ok(expected));
        assert_eq!(expected.as_str(), name);
        assert_eq!(expected.to_string(), name);
    }
    assert_eq!(
        ExportFormat::parse("powershell"),
        Err(ExportError::UnknownFormat("powershell".to_string()))
    );
}

#[test]
fn sh_bash_and_zsh_share_safe_posix_quoting_and_unset() {
    let payload = "it's \"q\" $(id) `uname` \\path\nnext";
    let expected_set = "export NOTE='it'\\''s \"q\" $(id) `uname` \\path\nnext'\n";
    let expected_unset = "unset OLD_VAR\n";
    for fmt in [ExportFormat::Sh, ExportFormat::Bash, ExportFormat::Zsh] {
        let out = export_changes(
            fmt,
            [
                EnvChange::Set {
                    name: "NOTE",
                    value: payload,
                },
                EnvChange::Unset { name: "OLD_VAR" },
            ],
        )
        .unwrap();
        assert_eq!(out, format!("{expected_set}{expected_unset}"), "{fmt}");
    }
    assert_eq!(posix_unset_line("OLD_VAR").unwrap(), "unset OLD_VAR");
}

#[test]
fn fish_escapes_backslashes_and_single_quotes_to_prevent_breakout() {
    // Trailing backslash must not escape the closing quote in fish.
    assert_eq!(fish_single_quote("dir\\"), "'dir\\\\'");
    assert_eq!(fish_single_quote("it's"), "'it\\'s'");
    assert_eq!(
        fish_export_line("PAYLOAD", "'; rm -rf /; \\'$(id)\nline2").unwrap(),
        "set -gx PAYLOAD '\\'; rm -rf /; \\\\\\'$(id)\nline2'"
    );
    assert_eq!(fish_unset_line("OLD_VAR").unwrap(), "set -e OLD_VAR");

    let out = export_changes(
        ExportFormat::Fish,
        [
            EnvChange::Set {
                name: "LANG",
                value: "C.UTF-8",
            },
            EnvChange::Unset { name: "LC_ALL" },
        ],
    )
    .unwrap();
    assert_eq!(out, "set -gx LANG 'C.UTF-8'\nset -e LC_ALL\n");
}

#[test]
fn systemd_unit_format_escapes_specifiers_quotes_and_newlines() {
    // Newline must not inject a sibling unit directive like ExecStart=.
    let line = systemd_export_line("NOTE", "a%h%u \"q\" \\\nExecStart=/bin/sh\r\t\x1b").unwrap();
    assert_eq!(
        line,
        "Environment=\"NOTE=a%%h%%u \\\"q\\\" \\\\\\nExecStart=/bin/sh\\r\\t\\x1b\""
    );
    assert_eq!(
        systemd_unset_line("OLD_VAR").unwrap(),
        "UnsetEnvironment=OLD_VAR"
    );

    let out = export_changes(
        ExportFormat::Systemd,
        [
            EnvChange::Set {
                name: "LANG",
                value: "C.UTF-8",
            },
            EnvChange::Unset { name: "OLD_VAR" },
        ],
    )
    .unwrap();
    assert_eq!(
        out,
        "Environment=\"LANG=C.UTF-8\"\nUnsetEnvironment=OLD_VAR\n"
    );
}

#[test]
fn systemd_env_file_keeps_percent_literal_and_refuses_unset() {
    let line = systemd_env_file_line("NOTE", "%h \"q\" \\\nNEXT=1").unwrap();
    assert_eq!(line, "NOTE=\"%h \\\"q\\\" \\\\\\nNEXT=1\"");
    assert_eq!(
        format_unset_line(ExportFormat::SystemdEnvFile, "OLD_VAR"),
        Err(ExportError::UnsupportedUnset {
            format: ExportFormat::SystemdEnvFile,
            name: "OLD_VAR".to_string(),
        })
    );
}

#[test]
fn dotenv_formats_unquoted_safe_values_escapes_injection_and_refuses_unset() {
    assert_eq!(
        dotenv_export_line("LANG", "C.UTF-8").unwrap(),
        "LANG=C.UTF-8"
    );
    assert_eq!(
        dotenv_export_line("PATH", "/usr/local/bin:/usr/bin").unwrap(),
        "PATH=/usr/local/bin:/usr/bin"
    );
    assert_eq!(dotenv_export_line("EMPTY", "").unwrap(), "EMPTY=\"\"");
    assert_eq!(
        dotenv_export_line("HASH", "a # comment").unwrap(),
        "HASH=\"a # comment\""
    );
    assert_eq!(
        dotenv_export_line("INJECT", "$(id) `uname` \"q\" \\\nEVIL=1\r\t\x07").unwrap(),
        "INJECT=\"\\$(id) \\`uname\\` \\\"q\\\" \\\\\\nEVIL=1\\r\\t\\x07\""
    );
    assert_eq!(
        format_unset_line(ExportFormat::Dotenv, "OLD_VAR"),
        Err(ExportError::UnsupportedUnset {
            format: ExportFormat::Dotenv,
            name: "OLD_VAR".to_string(),
        })
    );
}

#[test]
fn json_format_emits_object_with_null_for_unset() {
    let out = export_changes(
        ExportFormat::Json,
        [
            EnvChange::Set {
                name: "LANG",
                value: "C.UTF-8",
            },
            EnvChange::Set {
                name: "NOTE",
                value: "it's \"q\"\nnext",
            },
            EnvChange::Set {
                name: "TEMP",
                value: "old",
            },
            EnvChange::Unset { name: "TEMP" },
        ],
    )
    .unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        parsed,
        serde_json::json!({
            "LANG": "C.UTF-8",
            "NOTE": "it's \"q\"\nnext",
            "TEMP": null,
        })
    );
    assert!(out.ends_with('\n'));
}

#[test]
fn all_formats_reject_invalid_names_and_nul_bytes() {
    let all_formats = [
        ExportFormat::Sh,
        ExportFormat::Bash,
        ExportFormat::Zsh,
        ExportFormat::Fish,
        ExportFormat::Systemd,
        ExportFormat::SystemdEnvFile,
        ExportFormat::Dotenv,
        ExportFormat::Json,
    ];
    for fmt in all_formats {
        for bad_name in ["", "1X", "A B", "A=B", "X;id", "-f", "A\nB", "É"] {
            assert_eq!(
                format_export_line(fmt, bad_name, "v"),
                Err(ExportError::InvalidName(bad_name.to_string())),
                "set should reject {bad_name:?} for {fmt}"
            );
            assert_eq!(
                format_unset_line(fmt, bad_name),
                Err(ExportError::InvalidName(bad_name.to_string())),
                "unset should reject {bad_name:?} for {fmt}"
            );
        }
        assert!(
            matches!(
                format_export_line(fmt, "GOOD", "before\0after"),
                Err(ExportError::InvalidValue { .. })
            ),
            "value with NUL should be rejected for {fmt}"
        );
    }
}

#[test]
fn locale_fallback_exports_all_omarchy_locale_vars() {
    let locale_vars = [
        ("LANG", "C.UTF-8"),
        ("LANGUAGE", "en_US:en"),
        ("LC_CTYPE", "C.UTF-8"),
        ("LC_NUMERIC", "C.UTF-8"),
        ("LC_TIME", "C.UTF-8"),
        ("LC_COLLATE", "C.UTF-8"),
        ("LC_MONETARY", "C.UTF-8"),
        ("LC_MESSAGES", "C.UTF-8"),
        ("LC_PAPER", "C.UTF-8"),
        ("LC_NAME", "C.UTF-8"),
        ("LC_ADDRESS", "C.UTF-8"),
        ("LC_TELEPHONE", "C.UTF-8"),
        ("LC_MEASUREMENT", "C.UTF-8"),
        ("LC_IDENTIFICATION", "C.UTF-8"),
    ];

    assert_eq!(
        export_lines(ExportFormat::Bash, locale_vars)
            .unwrap()
            .lines()
            .count(),
        14
    );
    assert!(export_lines(ExportFormat::Zsh, locale_vars)
        .unwrap()
        .contains("export LANG='C.UTF-8'\n"));
    assert!(export_lines(ExportFormat::Fish, locale_vars)
        .unwrap()
        .contains("set -gx LANG 'C.UTF-8'\n"));
    assert!(export_lines(ExportFormat::Systemd, locale_vars)
        .unwrap()
        .contains("Environment=\"LANG=C.UTF-8\"\n"));
    assert!(export_lines(ExportFormat::Dotenv, locale_vars)
        .unwrap()
        .contains("LANG=C.UTF-8\n"));
}
