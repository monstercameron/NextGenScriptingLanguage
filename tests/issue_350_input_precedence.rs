//! Issue #350: option/flag + environment + default precedence chains, `--no-NAME`
//! negation, repeatable `--input` on list inputs, secret redaction, capability
//! policy enforcement, and generated `--help` / `explain` / `inspect` output.
use flow::ast::{is_sensitive, Value};
use flow::capabilities::{authorize_environment_inputs, CapabilityPolicy};
use flow::manifest::Registry;
use std::collections::{BTreeMap, BTreeSet};

fn parse_program(source: &str) -> flow::ast::Program {
    flow::parser::parse(source).unwrap()
}

fn strings(items: &Value) -> Vec<String> {
    let Value::List(items) = items else {
        panic!("expected list, got {items:?}");
    };
    items
        .iter()
        .map(|item| match item {
            Value::String(text) => text.clone(),
            other => panic!("expected string, got {other:?}"),
        })
        .collect()
}

#[test]
fn option_environment_default_precedence_table() {
    let env_name = "EXECUTE_ISSUE_350_OPT_PREC_TOKEN";
    let source = format!(
        "accept token as text from option \"--token\" alias \"-t\" or environment \"{env_name}\" with default \"dev\"\n\
         run \"printf\" with arguments [\"%s\\n\", token]\n"
    );
    let program = parse_program(&source);

    // 1. Default only (no --input, no --token, env unset).
    std::env::remove_var(env_name);
    let cli = flow::inputs::parse_cli_arguments(&program.inputs, &BTreeMap::new(), &[]).unwrap();
    let resolved = flow::inputs::resolve(&program.inputs, &cli, false).unwrap();
    assert_eq!(resolved["token"], Value::String("dev".into()));

    // 2. Environment overrides default.
    std::env::set_var(env_name, "from-env");
    let cli = flow::inputs::parse_cli_arguments(&program.inputs, &BTreeMap::new(), &[]).unwrap();
    let resolved = flow::inputs::resolve(&program.inputs, &cli, false).unwrap();
    assert_eq!(resolved["token"], Value::String("from-env".into()));

    // 3. Empty environment variable counts as set and overrides default.
    std::env::set_var(env_name, "");
    let cli = flow::inputs::parse_cli_arguments(&program.inputs, &BTreeMap::new(), &[]).unwrap();
    let resolved = flow::inputs::resolve(&program.inputs, &cli, false).unwrap();
    assert_eq!(resolved["token"], Value::String("".into()));

    // 4. CLI option (long and alias) overrides environment and default.
    std::env::set_var(env_name, "from-env");
    let cli = flow::inputs::parse_cli_arguments(
        &program.inputs,
        &BTreeMap::new(),
        &["--token".into(), "from-cli".into()],
    )
    .unwrap();
    let resolved = flow::inputs::resolve(&program.inputs, &cli, false).unwrap();
    assert_eq!(resolved["token"], Value::String("from-cli".into()));

    let cli = flow::inputs::parse_cli_arguments(
        &program.inputs,
        &BTreeMap::new(),
        &["-t".into(), "from-alias".into()],
    )
    .unwrap();
    let resolved = flow::inputs::resolve(&program.inputs, &cli, false).unwrap();
    assert_eq!(resolved["token"], Value::String("from-alias".into()));

    // 5. Explicit --input overrides CLI option, environment, and default.
    let supplied = BTreeMap::from([("token".to_owned(), "from-input".to_owned())]);
    let cli = flow::inputs::parse_cli_arguments(
        &program.inputs,
        &supplied,
        &["--token".into(), "from-cli".into()],
    )
    .unwrap();
    let resolved = flow::inputs::resolve(&program.inputs, &cli, false).unwrap();
    assert_eq!(resolved["token"], Value::String("from-input".into()));

    std::env::remove_var(env_name);
}

