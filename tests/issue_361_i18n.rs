use flow::applets;
use flow::ast::{Connection, StepKind, Value as AstValue};
use flow::contracts::{effect_category, AppletBackend};
use flow::i18n::{
    catalog_cache_stats, clear_catalog_cache, find_missing_keys, format_number,
    format_number_with_options, load_catalog_cached, message, parse_catalog, parse_mo_catalog,
    validate_catalog_coverage, CatalogCache, I18nError, NumberFormatOptions, NumberStyle,
    PluralRule, MAX_FORMAT_DECIMALS, MO_MAGIC_BE, MO_MAGIC_LE,
};
use flow::manifest::Registry;
use flow::parser::parse;
use serde_json::{json, Map, Value as JsonValue};
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::thread;
use std::time::Duration;
use tempfile::tempdir;

fn run_applet(
    operation: &str,
    args: JsonValue,
    cwd: &Path,
) -> Result<JsonValue, applets::AppletError> {
    let map = args
        .as_object()
        .cloned()
        .expect("applet args must be a JSON object");
    applets::execute_in_cwd(operation, &map, b"", cwd)
}

fn ast_to_json(value: &AstValue) -> JsonValue {
    match value {
        AstValue::String(text) => JsonValue::String(text.clone()),
        AstValue::Integer(int) => JsonValue::Number((*int).into()),
        AstValue::Number(num) => JsonValue::Number(num.clone()),
        AstValue::Bool(flag) => JsonValue::Bool(*flag),
        AstValue::List(items) => JsonValue::Array(items.iter().map(ast_to_json).collect()),
        AstValue::Record(fields) => JsonValue::Object(
            fields
                .iter()
                .map(|(k, v)| (k.clone(), ast_to_json(v)))
                .collect(),
        ),
        AstValue::Null => JsonValue::Null,
        other => panic!("unexpected AST value in manifest example: {other:?}"),
    }
}

/// Builds a minimal valid GNU `.mo` binary catalog in either little-endian or big-endian order.
fn build_mo(entries: &[(&str, &str)], big_endian: bool) -> Vec<u8> {
    let write_u32 = |buf: &mut Vec<u8>, value: u32| {
        if big_endian {
            buf.extend_from_slice(&value.to_be_bytes());
        } else {
            buf.extend_from_slice(&value.to_le_bytes());
        }
    };

    let count = entries.len();
    let header_len = 28usize;
    let orig_table_offset = header_len;
    let trans_table_offset = orig_table_offset + count * 8;
    let mut data_offset = trans_table_offset + count * 8;

    let mut orig_meta = Vec::with_capacity(count);
    let mut trans_meta = Vec::with_capacity(count);
    let mut strings = Vec::new();

    for &(orig, _) in entries {
        orig_meta.push((orig.len() as u32, data_offset as u32));
        strings.extend_from_slice(orig.as_bytes());
        strings.push(0);
        data_offset += orig.len() + 1;
    }
    for &(_, trans) in entries {
        trans_meta.push((trans.len() as u32, data_offset as u32));
        strings.extend_from_slice(trans.as_bytes());
        strings.push(0);
        data_offset += trans.len() + 1;
    }

    let mut out = Vec::with_capacity(data_offset);
    if big_endian {
        out.extend_from_slice(&MO_MAGIC_BE.to_le_bytes());
    } else {
        out.extend_from_slice(&MO_MAGIC_LE.to_le_bytes());
    }
    write_u32(&mut out, 0); // revision 0.0
    write_u32(&mut out, count as u32);
    write_u32(&mut out, orig_table_offset as u32);
    write_u32(&mut out, trans_table_offset as u32);
    write_u32(&mut out, 0); // hash table size
    write_u32(&mut out, 0); // hash table offset

    for (len, offset) in orig_meta {
        write_u32(&mut out, len);
        write_u32(&mut out, offset);
    }
    for (len, offset) in trans_meta {
        write_u32(&mut out, len);
        write_u32(&mut out, offset);
    }
    out.extend_from_slice(&strings);
    out
}

