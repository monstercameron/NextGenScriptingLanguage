//! Machine-readable grammar export in GBNF, Lark EBNF, and JSON formats.
//!
//! Built directly from [`crate::parser::gbnf_grammar`], [`crate::parser::GRAMMAR_FORMS`],
//! and optional applet manifests in a [`crate::manifest::Registry`] so constrained
//! LLM decoders and external tooling stay in lockstep with the parser and catalog.

use crate::manifest::Registry;
use crate::parser::{gbnf_grammar, GRAMMAR_FORMS};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

/// Protocol identifier embedded in [`json_grammar`] output.
pub const GRAMMAR_PROTOCOL: &str = "execute.grammar/1";

/// Execute language version described by the generated grammars (`execute 1`).
pub const LANGUAGE_VERSION: u32 = 1;

const GBNF_NUMBER_RULE: &str = r#""-"? [0-9]+ ("." [0-9]+)?"#;
const LARK_TEXT_TERMINAL: &str = r#"/"([^"\\\n]|\\[^\n])*"/"#;
const LARK_INTEGER_TERMINAL: &str = r"/-?[0-9]+/";
const LARK_NUMBER_TERMINAL: &str = r"/-?[0-9]+(\.[0-9]+)?/";
const LARK_BOOLEAN_TERMINAL: &str = r#""true" | "false""#;
const LARK_NAME_TERMINAL: &str = r"/[A-Za-z_][A-Za-z0-9_]*/";

/// Output format produced by [`export_grammar`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GrammarFormat {
    /// llama.cpp GBNF grammar format.
    Gbnf,
    /// Lark EBNF grammar format.
    Lark,
    /// Deterministic JSON rule and catalog schema (`execute.grammar/1`).
    Json,
}

/// Export the Execute grammar in the requested format, optionally constrained
/// to the applet names and parameter keys present in `registry`.
pub fn export_grammar(format: GrammarFormat, registry: Option<&Registry>) -> String {
    match format {
        GrammarFormat::Gbnf => match registry {
            Some(registry) => gbnf_with_catalog(registry),
            None => gbnf_grammar(),
        },
        GrammarFormat::Lark => lark_grammar(registry),
        GrammarFormat::Json => {
            serde_json::to_string_pretty(&json_grammar(registry)).expect("grammar JSON serializes")
        }
    }
}

/// Extend [`crate::parser::gbnf_grammar`] with applet-name and parameter-key
/// productions generated from `registry` manifests for constrained decoding.
///
/// When `registry` contains no applets, the base parser grammar is returned
/// unchanged so no empty alternation is ever emitted.
pub fn gbnf_with_catalog(registry: &Registry) -> String {
    let base = gbnf_grammar();
    let base_rules = parse_gbnf_rules(&base);
    let applets = extract_catalog_applets(registry);
    if applets.is_empty() {
        return base;
    }

    let compiled = compile_catalog(&base_rules, applets, '-');
    let has_base_number = base_rules.iter().any(|(name, _)| name == "number");
    let applet_alt = compiled
        .applets
        .iter()
        .map(|entry| entry.rule_name.as_str())
        .collect::<Vec<_>>()
        .join(" | ");
    let call_alt = compiled
        .applets
        .iter()
        .map(|entry| entry.call_rule.as_str())
        .collect::<Vec<_>>()
        .join(" | ");

    let mut out = String::new();
    for (name, body) in &base_rules {
        if name == "applet" {
            out.push_str(&format!("applet ::= {applet_alt}\n"));
        } else if name == "run-applet" {
            out.push_str("run-applet ::= \"run \" catalog-call (\" as \" name)?\n");
        } else {
            out.push_str(&format!("{name} ::= {body}\n"));
        }
    }
    if compiled.needs_number && !has_base_number {
        out.push_str(&format!("number ::= {GBNF_NUMBER_RULE}\n"));
    }
    out.push_str(&format!("catalog-call ::= {call_alt}\n"));
    for entry in &compiled.applets {
        let escaped_name = escape_string_literal(&entry.applet.name);
        out.push_str(&format!("{} ::= \"{escaped_name}\"\n", entry.rule_name));
        if entry.params.is_empty() {
            out.push_str(&format!("{} ::= {}\n", entry.call_rule, entry.rule_name));
            continue;
        }
        let mut param_alts = Vec::with_capacity(entry.params.len());
        for param in &entry.params {
            let escaped_param = escape_string_literal(&param.spec.name);
            let value_body = gbnf_param_value_body(&param.spec);
            out.push_str(&format!("{} ::= {value_body}\n", param.value_rule));
            param_alts.push(format!("\"{escaped_param} \" {}", param.value_rule));
        }
        out.push_str(&format!(
            "{} ::= {}\n",
            entry.param_rule,
            param_alts.join(" | ")
        ));
        if entry.has_required {
            out.push_str(&format!(
                "{} ::= {} \" with \" {} (\" and \" {})*\n",
                entry.call_rule, entry.rule_name, entry.param_rule, entry.param_rule
            ));
        } else {
            out.push_str(&format!(
                "{} ::= {} (\" with \" {} (\" and \" {})*)?\n",
                entry.call_rule, entry.rule_name, entry.param_rule, entry.param_rule
            ));
        }
    }
    out
}