#[test]
fn flag_environment_default_precedence_table() {
    let env_name = "EXECUTE_ISSUE_350_FLAG_PREC_COLOR";
    let source = format!(
        "accept color as boolean from flag \"--color\" alias \"-c\" or public environment \"{env_name}\" with default true\n\
         run \"printf\" with arguments [\"done\\n\"]\n"
    );
    let program = parse_program(&source);
    assert!(!is_sensitive(&program.inputs[0]));

    // 1. Default true when env unset and flag omitted.
    std::env::remove_var(env_name);
    let cli = flow::inputs::parse_cli_arguments(&program.inputs, &BTreeMap::new(), &[]).unwrap();
    let resolved = flow::inputs::resolve(&program.inputs, &cli, false).unwrap();
    assert_eq!(resolved["color"], Value::Bool(true));

    // 2. Environment "false" overrides default true.
    std::env::set_var(env_name, "false");
    let cli = flow::inputs::parse_cli_arguments(&program.inputs, &BTreeMap::new(), &[]).unwrap();
    let resolved = flow::inputs::resolve(&program.inputs, &cli, false).unwrap();
    assert_eq!(resolved["color"], Value::Bool(false));

    // 3. CLI --color overrides env "false".
    let cli =
        flow::inputs::parse_cli_arguments(&program.inputs, &BTreeMap::new(), &["--color".into()])
            .unwrap();
    let resolved = flow::inputs::resolve(&program.inputs, &cli, false).unwrap();
    assert_eq!(resolved["color"], Value::Bool(true));

    // 4. CLI --no-color overrides env "true".
    std::env::set_var(env_name, "true");
    let cli = flow::inputs::parse_cli_arguments(
        &program.inputs,
        &BTreeMap::new(),
        &["--no-color".into()],
    )
    .unwrap();
    let resolved = flow::inputs::resolve(&program.inputs, &cli, false).unwrap();
    assert_eq!(resolved["color"], Value::Bool(false));

    // 5. Explicit --input overrides --no-color and env.
    let supplied = BTreeMap::from([("color".to_owned(), "true".to_owned())]);
    let cli = flow::inputs::parse_cli_arguments(&program.inputs, &supplied, &["--no-color".into()])
        .unwrap();
    let resolved = flow::inputs::resolve(&program.inputs, &cli, false).unwrap();
    assert_eq!(resolved["color"], Value::Bool(true));

    std::env::remove_var(env_name);
}

#[test]
fn flag_with_env_and_no_default_reads_env_then_falls_back_to_false() {
    let env_name = "EXECUTE_ISSUE_350_FLAG_NO_DEFAULT";
    let source = format!(
        "accept debug as boolean from flag \"--debug\" or public environment \"{env_name}\"\n\
         run \"printf\" with arguments [\"done\\n\"]\n"
    );
    let program = parse_program(&source);

    std::env::set_var(env_name, "true");
    let cli = flow::inputs::parse_cli_arguments(&program.inputs, &BTreeMap::new(), &[]).unwrap();
    assert!(
        !cli.contains_key("debug"),
        "absent flag with fallback env must defer to resolve()"
    );
    let resolved = flow::inputs::resolve(&program.inputs, &cli, false).unwrap();
    assert_eq!(resolved["debug"], Value::Bool(true));

    std::env::remove_var(env_name);
    let cli = flow::inputs::parse_cli_arguments(&program.inputs, &BTreeMap::new(), &[]).unwrap();
    let resolved = flow::inputs::resolve(&program.inputs, &cli, false).unwrap();
    assert_eq!(resolved["debug"], Value::Bool(false));
}

#[test]
fn secret_redaction_applies_to_option_with_private_env_fallback() {
    let secret_source = "accept token as text from option \"--token\" or environment \"EXECUTE_ISSUE_350_SECRET\"\n\
                         run \"printf\" with arguments [\"done\\n\"]\n";
    let secret_program = parse_program(secret_source);
    assert!(is_sensitive(&secret_program.inputs[0]));

    // Even when supplied via --token / --input, inspect withholds the value.
    let supplied = BTreeMap::from([("token".to_owned(), Value::String("s3cr3t".into()))]);
    let described = flow::inputs::describe(&secret_program.inputs, &supplied).unwrap();
    let entry = &described["inputs"][0];
    assert_eq!(entry["value_withheld"], true);
    assert!(entry.get("value").is_none());
    assert_eq!(entry["source"]["kind"], "option");
    assert_eq!(entry["source"]["env"], "EXECUTE_ISSUE_350_SECRET");

    let public_source = "accept host as text from option \"--host\" or public environment \"EXECUTE_ISSUE_350_HOST\"\n\
                         run \"printf\" with arguments [\"done\\n\"]\n";
    let public_program = parse_program(public_source);
    assert!(!is_sensitive(&public_program.inputs[0]));
    let described = flow::inputs::describe(
        &public_program.inputs,
        &BTreeMap::from([("host".to_owned(), Value::String("localhost".into()))]),
    )
    .unwrap();
    assert_eq!(described["inputs"][0]["value"], "localhost");
    assert_eq!(described["inputs"][0]["source"]["public"], true);
}