#[test]
fn i18n_number_formats_decimal_currency_and_percent_across_locales() {
    let dir = tempdir().unwrap();
    let call = |args: JsonValue| run_applet("i18n.number", args, dir.path()).unwrap();

    // Decimal formatting across en-US, de-DE, fr-FR, ja-JP.
    assert_eq!(
        call(json!({"value": "1234567.89", "language": "en-US"})),
        json!("1,234,567.89")
    );
    assert_eq!(
        call(json!({"value": "1234567.89", "language": "de-DE"})),
        json!("1.234.567,89")
    );
    assert_eq!(
        call(json!({"value": "1234567.89", "language": "fr-FR"})),
        json!("1\u{202F}234\u{202F}567,89")
    );
    assert_eq!(
        call(json!({"value": "1234567.89", "language": "ja-JP"})),
        json!("1,234,567.89")
    );

    // Grouping disabled.
    assert_eq!(
        call(json!({"value": "1234567.89", "language": "en-US", "grouping": false})),
        json!("1234567.89")
    );

    // Currency formatting.
    assert_eq!(
        call(
            json!({"value": "1234.5", "language": "en-US", "style": "currency", "currency": "USD"})
        ),
        json!("$1,234.50")
    );
    assert_eq!(
        call(
            json!({"value": "-1234.5", "language": "en-US", "style": "currency", "currency": "USD"})
        ),
        json!("-$1,234.50")
    );
    assert_eq!(
        call(
            json!({"value": "1234.5", "language": "de-DE", "style": "currency", "currency": "EUR"})
        ),
        json!("1.234,50\u{00A0}€")
    );
    assert_eq!(
        call(
            json!({"value": "1234.5", "language": "fr-FR", "style": "currency", "currency": "EUR"})
        ),
        json!("1\u{202F}234,50\u{00A0}€")
    );
    assert_eq!(
        call(json!({"value": "1234", "language": "ja-JP", "style": "currency", "currency": "JPY"})),
        json!("¥1,234")
    );
    assert_eq!(
        call(
            json!({"value": "1234.56", "language": "en-US", "style": "currency", "currency": "CHF"})
        ),
        json!("CHF 1,234.56")
    );

    // Percent formatting with exact decimal scaling and rounding.
    assert_eq!(
        call(json!({"value": "0.25", "language": "en-US", "style": "percent"})),
        json!("25%")
    );
    assert_eq!(
        call(json!({"value": "0.1234", "language": "de-DE", "style": "percent", "decimals": 1})),
        json!("12,3\u{00A0}%")
    );
    assert_eq!(
        call(json!({"value": "0.1255", "language": "fr-FR", "style": "percent", "decimals": 1})),
        json!("12,6\u{202F}%")
    );
    assert_eq!(
        call(json!({"value": "0.75", "language": "ja-JP", "style": "percent"})),
        json!("75%")
    );

    // Negative zero suppressed after rounding truncation.
    assert_eq!(
        call(json!({"value": "-0.001", "language": "en-US", "style": "percent", "decimals": 0})),
        json!("0%")
    );

    // Backwards-compatible library helper remains exact.
    assert_eq!(format_number("13.1", "da").unwrap(), "13,1");
    assert_eq!(
        format_number_with_options(
            "1234.555",
            "de-DE",
            &NumberFormatOptions {
                style: NumberStyle::Decimal,
                decimals: Some(2),
                grouping: true,
            },
        )
        .unwrap(),
        "1.234,56"
    );

    // Reject invalid inputs and mismatched options.
    assert!(run_applet("i18n.number", json!({"value": "not-a-number"}), dir.path()).is_err());
    assert!(run_applet(
        "i18n.number",
        json!({"value": "10", "style": "currency"}),
        dir.path(),
    )
    .is_err());
    assert!(run_applet(
        "i18n.number",
        json!({"value": "10", "style": "decimal", "currency": "USD"}),
        dir.path(),
    )
    .is_err());
    assert!(run_applet(
        "i18n.number",
        json!({"value": "10", "style": "currency", "currency": "US"}),
        dir.path(),
    )
    .is_err());
    assert!(run_applet(
        "i18n.number",
        json!({"value": "10", "decimals": -1}),
        dir.path(),
    )
    .is_err());
    assert!(run_applet(
        "i18n.number",
        json!({"value": "10", "decimals": 100}),
        dir.path(),
    )
    .is_err());
    assert!(run_applet("i18n.number", json!({"value": 123}), dir.path()).is_err());
}