/// Generate a Lark EBNF grammar from [`GRAMMAR_FORMS`] and the parser's base
/// rules, optionally specialized with applet and parameter rules from `registry`.
pub fn lark_grammar(registry: Option<&Registry>) -> String {
    let base = gbnf_grammar();
    let base_rules = parse_gbnf_rules(&base);
    let applets = registry.map(extract_catalog_applets).unwrap_or_default();
    let has_catalog = !applets.is_empty();
    let compiled = has_catalog.then(|| compile_catalog(&base_rules, applets, '_'));
    let has_base_number = base_rules.iter().any(|(name, _)| name == "number");

    let mut out = String::new();
    out.push_str("// Execute language grammar (Lark EBNF)\n");
    out.push_str(&format!("// Language version: {LANGUAGE_VERSION}\n"));
    out.push_str("start: root\n");

    let applet_alt = compiled.as_ref().map(|c| {
        c.applets
            .iter()
            .map(|entry| entry.rule_name.as_str())
            .collect::<Vec<_>>()
            .join(" | ")
    });
    let call_alt = compiled.as_ref().map(|c| {
        c.applets
            .iter()
            .map(|entry| entry.call_rule.as_str())
            .collect::<Vec<_>>()
            .join(" | ")
    });

    for (name, body) in &base_rules {
        match name.as_str() {
            "text" => out.push_str(&format!("TEXT: {LARK_TEXT_TERMINAL}\n")),
            "integer" => out.push_str(&format!("INTEGER: {LARK_INTEGER_TERMINAL}\n")),
            "number" => out.push_str(&format!("NUMBER: {LARK_NUMBER_TERMINAL}\n")),
            "boolean" => out.push_str(&format!("BOOLEAN: {LARK_BOOLEAN_TERMINAL}\n")),
            "name" => out.push_str(&format!("NAME: {LARK_NAME_TERMINAL}\n")),
            "applet" if has_catalog => {
                out.push_str(&format!("applet: {}\n", applet_alt.as_deref().unwrap()));
            }
            "run-applet" if has_catalog => {
                out.push_str("run_applet: \"run \" catalog_call (\" as \" NAME)?\n");
            }
            other => {
                out.push_str(&format!(
                    "{}: {}\n",
                    gbnf_name_to_lark(other),
                    gbnf_body_to_lark(body)
                ));
            }
        }
    }

    if let Some(compiled) = &compiled {
        if compiled.needs_number && !has_base_number {
            out.push_str(&format!("NUMBER: {LARK_NUMBER_TERMINAL}\n"));
        }
        out.push_str(&format!("catalog_call: {}\n", call_alt.as_deref().unwrap()));
        for entry in &compiled.applets {
            let escaped_name = escape_string_literal(&entry.applet.name);
            out.push_str(&format!("{}: \"{escaped_name}\"\n", entry.rule_name));
            if entry.params.is_empty() {
                out.push_str(&format!("{}: {}\n", entry.call_rule, entry.rule_name));
                continue;
            }
            let mut param_alts = Vec::with_capacity(entry.params.len());
            for param in &entry.params {
                let escaped_param = escape_string_literal(&param.spec.name);
                let value_body = lark_param_value_body(&param.spec);
                out.push_str(&format!("{}: {value_body}\n", param.value_rule));
                param_alts.push(format!("\"{escaped_param} \" {}", param.value_rule));
            }
            out.push_str(&format!(
                "{}: {}\n",
                entry.param_rule,
                param_alts.join(" | ")
            ));
            if entry.has_required {
                out.push_str(&format!(
                    "{}: {} \" with \" {} (\" and \" {})*\n",
                    entry.call_rule, entry.rule_name, entry.param_rule, entry.param_rule
                ));
            } else {
                out.push_str(&format!(
                    "{}: {} (\" with \" {} (\" and \" {})*)?\n",
                    entry.call_rule, entry.rule_name, entry.param_rule, entry.param_rule
                ));
            }
        }
    }

    out
}

