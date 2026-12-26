//! Validation and lexical execution frames for lowered finite program calls.
use super::*;

use crate::ast::{InputDeclaration, InputType};

pub(super) fn validate_definitions(program: &Program, registry: &Registry) -> Result<()> {
    for (name, definition) in program.definitions.iter() {
        // Validation reads the body; borrowing avoids copying every literal and
        // input default merely to construct a temporary finite Program.
        let checked = (|| -> Result<()> {
            crate::inputs::validate(&definition.inputs)?;
            control::validate_shape(&definition.steps, true)?;
            let mut flow = control::FlowState {
                names: definition
                    .inputs
                    .iter()
                    .map(|input| input.name.clone())
                    .collect(),
                types: definition
                    .inputs
                    .iter()
                    .map(|input| (input.name.clone(), input.kind.value_kind()))
                    .collect(),
                nul_text_bindings: BTreeSet::new(),
                known_values: BTreeMap::new(),
                mutation_versions: BTreeMap::new(),
                jobs: BTreeSet::new(),
                unresolved_jobs: BTreeSet::new(),
                has_data: true,
                stdout_unavailable: false,
                started: false,
                invariant: BTreeMap::new(),
                invariant_names: BTreeSet::new(),
                loop_depth: 0,
            };
            validate_range(
                &definition.steps,
                registry,
                &mut flow,
                0..definition.steps.len(),
                true,
                false,
                true,
            )
            .and_then(|()| {
                if flow.unresolved_jobs.is_empty() {
                    Ok(())
                } else {
                    bail!("every background job must be awaited or cancelled before normal reusable-program exit")
                }
            })
        })();
        checked.with_context(|| format!("program {name:?} defined at line {}", definition.line))?;
    }
    Ok(())
}

pub(super) fn validate_arguments(
    call: &Invocation,
    inputs: &[InputDeclaration],
    flow: &control::FlowState,
) -> Result<()> {
    if call.discard_stderr {
        bail!("program calls cannot use `and discard stderr`");
    }
    if call.direct || call.cache || call.result_binding.is_some() {
        bail!("program calls cannot be direct binaries, cached or capture execution results");
    }
    crate::inputs::validate(inputs)?;
    // Keep tiny schemas on a linear lookup, as inputs::validated_specs does.
    // If both sides are large, index declaration names once instead of
    // rescanning the full schema for every supplied parameter. BTreeMap order
    // still determines which unknown name is reported first.
    let input_names = (inputs.len() > 8 && call.parameters.len() > 8).then(|| {
        inputs
            .iter()
            .map(|input| input.name.as_str())
            .collect::<BTreeSet<_>>()
    });
    for name in call.parameters.keys() {
        let declared = input_names.as_ref().map_or_else(
            || inputs.iter().any(|input| input.name == *name),
            |names| names.contains(name.as_str()),
        );
        if !declared {
            bail!("program {:?} has no input {name:?}", call.operation);
        }
    }
    for input in inputs {
        let Some(value) = call.parameters.get(&input.name).or(input.default.as_ref()) else {
            bail!(
                "program {:?} requires input {:?}",
                call.operation,
                input.name
            );
        };
        check_value(value, &flow.names)?;
        if let Value::Reference(name) = value {
            if let Some(kind) = flow.types.get(name) {
                let declared = input.kind.value_kind();
                if declared != InputType::Json && declared != *kind && *kind != InputType::Never {
                    bail!(
                        "program input {:?} expects {}, but {name:?} contains {kind}",
                        input.name,
                        input.kind
                    );
                }
            }
        } else if !contains_reference(value) {
            input.validate_value(value)?;
        } else if matches!(
            input.kind,
            InputType::TextList
                | InputType::IntegerList
                | InputType::UnsignedIntegerList
                | InputType::UsizeList
                | InputType::JsonList
        ) {
            let Value::List(items) = value else {
                bail!("program input {:?} expects {}", input.name, input.kind);
            };
            for item in items {
                match item {
                    Value::String(text)
                        if input.kind == InputType::TextList && !text.contains('\0') => {}
                    Value::Integer(_) if input.kind == InputType::IntegerList => {}
                    Value::Integer(value)
                        if input.kind == InputType::UnsignedIntegerList && *value >= 0 => {}
                    Value::Integer(value)
                        if input.kind == InputType::UsizeList
                            && *value >= 0
                            && *value as u64 <= usize::MAX as u64 => {}
                    Value::Number(value)
                        if input.kind == InputType::UnsignedIntegerList
                            && value.as_u64().is_some() => {}
                    Value::Number(value)
                        if input.kind == InputType::UsizeList
                            && value
                                .as_u64()
                                .is_some_and(|value| value <= usize::MAX as u64) => {}
                    Value::Null
                    | Value::Bool(_)
                    | Value::Integer(_)
                    | Value::Number(_)
                    | Value::String(_)
                    | Value::List(_)
                    | Value::Record(_)
                        if input.kind == InputType::JsonList => {}
                    Value::Reference(name)
                        if match input.kind {
                            InputType::TextList => flow.types.get(name).is_none_or(|kind| {
                                *kind == InputType::Text || *kind == InputType::Never
                            }),
                            InputType::IntegerList => {
                                matches!(
                                    flow.types.get(name),
                                    Some(InputType::Integer | InputType::Never)
                                )
                            }
                            InputType::UnsignedIntegerList => {
                                flow.types.get(name) == Some(&InputType::UnsignedInteger)
                            }
                            InputType::UsizeList => {
                                matches!(
                                    flow.types.get(name),
                                    Some(InputType::Integer | InputType::Usize)
                                )
                            }
                            InputType::JsonList => flow
                                .types
                                .get(name)
                                .is_none_or(|kind| *kind != InputType::Bytes),
                            _ => false,
                        } => {}
                    _ => bail!(
                        "program input {:?} expects {} items",
                        input.name,
                        input.kind
                    ),
                }
            }
        } else if input.kind != InputType::Json {
            bail!("program input {:?} expects {}", input.name, input.kind);
        }
    }
    Ok(())
}