#[test]
fn catalog_cache_hits_evicts_and_invalidates_on_file_change() {
    let dir = tempdir().unwrap();
    let da_path = dir.path().join("da.json");
    let fr_path = dir.path().join("fr.json");
    fs::write(
        &da_path,
        r#"{"language":"da","messages":{"":{"Saved":"Gemt"}}}"#,
    )
    .unwrap();
    fs::write(
        &fr_path,
        r#"{"language":"fr","messages":{"":{"Saved":"Enregistré"}}}"#,
    )
    .unwrap();

    let mut cache = CatalogCache::with_limits(1, 1024 * 1024);
    let first = cache.get_or_load(&da_path).unwrap();
    assert_eq!(cache.stats().misses, 1);
    assert_eq!(cache.stats().hits, 0);
    assert_eq!(cache.len(), 1);

    // Second load of unchanged file is a cache hit returning the exact same Arc.
    let second = cache.get_or_load(&da_path).unwrap();
    assert!(std::sync::Arc::ptr_eq(&first, &second));
    assert_eq!(cache.stats().hits, 1);
    assert_eq!(cache.stats().misses, 1);

    // Loading a second file evicts the first due to capacity 1.
    let _fr = cache.get_or_load(&fr_path).unwrap();
    assert_eq!(cache.len(), 1);
    assert_eq!(cache.stats().evictions, 1);

    // Modify da.json (both length and mtime) and verify cache invalidates.
    let mut cache = CatalogCache::new();
    let before = cache.get_or_load(&da_path).unwrap();
    assert_eq!(
        message(&[before.as_ref()], "", "Saved", None, &[]).unwrap(),
        "Gemt"
    );
    thread::sleep(Duration::from_millis(20));
    fs::write(
        &da_path,
        r#"{"language":"da","messages":{"":{"Saved":"Gemt igen"}}}"#,
    )
    .unwrap();
    let after = cache.get_or_load(&da_path).unwrap();
    assert!(!std::sync::Arc::ptr_eq(&before, &after));
    assert_eq!(
        message(&[after.as_ref()], "", "Saved", None, &[]).unwrap(),
        "Gemt igen"
    );
    assert_eq!(cache.stats().entries, 1);

    // Verify process-local global cache helper is wired into i18n.t.
    clear_catalog_cache();
    let before_stats = catalog_cache_stats();
    let text1 = run_applet(
        "i18n.t",
        json!({"catalog_dir": dir.path().to_str().unwrap(), "key": "Saved", "language": "da"}),
        dir.path(),
    )
    .unwrap();
    assert_eq!(text1, json!("Gemt igen"));
    let mid_stats = catalog_cache_stats();
    assert!(mid_stats.misses > before_stats.misses);
    let _ = load_catalog_cached(&da_path).unwrap();
    let after_stats = catalog_cache_stats();
    assert!(after_stats.hits > mid_stats.hits);
}