/// Produce a deterministic machine-readable JSON representation of the grammar
/// rules, forms, and optional catalog applet signatures.
pub fn json_grammar(registry: Option<&Registry>) -> Value {
    let gbnf = match registry {
        Some(registry) => gbnf_with_catalog(registry),
        None => gbnf_grammar(),
    };
    let parsed_rules = parse_gbnf_rules(&gbnf);

    let mut rules_map = Map::new();
    let sorted_rules: BTreeMap<String, String> = parsed_rules.into_iter().collect();
    for (name, body) in sorted_rules {
        rules_map.insert(name, Value::String(body));
    }

    let forms: Vec<Value> = GRAMMAR_FORMS
        .iter()
        .map(|form| {
            json!({
                "rule": form.rule,
                "lark_rule": gbnf_name_to_lark(form.rule),
                "gbnf": form.body,
                "lark": gbnf_body_to_lark(form.body),
                "example": form.example,
            })
        })
        .collect();

    let mut root = Map::new();
    root.insert("protocol".into(), Value::String(GRAMMAR_PROTOCOL.into()));
    root.insert("language_version".into(), json!(LANGUAGE_VERSION));
    root.insert("entry".into(), Value::String("root".into()));
    root.insert("forms".into(), Value::Array(forms));
    root.insert("rules".into(), Value::Object(rules_map));

    if let Some(registry) = registry {
        let base_rules = parse_gbnf_rules(&gbnf_grammar());
        let applets = extract_catalog_applets(registry);
        let compiled = compile_catalog(&base_rules, applets, '-');
        let applet_entries: Vec<Value> = compiled
            .applets
            .iter()
            .map(|entry| {
                let mut params_obj = Map::new();
                let mut required = Vec::new();
                for param in &entry.params {
                    if param.spec.required {
                        required.push(Value::String(param.spec.name.clone()));
                    }
                    let mut p = Map::new();
                    p.insert("type".into(), Value::String(param.spec.kind.clone()));
                    p.insert("required".into(), Value::Bool(param.spec.required));
                    if let Some(items) = &param.spec.items_kind {
                        p.insert("items".into(), Value::String(items.clone()));
                    }
                    if let Some(values) = &param.spec.enum_values {
                        p.insert("enum".into(), json!(values));
                    }
                    if let Some(description) = &param.spec.description {
                        p.insert("description".into(), Value::String(description.clone()));
                    }
                    params_obj.insert(param.spec.name.clone(), Value::Object(p));
                }
                let mut applet_obj = Map::new();
                applet_obj.insert("name".into(), Value::String(entry.applet.name.clone()));
                if let Some(description) = &entry.applet.description {
                    applet_obj.insert("description".into(), Value::String(description.clone()));
                }
                applet_obj.insert("phrases".into(), json!(entry.applet.phrases));
                applet_obj.insert("rule".into(), Value::String(entry.rule_name.clone()));
                applet_obj.insert("call_rule".into(), Value::String(entry.call_rule.clone()));
                applet_obj.insert("required_parameters".into(), Value::Array(required));
                applet_obj.insert("parameters".into(), Value::Object(params_obj));
                Value::Object(applet_obj)
            })
            .collect();
        root.insert(
            "catalog".into(),
            json!({
                "applet_count": applet_entries.len(),
                "applets": applet_entries,
            }),
        );
    }

    Value::Object(root)
}

#[derive(Debug, Clone)]
struct CatalogParam {
    name: String,
    kind: String,
    items_kind: Option<String>,
    enum_values: Option<Vec<String>>,
    required: bool,
    description: Option<String>,
}

#[derive(Debug, Clone)]
struct CatalogApplet {
    name: String,
    description: Option<String>,
    phrases: Vec<String>,
    parameters: BTreeMap<String, CatalogParam>,
}

struct CompiledParam {
    spec: CatalogParam,
    value_rule: String,
}

struct CompiledApplet {
    applet: CatalogApplet,
    rule_name: String,
    call_rule: String,
    param_rule: String,
    has_required: bool,
    params: Vec<CompiledParam>,
}

struct CompiledCatalog {
    applets: Vec<CompiledApplet>,
    needs_number: bool,
}