pub(super) struct Frame<'a> {
    pub name: &'a str,
    pub line: usize,
    pub binding: Option<&'a str>,
    /// Native callers register returned bytes with the secret redactor.
    #[cfg(not(target_arch = "wasm32"))]
    pub sensitive_binding: bool,
    pub status_binding: Option<&'a str>,
    pub exit_status: Option<i64>,
    #[cfg(target_arch = "wasm32")]
    pub loop_depth: usize,
    #[cfg(not(target_arch = "wasm32"))]
    pub job_scope: usize,
    pub bindings: BTreeMap<String, Value>,
    pub cwd: crate::working_dir::WorkingDirectory,
}

/// The schema was checked before effects; resolve each actual value once.
pub(super) fn bind(
    call: &Invocation,
    inputs: &[InputDeclaration],
    parent: &BTreeMap<String, Value>,
) -> Result<BTreeMap<String, Value>> {
    inputs
        .iter()
        .map(|input| {
            let value = match call.parameters.get(&input.name) {
                Some(value) => resolve(value, parent)?,
                None => input
                    .default
                    .clone()
                    .ok_or_else(|| anyhow!("missing program input {:?}", input.name))?,
            };
            input.validate_value(&value)?;
            Ok((input.name.clone(), value))
        })
        .collect()
}

/// Compile a program's binding slot table and per-step slot annotations once
/// before entering the execution loop.
#[allow(dead_code)]
pub(super) fn compile_program_slots(
    program: &Program,
) -> (std::sync::Arc<SlotTable>, Vec<StepSlots>) {
    let table = std::sync::Arc::new(SlotTable::for_program(program));
    let steps = table.compile_steps(&program.steps);
    (table, steps)
}

/// Resolve and validate reusable-program arguments into a dense indexed
/// [`BindingSlots`] frame using precomputed slot lookups against `parent`.
#[allow(dead_code)]
pub(super) fn bind_slots(
    call: &Invocation,
    inputs: &[InputDeclaration],
    parent: &BindingSlots,
    child_table: std::sync::Arc<SlotTable>,
) -> Result<BindingSlots> {
    let mut child = BindingSlots::with_table(child_table);
    for input in inputs {
        let value = match call.parameters.get(&input.name) {
            Some(value) => parent.resolve(value)?,
            None => input
                .default
                .clone()
                .ok_or_else(|| anyhow!("missing program input {:?}", input.name))?,
        };
        input.validate_value(&value)?;
        child.insert(&input.name, value);
    }
    Ok(child)
}

/// Resolve and validate reusable-program arguments from a `BTreeMap` parent
/// frame into a dense indexed [`BindingSlots`] child frame.
#[allow(dead_code)]
pub(super) fn bind_slots_from_map(
    call: &Invocation,
    inputs: &[InputDeclaration],
    parent: &BTreeMap<String, Value>,
    child_table: std::sync::Arc<SlotTable>,
) -> Result<BindingSlots> {
    let mut child = BindingSlots::with_table(child_table);
    for input in inputs {
        let value = match call.parameters.get(&input.name) {
            Some(value) => resolve(value, parent)?,
            None => input
                .default
                .clone()
                .ok_or_else(|| anyhow!("missing program input {:?}", input.name))?,
        };
        input.validate_value(&value)?;
        child.insert(&input.name, value);
    }
    Ok(child)
}