#[test]
fn mo_binary_catalog_parses_both_endiannesses_with_context_and_plurals() {
    let header = concat!(
        "Language: ru\n",
        "Plural-Forms: nplurals=3; plural=(n%10==1 && n%100!=11 ? 0 : n%10>=2 && n%10<=4 && (n%100<10 || n%100>=20) ? 1 : 2);\n",
        "Content-Type: text/plain; charset=UTF-8\n",
    );
    let entries = [
        ("", header),
        ("Saved", "Сохранено"),
        ("menu\x04Saved", "Сохр."),
        (
            "{count} file\0{count} files",
            "{count} файл\0{count} файла\0{count} файлов",
        ),
    ];

    for big_endian in [false, true] {
        let raw = build_mo(&entries, big_endian);
        let catalog =
            parse_mo_catalog(&raw).unwrap_or_else(|e| panic!("big_endian={big_endian}: {e}"));
        assert_eq!(catalog.language(), Some("ru"));
        let chain = [&catalog];
        assert_eq!(
            message(&chain, "", "Saved", None, &[]).unwrap(),
            "Сохранено"
        );
        assert_eq!(
            message(&chain, "menu", "Saved", None, &[]).unwrap(),
            "Сохр."
        );
        for (n, expected) in [
            (1, "1 файл"),
            (2, "2 файла"),
            (5, "5 файлов"),
            (21, "21 файл"),
        ] {
            let count = n.to_string();
            assert_eq!(
                message(
                    &chain,
                    "",
                    "{count} file",
                    Some(("{count} files", n)),
                    &[("count", count.as_str())],
                )
                .unwrap(),
                expected
            );
        }
    }

    // Reject invalid magic, truncated header, and out-of-bounds table.
    assert!(matches!(
        parse_mo_catalog(b"bad"),
        Err(I18nError::Syntax(_))
    ));
    let mut bad_magic = build_mo(&entries, false);
    bad_magic[0..4].copy_from_slice(&0x1234_5678u32.to_le_bytes());
    assert!(matches!(
        parse_mo_catalog(&bad_magic),
        Err(I18nError::Syntax(_))
    ));
    let mut bad_offset = build_mo(&entries, false);
    bad_offset[12..16].copy_from_slice(&9999u32.to_le_bytes());
    assert!(matches!(
        parse_mo_catalog(&bad_offset),
        Err(I18nError::Syntax(_))
    ));

    // i18n.t loads .mo catalogs when no .json exists for that locale.
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("ru.mo"), build_mo(&entries, false)).unwrap();
    assert_eq!(
        run_applet(
            "i18n.t",
            json!({
                "catalog_dir": ".",
                "key": "{count} file",
                "plural_key": "{count} files",
                "count": 22,
                "language": "ru",
                "values": {"count": 22}
            }),
            dir.path(),
        )
        .unwrap(),
        json!("22 файла")
    );

    // When both .json and .mo exist for the same locale, .json takes precedence.
    fs::write(
        dir.path().join("ru.json"),
        r#"{"language":"ru","messages":{"":{"Saved":"Из JSON"}}}"#,
    )
    .unwrap();
    assert_eq!(
        run_applet(
            "i18n.t",
            json!({"catalog_dir": ".", "key": "Saved", "language": "ru"}),
            dir.path(),
        )
        .unwrap(),
        json!("Из JSON")
    );
}

#[test]
fn plural_rules_and_catalog_coverage_validator() {
    assert_eq!(PluralRule::OneForm.form_index(0), 0);
    assert_eq!(PluralRule::OneForm.form_index(1), 0);
    assert_eq!(PluralRule::OneForm.form_index(5), 0);
    assert_eq!(PluralRule::NotOne.form_index(0), 1);
    assert_eq!(PluralRule::NotOne.form_index(1), 0);
    assert_eq!(PluralRule::GreaterThanOne.form_index(0), 0);
    assert_eq!(PluralRule::GreaterThanOne.form_index(1), 0);
    assert_eq!(PluralRule::GreaterThanOne.form_index(2), 1);
    assert_eq!(PluralRule::Slavic.form_index(11), 2);
    assert_eq!(PluralRule::Slavic.form_index(21), 0);
    assert_eq!(PluralRule::Slavic.form_index(24), 1);
    assert_eq!(PluralRule::Polish.form_index(1), 0);
    assert_eq!(PluralRule::Polish.form_index(21), 2);
    assert_eq!(PluralRule::Polish.form_index(22), 1);

    let reference = parse_catalog(
        r#"{
            "language": "en",
            "messages": {
                "": {
                    "Saved": "Saved",
                    "Missing": "Missing",
                    "Empty": "Empty",
                    "{count} file": ["{count} file", "{count} files"]
                },
                "menu": { "Quit": "Quit" }
            }
        }"#,
    )
    .unwrap();
    let target = parse_catalog(
        r#"{
            "language": "da",
            "messages": {
                "": {
                    "Saved": "Gemt",
                    "Empty": "",
                    "Extra": "Ekstra",
                    "{count} file": "{count} fil"
                },
                "menu": { "Quit": "Afslut" }
            }
        }"#,
    )
    .unwrap();

    let report = validate_catalog_coverage(&reference, &target);
    assert!(!report.is_complete());
    assert_eq!(
        report.missing,
        vec![("".to_string(), "Missing".to_string())]
    );
    assert_eq!(
        report.untranslated,
        vec![("".to_string(), "Empty".to_string())]
    );
    assert_eq!(
        report.plural_mismatch,
        vec![("".to_string(), "{count} file".to_string())]
    );
    assert_eq!(report.extra, vec![("".to_string(), "Extra".to_string())]);

    let missing_required =
        find_missing_keys(&target, &[("", "Saved"), ("", "Missing"), ("menu", "Quit")]);
    assert_eq!(missing_required, vec![("", "Missing")]);

    let complete = validate_catalog_coverage(&reference, &reference);
    assert!(complete.is_complete());
    assert!(complete.extra.is_empty());
}