fn extract_catalog_applets(registry: &Registry) -> Vec<CatalogApplet> {
    let mut applets: Vec<CatalogApplet> = match registry.manifests() {
        Ok(manifests) => manifests
            .into_iter()
            .map(|manifest| {
                let contract = manifest.contract();
                let required: BTreeSet<String> = contract
                    .get("parameters_schema")
                    .and_then(|schema| schema.get("required"))
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
                let mut parameters = BTreeMap::new();
                if let Some(properties) = contract
                    .get("parameters_schema")
                    .and_then(|schema| schema.get("properties"))
                    .and_then(Value::as_object)
                {
                    for (param_name, schema) in properties {
                        let kind = schema
                            .get("type")
                            .and_then(Value::as_str)
                            .unwrap_or("json")
                            .to_owned();
                        let items_kind = schema
                            .get("items")
                            .and_then(|items| items.get("type"))
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        let enum_values = schema
                            .get("enum")
                            .and_then(Value::as_array)
                            .map(|values| {
                                values
                                    .iter()
                                    .filter_map(Value::as_str)
                                    .map(str::to_owned)
                                    .collect::<Vec<_>>()
                            })
                            .filter(|values| !values.is_empty());
                        let description = schema
                            .get("description")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        parameters.insert(
                            param_name.clone(),
                            CatalogParam {
                                name: param_name.clone(),
                                kind,
                                items_kind,
                                enum_values,
                                required: required.contains(param_name),
                                description,
                            },
                        );
                    }
                }
                let mut phrases = manifest.phrases.clone();
                phrases.sort();
                phrases.dedup();
                CatalogApplet {
                    name: manifest.name.clone(),
                    description: manifest.description.clone(),
                    phrases,
                    parameters,
                }
            })
            .collect(),
        Err(_) => registry
            .applet_names()
            .into_iter()
            .map(|name| CatalogApplet {
                name: name.to_owned(),
                description: None,
                phrases: Vec::new(),
                parameters: BTreeMap::new(),
            })
            .collect(),
    };
    applets.sort_by(|a, b| a.name.cmp(&b.name));
    applets
}

fn compile_catalog(
    base_rules: &[(String, String)],
    applets: Vec<CatalogApplet>,
    sep: char,
) -> CompiledCatalog {
    let mut used = BTreeSet::new();
    for (name, _) in base_rules {
        if sep == '_' {
            used.insert(gbnf_name_to_lark(name));
        } else {
            used.insert(name.clone());
        }
    }
    if sep == '_' {
        used.insert("start".into());
        used.insert("catalog_call".into());
        used.insert("NUMBER".into());
    } else {
        used.insert("catalog-call".into());
        used.insert("number".into());
    }

    let mut needs_number = false;
    let mut compiled = Vec::with_capacity(applets.len());
    for applet in applets {
        let slug = sanitize_rule_slug(&applet.name, sep);
        let rule_name = alloc_unique_rule(&mut used, &format!("applet{sep}{slug}"), sep);
        let call_rule = alloc_unique_rule(&mut used, &format!("{rule_name}{sep}call"), sep);
        let param_rule = if applet.parameters.is_empty() {
            String::new()
        } else {
            alloc_unique_rule(&mut used, &format!("{rule_name}{sep}param"), sep)
        };
        let has_required = applet.parameters.values().any(|param| param.required);
        let mut params = Vec::with_capacity(applet.parameters.len());
        for spec in applet.parameters.values() {
            if spec.kind == "number" {
                needs_number = true;
            }
            let pslug = sanitize_rule_slug(&spec.name, sep);
            let value_rule =
                alloc_unique_rule(&mut used, &format!("{param_rule}{sep}{pslug}"), sep);
            params.push(CompiledParam {
                spec: spec.clone(),
                value_rule,
            });
        }
        compiled.push(CompiledApplet {
            applet,
            rule_name,
            call_rule,
            param_rule,
            has_required,
            params,
        });
    }

    CompiledCatalog {
        applets: compiled,
        needs_number,
    }
}

fn parse_gbnf_rules(grammar: &str) -> Vec<(String, String)> {
    grammar
        .lines()
        .filter_map(|line| {
            let (name, body) = line.split_once(" ::= ")?;
            Some((name.to_owned(), body.to_owned()))
        })
        .collect()
}