pub(super) fn preflight(
    program: &Program,
    registry: &Registry,
    supplied: &BTreeMap<String, Value>,
    loop_limit: Option<usize>,
) -> Result<()> {
    fn known(value: &Value, values: &BTreeMap<String, Value>) -> Value {
        match value {
            Value::Reference(name) => values.get(name).cloned().unwrap_or_else(|| value.clone()),
            Value::List(items) => {
                Value::List(items.iter().map(|item| known(item, values)).collect())
            }
            Value::Record(items) => Value::Record(
                items
                    .iter()
                    .map(|(name, item)| (name.clone(), known(item, values)))
                    .collect(),
            ),
            value => value.clone(),
        }
    }
    fn native(
        call: &Invocation,
        line: usize,
        registry: &Registry,
        values: &BTreeMap<String, Value>,
        types: &BTreeMap<String, InputType>,
    ) -> Result<()> {
        // Literal arguments already are the resolved values. Only calls that
        // reference bindings need an owned invocation, with each value copied
        // once rather than cloning the original map before replacing it.
        let resolved = if call.parameters.values().any(contains_reference) {
            Cow::Owned(Invocation {
                operation: call.operation.clone(),
                direct: call.direct,
                discard_stderr: call.discard_stderr,
                parameters: call
                    .parameters
                    .iter()
                    .map(|(name, value)| (name.clone(), known(value, values)))
                    .collect(),
                binding: call.binding.clone(),
                cache: call.cache,
                sensitive_binding: call.sensitive_binding,
                status_binding: call.status_binding.clone(),
                result_binding: call.result_binding.clone(),
                retry: None,
                timeout_ms: None,
                kill_after_ms: None,
                timeout_signal: None,
            })
        } else {
            Cow::Borrowed(call)
        };
        registry
            .resolve_call(call)?
            .validate_with_types(&resolved, types)
            .with_context(|| format!("line {line}: program inputs"))
    }
    // Most preflight passes only inspect supplied values. Keep their large
    // trees borrowed until a known binding actually becomes unavailable.
    fn forget(values: &mut Cow<'_, BTreeMap<String, Value>>, name: &str) {
        match values {
            Cow::Owned(owned) => {
                owned.remove(name);
            }
            Cow::Borrowed(borrowed) => {
                if borrowed.contains_key(name) {
                    // The invalidated value is no longer observable. Avoid
                    // copying its potentially large tree just to discard it.
                    *values = Cow::Owned(
                        borrowed
                            .iter()
                            .filter(|(key, _)| key.as_str() != name)
                            .map(|(key, value)| (key.clone(), value.clone()))
                            .collect(),
                    );
                }
            }
        }
    }
    let mut values = Cow::Borrowed(supplied);
    let mut types: BTreeMap<_, _> = program
        .inputs
        .iter()
        .map(|input| (input.name.clone(), input.kind))
        .collect();
    if let Some(Trigger::Listen {
        source: ListenSource::Applet(call),
        line,
        ..
    }) = &program.trigger
    {
        native(call, *line, registry, &values, &types)?;
    }
    let mut scopes = Vec::new();
    let mut loop_scopes = Vec::new();
    for step in &program.steps {
        match &step.kind {
            StepKind::IfCommand { call, .. } => {
                native(call, step.line, registry, &values, &types)?;
            }
            StepKind::Loop { kind, .. } => {
                loops::preflight(kind, &values, loop_limit)
                    .map_err(|error| loops::at_line(error, step.line))
                    .with_context(|| format!("line {}: loop inputs", step.line))?;
                if let crate::ast::LoopKind::WhileCommand { call, .. } = kind {
                    native(call, step.line, registry, &values, &types)?;
                }
                loop_scopes.push((
                    values.keys().cloned().collect::<BTreeSet<_>>(),
                    types.clone(),
                ));
                if let crate::ast::LoopKind::ForEach {
                    binding,
                    values: source,
                } = kind
                {
                    forget(&mut values, binding);
                    let element_type = loops::element_type(source, &types)?;
                    types.insert(binding.clone(), element_type);
                }
            }
            StepKind::EndLoop { .. } => {
                let (outer, outer_types) = loop_scopes
                    .pop()
                    .context("loop end without preflight scope")?;
                if values.keys().any(|name| !outer.contains(name)) {
                    values.to_mut().retain(|name, _| outer.contains(name));
                }
                types = outer_types;
            }
            StepKind::CallProgram { call, inputs, .. } => {
                let mut child = BTreeMap::new();
                for input in inputs {
                    if let Some(value) = call.parameters.get(&input.name).or(input.default.as_ref())
                    {
                        let value = known(value, &values);
                        if !contains_reference(&value) {
                            input.validate_value(&value).with_context(|| {
                                format!(
                                    "program {:?}, called at line {}",
                                    call.operation, step.line
                                )
                            })?;
                            child.insert(input.name.clone(), value);
                        }
                    }
                }
                let child_types = inputs
                    .iter()
                    .map(|input| (input.name.clone(), input.kind))
                    .collect();
                scopes.push((
                    std::mem::replace(&mut values, Cow::Owned(child)),
                    std::mem::replace(&mut types, child_types),
                    call.binding.clone(),
                    call.status_binding.clone(),
                ));
            }
            StepKind::EndCall => {
                let (parent, parent_types, binding, status_binding) = scopes
                    .pop()
                    .context("program return without preflight scope")?;
                values = parent;
                types = parent_types;
                if let Some(name) = binding {
                    forget(&mut values, &name);
                    types.insert(name, InputType::Text);
                }
                if let Some(name) = status_binding {
                    forget(&mut values, &name);
                    types.insert(name, InputType::Integer);
                }
            }
            StepKind::TaskGroup {
                binding,
                tasks,
                each,
                ..
            } => {
                if let Some(each) = each {
                    // Element values are only known at runtime; check the
                    // template with the element typed like a loop binding.
                    let mut item_values = values.clone().into_owned();
                    item_values.remove(&each.binding);
                    let mut item_types = types.clone();
                    item_types.insert(
                        each.binding.clone(),
                        loops::element_type(&each.values, &types)?,
                    );
                    for task in tasks {
                        native(task, step.line, registry, &item_values, &item_types)?;
                    }
                }
                for task in tasks.iter().filter(|_| each.is_none()) {
                    native(task, step.line, registry, &values, &types)?;
                }
                forget(&mut values, binding);
                types.insert(binding.clone(), InputType::Json);
            }
            StepKind::SpawnJob { stages, .. } => {
                for stage in stages {
                    native(&stage.call, stage.line, registry, &values, &types)?;
                }
            }
            StepKind::InspectJob { binding, .. } => {
                forget(&mut values, binding);
                types.insert(binding.clone(), InputType::Json);
            }
            StepKind::AwaitJob {
                status_binding,
                result_binding,
                ..
            } => {
                if let Some(name) = status_binding {
                    forget(&mut values, name);
                    types.insert(name.clone(), InputType::Integer);
                }
                if let Some(name) = result_binding {
                    forget(&mut values, name);
                    types.insert(name.clone(), InputType::Json);
                }
            }
            StepKind::Invoke { call, .. } => {
                native(call, step.line, registry, &values, &types)?;
                if let Some(name) = &call.binding {
                    forget(&mut values, name);
                    let manifest = registry.resolve_call(call)?;
                    let kind = super::polymorphic_output_kind(manifest, call, &types)
                        .or_else(|| manifest.output_kind())
                        .unwrap_or(InputType::Text);
                    types.insert(name.clone(), kind);
                }
                if let Some(name) = &call.status_binding {
                    forget(&mut values, name);
                    types.insert(name.clone(), InputType::Integer);
                }
                if let Some(name) = &call.result_binding {
                    forget(&mut values, name);
                    types.insert(name.clone(), InputType::Json);
                }
            }
            StepKind::Read { binding, .. }
            | StepKind::ReadStdin { binding }
            | StepKind::ReadCallInput { binding } => {
                if let Some(name) = binding {
                    forget(&mut values, name);
                    types.insert(name.clone(), InputType::Text);
                }
            }
            StepKind::ParseJson { binding } => {
                forget(&mut values, binding);
                types.insert(binding.clone(), InputType::Json);
            }
            StepKind::TakeJson {
                pointer,
                source,
                kind,
                binding,
            } => {
                if let Ok(source) = structured_source(source, &values) {
                    crate::structured::take(pointer, &source, *kind, step.line)
                        .with_context(|| format!("line {}: program inputs", step.line))?;
                }
                forget(&mut values, binding);
                types.insert(binding.clone(), *kind);
            }
            StepKind::TakeJsonDynamic {
                pointer,
                source,
                kind,
                binding,
            } => {
                if !contains_reference(pointer) {
                    let pointer = known(pointer, &values);
                    if let Value::String(pointer) = pointer {
                        crate::structured::validate_pointer(&pointer)?;
                        if let Ok(source) = structured_source(source, &values) {
                            crate::structured::take(&pointer, &source, *kind, step.line)
                                .with_context(|| format!("line {}: program inputs", step.line))?;
                        }
                    }
                }
                forget(&mut values, binding);
                types.insert(binding.clone(), *kind);
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn large_reusable_call_indexes_names_and_preserves_validation_errors() -> Result<()> {
        let count = 2_048;
        let names = (0..count)
            .map(|index| format!("param{index:05}"))
            .collect::<Vec<_>>();
        let mut source = String::from("define a program named worker\n");
        for (index, name) in names.iter().enumerate() {
            source.push_str("  accept ");
            source.push_str(name);
            source.push_str(" as text");
            if index + 1 == count {
                source.push_str(" with default \"fallback\"");
            }
            source.push('\n');
        }
        source.push_str("  read from stdin\nrun program worker with ");
        source.push_str(
            &names[..count - 1]
                .iter()
                .map(|name| format!("{name} \"value\""))
                .collect::<Vec<_>>()
                .join(" and "),
        );
        source.push('\n');

        let registry = Registry::default();
        let program = crate::parser::parse(&source)?;
        // The last declaration is intentionally omitted at the call site and
        // supplied by its default.
        super::super::validate(&program, &registry)?;

        let mut unknown = program.clone();
        let StepKind::CallProgram { call, .. } = &mut unknown.steps[0].kind else {
            panic!("expanded workflow should begin with a reusable call");
        };
        call.parameters
            .insert("z_unknown".into(), Value::String("value".into()));
        call.parameters
            .insert("a_unknown".into(), Value::String("value".into()));
        let StepKind::CallProgram { call, inputs, .. } = &unknown.steps[0].kind else {
            panic!("expanded workflow should begin with a reusable call");
        };
        // Differential oracle for the old linear lookup: unknown names are
        // still selected in the BTreeMap's deterministic key order.
        let expected_unknown = call
            .parameters
            .keys()
            .find(|name| {
                !inputs
                    .iter()
                    .any(|input| input.name.as_str() == name.as_str())
            })
            .expect("the test call contains unknown names");
        assert_eq!(expected_unknown.as_str(), "a_unknown");
        let error = super::super::validate(&unknown, &registry).unwrap_err();
        let error = format!("{error:#}");
        assert!(
            error.contains(&format!("has no input {expected_unknown:?}")),
            "{error}"
        );
        assert!(!error.contains("z_unknown"), "{error}");

        let mut missing_required = program.clone();
        let StepKind::CallProgram { call, .. } = &mut missing_required.steps[0].kind else {
            panic!("expanded workflow should begin with a reusable call");
        };
        call.parameters.remove(&names[1]);
        let error = super::super::validate(&missing_required, &registry).unwrap_err();
        assert!(
            format!("{error:#}").contains(&format!("requires input {:?}", names[1])),
            "{error:#}"
        );

        let mut wrong_type = program;
        let StepKind::CallProgram { call, .. } = &mut wrong_type.steps[0].kind else {
            panic!("expanded workflow should begin with a reusable call");
        };
        call.parameters.insert(names[0].clone(), Value::Bool(true));
        let error = super::super::validate(&wrong_type, &registry).unwrap_err();
        assert!(
            format!("{error:#}").contains(&format!("input {:?} expects text", names[0])),
            "{error:#}"
        );
        Ok(())
    }

    #[test]
    #[ignore = "explicit release preflight state timing; no processes or effects"]
    #[allow(clippy::assertions_on_constants)]
    fn supplied_preflight_state() -> Result<()> {
        assert!(!cfg!(debug_assertions), "use --release");
        let registry = Registry::default();
        let mut results = BTreeMap::new();
        for (name, mode, size) in [
            ("empty_control", 0, 0),
            ("record_8192", 0, 8192),
            ("record_64k", 0, 64 * 1024),
            ("record_1m", 0, 1024 * 1024),
            ("json_64k", 1, 64 * 1024),
            ("json_4m", 1, 4 * 1024 * 1024),
            ("overwrite_1m_control", 2, 1024 * 1024),
            ("loop_1m", 3, 1024 * 1024),
        ] {
            let source = match mode {
                0 => "run \"true\"\n",
                1 => {
                    "accept payload as json\ntake integer at \"/n\" from payload as number\nthen encode number as json\n"
                }
                2 => "accept record as text\nread \"missing\" as record\n",
                _ => "repeat 0 times\n  run \"true\"\n",
            };
            let program = crate::parser::parse(source)?;
            let supplied = if size == 0 {
                BTreeMap::new()
            } else if mode == 1 {
                BTreeMap::from([(
                    "payload".into(),
                    Value::Record(BTreeMap::from([
                        ("n".into(), Value::Integer(42)),
                        ("padding".into(), Value::String("x".repeat(size))),
                    ])),
                )])
            } else {
                BTreeMap::from([("record".into(), Value::String("x".repeat(size)))])
            };
            let before = supplied.clone();
            preflight(&program, &registry, &supplied, None)?;
            assert_eq!(before, supplied);
            let fingerprint = format!("{:x}", Sha256::digest(serde_json::to_vec(&supplied)?));
            let iterations = if size >= 64 * 1024 { 10 } else { 100 };
            let mut raw = Vec::new();
            for batch in 0..60 {
                let start = Instant::now();
                for _ in 0..iterations {
                    preflight(
                        std::hint::black_box(&program),
                        &registry,
                        std::hint::black_box(&supplied),
                        None,
                    )?;
                }
                if batch >= 10 {
                    raw.push(start.elapsed().as_secs_f64() * 1e9 / f64::from(iterations));
                }
            }
            assert_eq!(before, supplied);
            let mut sorted = raw.clone();
            sorted.sort_by(f64::total_cmp);
            results.insert(name, json!({"source":source,"inputs_sha256":fingerprint,"payload_bytes":size,"p50_ns":(sorted[24]+sorted[25])/2.0,"p95_ns":sorted[47],"raw_batch_average_ns":raw}));
        }
        fs::write(
            std::env::var("OPT_BENCH_REPORT")?,
            serde_json::to_vec_pretty(
                &json!({"results":results,"method":"Private static preflight entry. Parsed programs, input trees, clone/immutability/hash oracles and registry construction excluded. Validation, known-value handling, scope/type tracking and temporary destruction included. No processes, filesystem effects or provider calls. 10 warmup batches,50measured batches,10 or100 operations each. Actual caller maps checked unchanged before/after timing; not runtime/CLI/event latency or RSS."}),
            )?,
        )?;
        Ok(())
    }

    // Exact pre-optimization implementation, retained as the semantic oracle.
    fn legacy_preflight(
        program: &Program,
        registry: &Registry,
        supplied: &BTreeMap<String, Value>,
    ) -> Result<()> {
        fn known(value: &Value, values: &BTreeMap<String, Value>) -> Value {
            match value {
                Value::Reference(name) => {
                    values.get(name).cloned().unwrap_or_else(|| value.clone())
                }
                Value::List(items) => {
                    Value::List(items.iter().map(|item| known(item, values)).collect())
                }
                Value::Record(items) => Value::Record(
                    items
                        .iter()
                        .map(|(name, item)| (name.clone(), known(item, values)))
                        .collect(),
                ),
                value => value.clone(),
            }
        }
        fn native(
            call: &Invocation,
            line: usize,
            registry: &Registry,
            values: &BTreeMap<String, Value>,
            types: &BTreeMap<String, InputType>,
        ) -> Result<()> {
            // Literal arguments already are the resolved values. Only calls that
            // reference bindings need an owned invocation, with each value copied
            // once rather than cloning the original map before replacing it.
            let resolved = if call.parameters.values().any(contains_reference) {
                Cow::Owned(Invocation {
                    operation: call.operation.clone(),
                    direct: call.direct,
                    discard_stderr: call.discard_stderr,
                    parameters: call
                        .parameters
                        .iter()
                        .map(|(name, value)| (name.clone(), known(value, values)))
                        .collect(),
                    binding: call.binding.clone(),
                    cache: call.cache,
                    sensitive_binding: call.sensitive_binding,
                    status_binding: call.status_binding.clone(),
                    result_binding: call.result_binding.clone(),
                    retry: None,
                    timeout_ms: None,
                    kill_after_ms: None,
                    timeout_signal: None,
                })
            } else {
                Cow::Borrowed(call)
            };
            registry
                .resolve_call(call)?
                .validate_with_types(&resolved, types)
                .with_context(|| format!("line {line}: program inputs"))
        }
        let mut values = supplied.clone();
        let mut types: BTreeMap<_, _> = program
            .inputs
            .iter()
            .map(|input| (input.name.clone(), input.kind))
            .collect();
        if let Some(Trigger::Listen {
            source: ListenSource::Applet(call),
            line,
            ..
        }) = &program.trigger
        {
            native(call, *line, registry, &values, &types)?;
        }
        let mut scopes = Vec::new();
        let mut loop_scopes = Vec::new();
        for step in &program.steps {
            match &step.kind {
                StepKind::IfCommand { call, .. } => {
                    native(call, step.line, registry, &values, &types)?;
                }
                StepKind::Loop { kind, .. } => {
                    loops::preflight(kind, &values, None)
                        .with_context(|| format!("line {}: loop inputs", step.line))?;
                    if let crate::ast::LoopKind::WhileCommand { call, .. } = kind {
                        native(call, step.line, registry, &values, &types)?;
                    }
                    loop_scopes.push((
                        values.keys().cloned().collect::<BTreeSet<_>>(),
                        types.clone(),
                    ));
                    if let crate::ast::LoopKind::ForEach { binding, .. } = kind {
                        values.remove(binding);
                        types.insert(binding.clone(), InputType::Text);
                    }
                }
                StepKind::EndLoop { .. } => {
                    let (outer, outer_types) = loop_scopes
                        .pop()
                        .context("loop end without preflight scope")?;
                    values.retain(|name, _| outer.contains(name));
                    types = outer_types;
                }
                StepKind::CallProgram { call, inputs, .. } => {
                    let mut child = BTreeMap::new();
                    for input in inputs {
                        if let Some(value) =
                            call.parameters.get(&input.name).or(input.default.as_ref())
                        {
                            let value = known(value, &values);
                            if !contains_reference(&value) {
                                input.validate_value(&value).with_context(|| {
                                    format!(
                                        "program {:?}, called at line {}",
                                        call.operation, step.line
                                    )
                                })?;
                                child.insert(input.name.clone(), value);
                            }
                        }
                    }
                    let child_types = inputs
                        .iter()
                        .map(|input| (input.name.clone(), input.kind))
                        .collect();
                    scopes.push((
                        std::mem::replace(&mut values, child),
                        std::mem::replace(&mut types, child_types),
                        call.binding.clone(),
                        call.status_binding.clone(),
                    ));
                }
                StepKind::EndCall => {
                    let (parent, parent_types, binding, status_binding) = scopes
                        .pop()
                        .context("program return without preflight scope")?;
                    values = parent;
                    types = parent_types;
                    if let Some(name) = binding {
                        values.remove(&name);
                        types.insert(name, InputType::Text);
                    }
                    if let Some(name) = status_binding {
                        values.remove(&name);
                        types.insert(name, InputType::Integer);
                    }
                }
                StepKind::Invoke { call, .. } => {
                    native(call, step.line, registry, &values, &types)?;
                    if let Some(name) = &call.binding {
                        values.remove(name);
                        types.insert(name.clone(), InputType::Text);
                    }
                    if let Some(name) = &call.status_binding {
                        values.remove(name);
                        types.insert(name.clone(), InputType::Integer);
                    }
                    if let Some(name) = &call.result_binding {
                        values.remove(name);
                        types.insert(name.clone(), InputType::Json);
                    }
                }
                StepKind::Read { binding, .. }
                | StepKind::ReadStdin { binding }
                | StepKind::ReadCallInput { binding } => {
                    if let Some(name) = binding {
                        values.remove(name);
                        types.insert(name.clone(), InputType::Text);
                    }
                }
                StepKind::ParseJson { binding } => {
                    values.remove(binding);
                    types.insert(binding.clone(), InputType::Json);
                }
                StepKind::TakeJson {
                    pointer,
                    source,
                    kind,
                    binding,
                } => {
                    if let Ok(source) = structured_source(source, &values) {
                        crate::structured::take(pointer, &source, *kind, step.line)
                            .with_context(|| format!("line {}: program inputs", step.line))?;
                    }
                    values.remove(binding);
                    types.insert(binding.clone(), *kind);
                }
                _ => {}
            }
        }
        Ok(())
    }

    #[test]
    fn reusable_status_binding_stays_integer_through_preflight() -> Result<()> {
        let root = tempfile::tempdir()?;
        // Bundled roots verify each loaded file against the embedded copy.
        fs::write(
            root.path().join("core.number_add.json"),
            include_str!("../../manifests/core.number_add.json"),
        )?;
        let registry = Registry::from_bundled(root.path())?;
        let definitions = "define a program named inner\n  run \"true\"\ndefine a program named outer\n  run program inner as rendered and keep status as code\n  run number.add with left code and right 1 as sum\n";
        let accepted = format!(
            "{definitions}run program outer as rendered and keep status as code\nrun number.add with left code and right 2 as total\n"
        );
        let rejected = format!(
            "{definitions}run program outer as rendered and keep status as code\nrun number.add with left rendered and right 2 as total\n"
        );
        for (source, expect_ok) in [(accepted, true), (rejected, false)] {
            let program = crate::parser::parse(&source)?;
            let candidate = preflight(&program, &registry, &BTreeMap::new(), None);
            let legacy = legacy_preflight(&program, &registry, &BTreeMap::new());
            assert_eq!(
                candidate.as_ref().map_err(|error| format!("{error:#}")),
                legacy.as_ref().map_err(|error| format!("{error:#}")),
            );
            assert_eq!(
                candidate.is_ok(),
                expect_ok,
                "source={:?}, error={:?}",
                source.escape_debug().to_string(),
                candidate.as_ref().err().map(|error| format!("{error:#}"))
            );
        }
        Ok(())
    }

    #[test]
    fn bind_slots_matches_bind_for_references_defaults_and_errors() -> Result<()> {
        let program = crate::parser::parse(
            "define a program named greet\n  accept who as text\n  accept greeting as text with default \"hi\"\n  run \"printf\" with arguments [\"%s %s\", greeting, who]\nrun program greet with who name\n",
        )?;
        let (table, steps) = compile_program_slots(&program);
        assert_eq!(steps.len(), program.steps.len());
        let StepKind::CallProgram { call, inputs, .. } = &program.steps[0].kind else {
            panic!("expected reusable program call");
        };
        let parent_map = BTreeMap::from([("name".to_owned(), Value::String("Ada".to_owned()))]);
        let parent_slots =
            BindingSlots::from_table_and_map(std::sync::Arc::clone(&table), parent_map.clone());
        let child_table = std::sync::Arc::new(SlotTable::for_inputs_and_steps(inputs, &[]));
        let expected = bind(call, inputs, &parent_map)?;
        let from_slots = bind_slots(
            call,
            inputs,
            &parent_slots,
            std::sync::Arc::clone(&child_table),
        )?;
        let from_map = bind_slots_from_map(call, inputs, &parent_map, child_table)?;
        assert_eq!(from_slots.to_btree_map(), expected);
        assert_eq!(from_map.to_btree_map(), expected);
        assert_eq!(from_slots, from_map);

        let empty_slots = BindingSlots::with_table(table);
        let empty_map = BTreeMap::new();
        assert_eq!(
            bind_slots(
                call,
                inputs,
                &empty_slots,
                std::sync::Arc::new(SlotTable::new())
            )
            .unwrap_err()
            .to_string(),
            bind(call, inputs, &empty_map).unwrap_err().to_string()
        );
        Ok(())
    }

    #[test]
    fn preflight_borrowing_preserves_errors_scopes_and_caller_values() -> Result<()> {
        let registry = Registry::default();
        let sources = [
            "run \"true\"\n",
            "run \"printf\" with arguments [\"%s\", record] as rendered\nthen \"printf\" with arguments [\"%s\", rendered]\n",
            "read \"missing\" as record\nrun \"printf\" with arguments [\"%s\", record]\n",
            "accept payload as json\ntake integer at \"/n\" from payload as number\nrun \"printf\" with arguments [\"%s\", number]\n",
            "repeat count times\n  run \"true\" as rendered\nrun \"printf\" with arguments [\"%s\", rendered]\n",
            "for each item in files\n  run \"printf\" with arguments [\"%s\", item] as rendered\n",
            "define a program named worker\n  accept item as text with default \"default\"\n  run \"printf\" with arguments [\"%s\", item] as private\nrun program worker with item record as rendered\nrun \"printf\" with arguments [\"%s\", rendered]\n",
            "if true is true\n  run \"printf\" with arguments [\"%s\", record] as rendered\notherwise\n  read \"missing\" as rendered\nrun \"printf\" with arguments [\"%s\", rendered]\n",
        ];
        let values = [
            Value::String("text 雪; $HOME".into()),
            Value::Integer(2),
            Value::Integer(-1),
            Value::Bool(true),
            Value::List(vec![
                Value::String("first".into()),
                Value::String("second".into()),
            ]),
            Value::Record(BTreeMap::from([
                ("n".into(), Value::Integer(42)),
                ("padding".into(), Value::String("x".repeat(512))),
            ])),
            Value::Null,
            Value::Reference("unknown".into()),
        ];
        for source in sources {
            let program = crate::parser::parse(source)?;
            for (index, value) in values.iter().enumerate() {
                for overwrite in [false, true] {
                    let mut supplied = BTreeMap::from([
                        ("record".into(), value.clone()),
                        ("payload".into(), value.clone()),
                        ("count".into(), value.clone()),
                        ("files".into(), value.clone()),
                    ]);
                    if overwrite {
                        supplied.extend([
                            (
                                "rendered".into(),
                                values[(index + 1) % values.len()].clone(),
                            ),
                            ("number".into(), value.clone()),
                            ("item".into(), value.clone()),
                        ]);
                    }
                    let before = supplied.clone();
                    let legacy = legacy_preflight(&program, &registry, &supplied)
                        .map_err(|error| format!("{error:#}"));
                    let candidate = preflight(&program, &registry, &supplied, None)
                        .map_err(|error| format!("{error:#}"));
                    assert_eq!(
                        candidate, legacy,
                        "source={source},case={index},overwrite={overwrite}"
                    );
                    assert_eq!(supplied, before, "caller values mutated");
                }
            }
        }
        Ok(())
    }
}