#[test]
fn capability_policy_checks_fallback_environment_variable() {
    let source =
        "accept token as text from option \"--token\" or environment \"ISSUE_350_POLICY_TOKEN\"\n\
                  run \"printf\" with arguments [\"done\\n\"]\n";
    let program = parse_program(source);

    let denied_registry = Registry::default();
    denied_registry.set_host_state(Some(CapabilityPolicy {
        host: None,
        version: 1,
        applets: BTreeMap::new(),
        host_environment: BTreeSet::new(),
        deny_privileged: false,
        allow_wrappers: BTreeSet::new(),
    }));
    let err = authorize_environment_inputs(&program.inputs, &denied_registry).unwrap_err();
    assert!(err.to_string().contains("ISSUE_350_POLICY_TOKEN"), "{err}");

    let allowed_registry = Registry::default();
    allowed_registry.set_host_state(Some(CapabilityPolicy {
        host: None,
        version: 1,
        applets: BTreeMap::new(),
        host_environment: BTreeSet::from(["ISSUE_350_POLICY_TOKEN".to_owned()]),
        deny_privileged: false,
        allow_wrappers: BTreeSet::new(),
    }));
    authorize_environment_inputs(&program.inputs, &allowed_registry).unwrap();
}

#[test]
fn boolean_flag_negation_supports_default_true_and_last_flag_wins() {
    let source = "accept color as boolean from flag \"--color\" alias \"-c\" with default true\n\
                  run \"printf\" with arguments [\"done\\n\"]\n";
    let program = parse_program(source);

    let values = flow::inputs::parse_cli_arguments(
        &program.inputs,
        &BTreeMap::new(),
        &["--no-color".into()],
    )
    .unwrap();
    assert_eq!(values["color"], Value::Bool(false));

    let values = flow::inputs::parse_cli_arguments(
        &program.inputs,
        &BTreeMap::new(),
        &["--color".into(), "--no-color".into()],
    )
    .unwrap();
    assert_eq!(values["color"], Value::Bool(false));

    let values = flow::inputs::parse_cli_arguments(
        &program.inputs,
        &BTreeMap::new(),
        &["--no-color".into(), "--color".into()],
    )
    .unwrap();
    assert_eq!(values["color"], Value::Bool(true));

    let values = flow::inputs::parse_cli_arguments(
        &program.inputs,
        &BTreeMap::new(),
        &["-c".into(), "--no-color".into()],
    )
    .unwrap();
    assert_eq!(values["color"], Value::Bool(false));

    let values = flow::inputs::parse_cli_arguments(
        &program.inputs,
        &BTreeMap::new(),
        &["--no-color".into(), "-c".into()],
    )
    .unwrap();
    assert_eq!(values["color"], Value::Bool(true));

    // Duplicate same polarity is still refused.
    let err = flow::inputs::parse_cli_arguments(
        &program.inputs,
        &BTreeMap::new(),
        &["--no-color".into(), "--no-color".into()],
    )
    .unwrap_err();
    assert!(err.to_string().contains("given more than once"), "{err}");

    // Negated flag takes no value.
    let err = flow::inputs::parse_cli_arguments(
        &program.inputs,
        &BTreeMap::new(),
        &["--no-color=true".into()],
    )
    .unwrap_err();
    assert!(err.to_string().contains("takes no value"), "{err}");
}

#[test]
fn negation_rejects_options_explicit_collisions_and_double_negation() {
    let opt = parse_program(
        "accept port as integer from option \"--port\"\nrun \"printf\" with arguments [\"done\\n\"]\n",
    );
    let err =
        flow::inputs::parse_cli_arguments(&opt.inputs, &BTreeMap::new(), &["--no-port".into()])
            .unwrap_err();
    assert!(err.to_string().contains("cannot negate option"), "{err}");

    let err = flow::parser::parse(
        "accept color as boolean from flag \"--color\" with default true\n\
         accept no_color as boolean from flag \"--no-color\"\n\
         run \"printf\" with arguments [\"done\\n\"]\n",
    )
    .unwrap_err();
    assert!(err.to_string().contains("conflicts with explicit"), "{err}");

    let already_negated = parse_program(
        "accept no_cache as boolean from flag \"--no-cache\"\n\
         run \"printf\" with arguments [\"done\\n\"]\n",
    );
    let err = flow::inputs::parse_cli_arguments(
        &already_negated.inputs,
        &BTreeMap::new(),
        &["--no-no-cache".into()],
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("unknown flag \"--no-no-cache\""),
        "{err}"
    );
}

#[test]
fn inner_double_dash_stops_flag_and_cluster_parsing() {
    let source = "accept verbose as boolean from flag \"--verbose\" alias \"-v\"\n\
                  accept rest as list of text from arguments\n\
                  run \"printf\" with arguments [\"done\\n\"]\n";
    let program = parse_program(source);
    let values = flow::inputs::parse_cli_arguments(
        &program.inputs,
        &BTreeMap::new(),
        &[
            "--verbose".into(),
            "--".into(),
            "--no-verbose".into(),
            "-vx".into(),
        ],
    )
    .unwrap();
    assert_eq!(values["verbose"], Value::Bool(true));
    assert_eq!(strings(&values["rest"]), vec!["--no-verbose", "-vx"]);
}