#[test]
fn i18n_manifests_are_valid_complete_and_examples_pass() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
    let registry = Registry::load(&manifest_dir).unwrap();

    for (file_name, expected_name) in [
        ("core.i18n_t.json", "i18n.t"),
        ("core.i18n_number.json", "i18n.number"),
    ] {
        let raw_text = fs::read_to_string(manifest_dir.join(file_name)).unwrap();
        let raw: JsonValue = serde_json::from_str(&raw_text).unwrap();
        let manifest = registry.resolve(expected_name).unwrap();
        assert_eq!(manifest.name, expected_name);
        assert_eq!(manifest.execution_backend(), AppletBackend::InProcess);

        let contract = manifest.execution_contract().unwrap();
        for effect in &contract.effects {
            assert_ne!(
                effect_category(effect),
                "undeclared",
                "{expected_name}: effect {effect:?} must be placed"
            );
        }

        // 1:1 parameter names and input port names.
        let param_keys: BTreeSet<&str> = raw["parameters"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        let port_keys: BTreeSet<&str> = raw["contract"]["ports"]["inputs"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(param_keys, port_keys, "{expected_name}: params vs ports");

        // Every parameter has a non-empty description.
        for (name, spec) in raw["parameters"].as_object().unwrap() {
            let desc = spec["description"].as_str().unwrap_or("");
            assert!(
                !desc.trim().is_empty(),
                "{expected_name}.{name} lacks description"
            );
        }

        // Output type matches ports.outputs.value.schema.type.
        assert_eq!(
            raw["contract"]["output"]["type"],
            raw["contract"]["ports"]["outputs"]["value"]["schema"]["type"],
            "{expected_name}: output schema mismatch"
        );

        assert!(
            !manifest.phrases.is_empty(),
            "{expected_name} needs phrases"
        );
        assert_eq!(
            manifest.examples.len(),
            1,
            "{expected_name} needs 1 example"
        );

        let example = &manifest.examples[0];
        let parsed = parse(&example.program).unwrap();
        let [step] = parsed.steps.as_slice() else {
            panic!("{expected_name}: example must be a single step");
        };
        let StepKind::Invoke {
            call,
            connection: Connection::Start,
        } = &step.kind
        else {
            panic!("{expected_name}: example must be a direct invoke");
        };
        let resolved = registry.resolve_call(call).unwrap();
        assert_eq!(resolved.name, expected_name);
        resolved.validate(call).unwrap();

        let args: Map<String, JsonValue> = call
            .parameters
            .iter()
            .map(|(k, v)| (k.clone(), ast_to_json(v)))
            .collect();
        let temp = tempdir().unwrap();
        let actual = applets::execute_in_cwd(&call.operation, &args, b"", temp.path()).unwrap();
        assert_eq!(actual, example.expected_output, "{expected_name}");
    }

    // Ensure core.i18n_number.json declares value as string in parameters.
    let num_raw: JsonValue = serde_json::from_str(
        &fs::read_to_string(manifest_dir.join("core.i18n_number.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(num_raw["parameters"]["value"]["type"], json!("string"));
    assert_eq!(num_raw["contract"]["effects"], json!([]));
    let _ = MAX_FORMAT_DECIMALS;
}