fn sanitize_rule_slug(raw: &str, sep: char) -> String {
    let mut collapsed = String::new();
    let mut pending_sep = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            if pending_sep && !collapsed.is_empty() {
                collapsed.push(sep);
            }
            collapsed.push(ch.to_ascii_lowercase());
            pending_sep = false;
        } else {
            pending_sep = true;
        }
    }
    if collapsed.is_empty() || !collapsed.as_bytes()[0].is_ascii_alphabetic() {
        format!("a{sep}{collapsed}")
    } else {
        collapsed
    }
}

fn alloc_unique_rule(used: &mut BTreeSet<String>, base: &str, sep: char) -> String {
    if used.insert(base.to_owned()) {
        return base.to_owned();
    }
    let mut suffix = 2usize;
    loop {
        let candidate = format!("{base}{sep}{suffix}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        suffix += 1;
    }
}

fn escape_string_literal(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str(r"\\"),
            '"' => out.push_str(r#"\""#),
            '\n' => out.push_str(r"\n"),
            '\r' => out.push_str(r"\r"),
            '\t' => out.push_str(r"\t"),
            c if c.is_control() => {
                let code = c as u32;
                if code <= 0xFF {
                    out.push_str(&format!(r"\x{code:02X}"));
                } else if code <= 0xFFFF {
                    out.push_str(&format!(r"\u{code:04X}"));
                } else {
                    out.push_str(&format!(r"\U{code:08X}"));
                }
            }
            c => out.push(c),
        }
    }
    out
}

fn quoted_enum_literal(value: &str) -> String {
    let json_string = serde_json::to_string(value).expect("string serializes as JSON");
    format!("\"{}\"", escape_string_literal(&json_string))
}

fn gbnf_param_value_body(param: &CatalogParam) -> String {
    if param.kind == "string" {
        if let Some(values) = &param.enum_values {
            if !values.is_empty() {
                let mut alts: Vec<String> = values.iter().map(|v| quoted_enum_literal(v)).collect();
                alts.push("name".into());
                return alts.join(" | ");
            }
        }
    }
    match param.kind.as_str() {
        "string" => "text | name".into(),
        "integer" => "integer | name".into(),
        "number" => "number | name".into(),
        "boolean" => "boolean | name".into(),
        "array" => "list | name".into(),
        _ => "value".into(),
    }
}

fn lark_param_value_body(param: &CatalogParam) -> String {
    if param.kind == "string" {
        if let Some(values) = &param.enum_values {
            if !values.is_empty() {
                let mut alts: Vec<String> = values.iter().map(|v| quoted_enum_literal(v)).collect();
                alts.push("NAME".into());
                return alts.join(" | ");
            }
        }
    }
    match param.kind.as_str() {
        "string" => "TEXT | NAME".into(),
        "integer" => "INTEGER | NAME".into(),
        "number" => "NUMBER | NAME".into(),
        "boolean" => "BOOLEAN | NAME".into(),
        "array" => "list | NAME".into(),
        _ => "value".into(),
    }
}

fn gbnf_name_to_lark(name: &str) -> String {
    match name {
        "text" => "TEXT".into(),
        "integer" => "INTEGER".into(),
        "number" => "NUMBER".into(),
        "boolean" => "BOOLEAN".into(),
        "name" => "NAME".into(),
        other => other.replace('-', "_"),
    }
}

fn gbnf_body_to_lark(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut chars = body.chars();
    let mut in_quote = false;
    let mut in_class = false;
    let mut ident = String::new();

    let flush_ident = |ident: &mut String, out: &mut String| {
        if !ident.is_empty() {
            out.push_str(&gbnf_name_to_lark(ident));
            ident.clear();
        }
    };

    while let Some(ch) = chars.next() {
        if in_quote {
            out.push(ch);
            if ch == '\\' {
                if let Some(escaped) = chars.next() {
                    out.push(escaped);
                }
            } else if ch == '"' {
                in_quote = false;
            }
            continue;
        }
        if in_class {
            out.push(ch);
            if ch == '\\' {
                if let Some(escaped) = chars.next() {
                    out.push(escaped);
                }
            } else if ch == ']' {
                in_class = false;
            }
            continue;
        }
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            ident.push(ch);
        } else {
            flush_ident(&mut ident, &mut out);
            match ch {
                '"' => {
                    in_quote = true;
                    out.push(ch);
                }
                '[' => {
                    in_class = true;
                    out.push(ch);
                }
                _ => out.push(ch),
            }
        }
    }
    flush_ident(&mut ident, &mut out);
    out
}