#[test]
fn help_and_explain_surface_env_fallback_and_negation() {
    let source = "accept token as text from option \"--token\" alias \"-t\" or environment \"API_TOKEN\" described as \"Auth token\"\n\
                  accept color as boolean from flag \"--color\" alias \"-c\" with default true described as \"Use ANSI color\"\n\
                  run \"printf\" with arguments [\"done\\n\"]\n";
    let program = parse_program(source);

    let help_text = flow::agent::help::render_program_help(&program, "tool.program");
    assert!(help_text.contains("[env: API_TOKEN]"), "{help_text}");
    assert!(help_text.contains("--no-color"), "{help_text}");

    let help_json = flow::agent::help::describe(&program, "tool.program");
    assert_eq!(help_json["inputs"][0]["env"], "API_TOKEN");
    assert!(help_json["inputs"][1]["spelling"]
        .as_str()
        .unwrap()
        .contains("--no-color"));

    let explain =
        flow::agent::explain::explain_json(&program, &Registry::default(), "tool.program").unwrap();
    let flags = explain["flags"].as_array().unwrap();
    assert_eq!(flags[0]["env"], "API_TOKEN");
    assert_eq!(flags[1]["negated"], "--no-color");
}

#[test]
fn repeatable_input_pairs_collect_lists_and_keep_single_json_syntax() {
    let source = "accept items as list of text\n\
                  accept nums as list of integer\n\
                  accept meta as list of json\n\
                  accept name as text\n\
                  run \"printf\" with arguments [\"done\\n\"]\n";
    let program = parse_program(source);

    let pairs = vec![
        ("items".to_owned(), "a,b".to_owned()),
        ("items".to_owned(), "c".to_owned()),
        ("nums".to_owned(), "10".to_owned()),
        ("nums".to_owned(), "20".to_owned()),
        ("meta".to_owned(), "{\"k\":1}".to_owned()),
        ("meta".to_owned(), "2".to_owned()),
        ("name".to_owned(), "ok".to_owned()),
    ];
    let values = flow::inputs::parse_cli_pairs(&program.inputs, &pairs).unwrap();
    assert_eq!(strings(&values["items"]), vec!["a,b", "c"]);
    assert_eq!(
        values["nums"],
        Value::List(vec![Value::Integer(10), Value::Integer(20)])
    );
    assert_eq!(
        values["meta"],
        Value::List(vec![
            Value::Record(BTreeMap::from([("k".into(), Value::Integer(1))])),
            Value::Integer(2)
        ])
    );
    assert_eq!(values["name"], Value::String("ok".into()));

    // Single occurrence still parses JSON list syntax.
    let single = vec![("items".to_owned(), "[\"x\",\"y\"]".to_owned())];
    let values = flow::inputs::parse_cli_pairs(&program.inputs, &single).unwrap();
    assert_eq!(strings(&values["items"]), vec!["x", "y"]);

    // Duplicate --input for a scalar input is still refused.
    let dup = vec![
        ("name".to_owned(), "one".to_owned()),
        ("name".to_owned(), "two".to_owned()),
    ];
    let err = flow::inputs::parse_cli_pairs(&program.inputs, &dup).unwrap_err();
    assert!(err.to_string().contains("duplicate program input"), "{err}");

    // parse_cli_arguments_pairs lets repeated --input override a repeatable list option.
    let opt_program = parse_program(
        "accept excludes as list of text from option \"--except\"\nrun \"printf\" with arguments [\"done\\n\"]\n",
    );
    let pairs = vec![
        ("excludes".to_owned(), "i1".to_owned()),
        ("excludes".to_owned(), "i2".to_owned()),
    ];
    let values = flow::inputs::parse_cli_arguments_pairs(
        &opt_program.inputs,
        &pairs,
        &["--except".into(), "cli".into()],
    )
    .unwrap();
    assert_eq!(strings(&values["excludes"]), vec!["i1", "i2"]);
}

#[test]
fn invalid_fallback_env_clauses_are_rejected() {
    let parse_cases = [
        "accept x as text from option \"--x\" or\n",
        "accept x as text from option \"--x\" or argument 1\n",
        "accept x as text from option \"--x\" or environment 123\n",
        "accept x as text from flag \"--x\" or environment\n",
    ];
    for source in parse_cases {
        assert!(
            flow::parser::parse(source).is_err(),
            "expected error: {source}"
        );
    }

    let err = flow::parser::parse(
        "accept x as text from option \"--x\" or environment \"1BAD\"\nrun \"printf\" with arguments [\"done\\n\"]\n",
    )
    .unwrap_err();
    assert!(err.to_string().contains("ASCII identifier"), "{err}");
}
