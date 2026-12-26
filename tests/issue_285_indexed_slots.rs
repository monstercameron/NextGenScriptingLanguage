use flow::ast::{Condition, ConditionOperator, StepKind, Value};
use flow::manifest::Registry;
use flow::runtime::{BindingSlots, CompiledSlot, RunOptions, SharedBindings, SlotTable};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

#[test]
fn compiled_slot_and_table_preserve_dense_monotonic_indices() {
    let mut table = SlotTable::new();
    assert!(table.is_empty());
    assert_eq!(table.len(), 0);

    let s_alpha = table.intern("alpha");
    let s_beta = table.intern("beta");
    let s_alpha_again = table.intern("alpha");
    let s_gamma = table.intern("gamma");

    assert_eq!(s_alpha, CompiledSlot::new(0));
    assert_eq!(s_beta, CompiledSlot::new(1));
    assert_eq!(s_alpha_again, s_alpha);
    assert_eq!(s_gamma, CompiledSlot::new(2));
    assert_eq!(s_alpha.index(), 0);
    assert_eq!(s_beta.to_string(), "@slot(1)");

    assert_eq!(table.len(), 3);
    assert!(!table.is_empty());
    assert_eq!(table.get("alpha"), Some(s_alpha));
    assert_eq!(table.get("missing"), None);
    assert_eq!(table.name(s_alpha), Some("alpha"));
    assert_eq!(table.name(s_gamma), Some("gamma"));
    assert_eq!(table.name(CompiledSlot::new(99)), None);
    assert_eq!(table.names(), &["alpha", "beta", "gamma"]);
    assert_eq!(
        table.iter().collect::<Vec<_>>(),
        vec![(s_alpha, "alpha"), (s_beta, "beta"), (s_gamma, "gamma")]
    );
    assert_eq!(
        table.compile_reference(&Value::Reference("beta".into())),
        Some(s_beta)
    );
    assert_eq!(
        table.compile_reference(&Value::Reference("unknown".into())),
        None
    );
    assert_eq!(table.compile_reference(&Value::String("beta".into())), None);
}

#[test]
fn slot_table_compiles_program_inputs_steps_and_definitions() {
    let source = "\
accept input_name as text
accept payload as json
define a program named helper
  accept arg as text
  use value arg as local_copy
take integer at \"/n\" from payload as count
use value input_name as greeting
if count is 42
  use value \"matched\" as status
run program helper with arg greeting as out
";
    let program = flow::parser::parse(source).expect("program should parse");
    let table = SlotTable::for_program(&program);
    let step_slots = table.compile_steps(&program.steps);

    assert_eq!(step_slots.len(), program.steps.len());
    for expected in [
        "input_name",
        "payload",
        "count",
        "greeting",
        "status",
        "out",
        "arg",
        "local_copy",
    ] {
        assert!(
            table.get(expected).is_some(),
            "expected slot for binding {expected:?}"
        );
    }

    let take_idx = program
        .steps
        .iter()
        .position(|step| matches!(step.kind, StepKind::TakeJson { .. }))
        .expect("take json step");
    assert_eq!(step_slots[take_idx].source, table.get("payload"));
    assert_eq!(step_slots[take_idx].target, table.get("count"));

    let bind_idx = program
        .steps
        .iter()
        .position(|step| matches!(step.kind, StepKind::BindValue { .. }))
        .expect("bind value step");
    assert_eq!(step_slots[bind_idx].source, table.get("input_name"));
    assert_eq!(step_slots[bind_idx].target, table.get("greeting"));

    let if_idx = program
        .steps
        .iter()
        .position(|step| matches!(step.kind, StepKind::If { .. }))
        .expect("if step");
    assert_eq!(step_slots[if_idx].cond_left, table.get("count"));
    assert_eq!(step_slots[if_idx].cond_right, None);

    let call_idx = program
        .steps
        .iter()
        .position(|step| matches!(step.kind, StepKind::CallProgram { .. }))
        .expect("call step");
    assert_eq!(step_slots[call_idx].target, table.get("out"));
}

#[test]
fn binding_slots_o1_ops_and_btreemap_parity() {
    let mut table = SlotTable::new();
    let s_a = table.intern("a");
    let s_b = table.intern("b");
    let s_c = table.intern("c");
    let table = Arc::new(table);

    let mut slots = BindingSlots::with_table(Arc::clone(&table));
    let mut map = BTreeMap::new();
    assert!(slots.is_empty());
    assert_eq!(slots.len(), 0);

    // Direct slot writes vs BTreeMap inserts.
    assert_eq!(slots.set_slot(s_a, Value::Integer(1)), None);
    map.insert("a".to_owned(), Value::Integer(1));
    assert_eq!(slots.set_slot(s_b, Value::String("two".into())), None);
    map.insert("b".to_owned(), Value::String("two".into()));
    assert_eq!(
        slots.write_with_slot("c", Some(s_c), Value::Bool(true)),
        None
    );
    map.insert("c".to_owned(), Value::Bool(true));

    assert_eq!(slots.len(), map.len());
    assert_eq!(slots.get_slot(s_a), map.get("a"));
    assert_eq!(slots.get("b"), map.get("b"));
    assert!(slots.contains_slot(s_c));
    assert!(slots.contains_key("c"));
    assert_eq!(slots.to_btree_map(), map);

    // Overwrite via slot and mutate in place.
    assert_eq!(
        slots.set_slot(s_a, Value::Integer(10)),
        Some(Value::Integer(1))
    );
    map.insert("a".to_owned(), Value::Integer(10));
    if let Some(Value::String(text)) = slots.get_slot_mut(s_b) {
        text.push('!');
    }
    if let Some(Value::String(text)) = map.get_mut("b") {
        text.push('!');
    }
    assert_eq!(slots.to_btree_map(), map);

    // Dynamic insertion interns a new slot without invalidating existing ones.
    slots.insert("dynamic", Value::Null);
    map.insert("dynamic".to_owned(), Value::Null);
    assert_eq!(slots.get_slot(s_a), Some(&Value::Integer(10)));
    assert_eq!(slots.get("dynamic"), Some(&Value::Null));
    assert_eq!(slots.to_btree_map(), map);

    // Removal via slot and by name.
    assert_eq!(slots.remove_slot(s_c), Some(Value::Bool(true)));
    map.remove("c");
    assert!(!slots.contains_slot(s_c));
    assert_eq!(slots.remove("dynamic"), Some(Value::Null));
    map.remove("dynamic");
    assert_eq!(slots.to_btree_map(), map);
    assert_eq!(slots.len(), 2);

    // Retain keeps live_count accurate.
    slots.retain(|name, _| name == "a");
    map.retain(|name, _| name == "a");
    assert_eq!(slots.len(), 1);
    assert_eq!(slots.to_btree_map(), map);

    // Take/refill move values without losing keys or slots.
    let moved = slots.take_into_btree_map();
    assert!(slots.is_empty());
    assert_eq!(moved, map);
    slots.refill_from_btree_map(moved);
    assert_eq!(slots.len(), 1);
    assert_eq!(slots.to_btree_map(), map);
    assert_eq!(slots.into_btree_map(), map);
}

#[test]
fn binding_slots_equality_is_independent_of_slot_order() {
    let mut table_ab = SlotTable::new();
    let a1 = table_ab.intern("a");
    let b1 = table_ab.intern("b");
    let mut slots_ab = BindingSlots::with_table(Arc::new(table_ab));
    slots_ab.set_slot(a1, Value::Integer(1));
    slots_ab.set_slot(b1, Value::String("x".into()));

    let mut table_ba = SlotTable::new();
    let b2 = table_ba.intern("b");
    let a2 = table_ba.intern("a");
    let mut slots_ba = BindingSlots::with_table(Arc::new(table_ba));
    slots_ba.set_slot(b2, Value::String("x".into()));
    slots_ba.set_slot(a2, Value::Integer(1));

    assert_eq!(slots_ab, slots_ba);
    slots_ba.set_slot(a2, Value::Integer(2));
    assert_ne!(slots_ab, slots_ba);
}

#[test]
fn binding_slots_checkpoint_serde_matches_btreemap_and_shared_bindings() {
    let number = serde_json::Number::from_f64(3.25).expect("finite float");
    let raw = BTreeMap::from([
        ("bool".to_owned(), Value::Bool(false)),
        ("int".to_owned(), Value::Integer(-42)),
        (
            "list".to_owned(),
            Value::List(vec![Value::Integer(1), Value::String("two".into())]),
        ),
        ("null".to_owned(), Value::Null),
        ("num".to_owned(), Value::Number(number)),
        (
            "record".to_owned(),
            Value::Record(BTreeMap::from([(
                "nested".to_owned(),
                Value::String("ok".into()),
            )])),
        ),
        ("text".to_owned(), Value::String("hello".into())),
    ]);

    let slots = BindingSlots::from_btree_map(raw.clone());
    let shared = SharedBindings::from_values(raw.clone());

    let map_json = serde_json::to_string(&raw).expect("serialize BTreeMap");
    let shared_json = serde_json::to_string(&shared).expect("serialize SharedBindings");
    let slots_json = serde_json::to_string(&slots).expect("serialize BindingSlots");

    assert_eq!(slots_json, map_json);
    assert_eq!(slots_json, shared_json);

    let decoded_slots: BindingSlots = serde_json::from_str(&slots_json).expect("deserialize slots");
    assert_eq!(decoded_slots, slots);
    assert_eq!(decoded_slots.to_btree_map(), raw);
    assert_eq!(decoded_slots.to_shared_bindings(), shared);

    let from_shared = BindingSlots::from_shared_bindings(&shared);
    assert_eq!(from_shared, slots);
    assert_eq!(from_shared.to_btree_map(), raw);
}

#[test]
fn binding_slots_loop_scope_restoration_preserves_outer_updates() {
    let mut table = SlotTable::new();
    let s_outer = table.intern("outer");
    let s_item = table.intern("item");
    let s_scratch = table.intern("scratch");
    let table = Arc::new(table);

    let mut slots = BindingSlots::with_table(table);
    slots.set_slot(s_outer, Value::Integer(1));
    let snapshot = slots.snapshot_active_slots();

    for round in 0..5 {
        slots.set_slot(s_item, Value::Integer(round));
        slots.set_slot(s_scratch, Value::String(format!("tmp-{round}")));
        slots.set_slot(s_outer, Value::Integer(100 + round));
        assert_eq!(slots.len(), 3);

        if round % 2 == 0 {
            slots.restore_scope(&snapshot);
        } else {
            slots.remove_locals(&[s_item, s_scratch]);
        }

        assert_eq!(slots.len(), 1);
        assert_eq!(slots.get_slot(s_outer), Some(&Value::Integer(100 + round)));
        assert!(!slots.contains_slot(s_item));
        assert!(!slots.contains_slot(s_scratch));
    }
}

#[test]
fn binding_slots_resolve_and_condition_parity() {
    let mut table = SlotTable::new();
    let s_name = table.intern("name");
    let s_items = table.intern("items");
    let s_missing = table.intern("missing");
    let s_text_list = table.intern("text_list");
    let s_int_list = table.intern("int_list");
    let table = Arc::new(table);

    let mut slots = BindingSlots::with_table(table);
    slots.set_slot(s_name, Value::String("Ada".into()));
    slots.set_slot(
        s_items,
        Value::List(vec![Value::String("a".into()), Value::String("b".into())]),
    );
    slots.set_slot(s_text_list, Value::List(vec![Value::String("x".into())]));
    slots.set_slot(s_int_list, Value::List(vec![Value::Integer(1)]));

    assert_eq!(
        slots
            .resolve_with_slot(&Value::Reference("name".into()), Some(s_name))
            .expect("resolve slot"),
        Value::String("Ada".into())
    );
    assert!(slots
        .resolve_slot(s_missing)
        .unwrap_err()
        .to_string()
        .contains("undefined result \"missing\""));

    let composite = Value::Record(BTreeMap::from([(
        "who".to_owned(),
        Value::Reference("name".into()),
    )]));
    assert_eq!(
        slots.resolve(&composite).expect("resolve composite"),
        Value::Record(BTreeMap::from([(
            "who".to_owned(),
            Value::String("Ada".into()),
        )]))
    );

    let eq_cond = Condition {
        left: Value::Reference("name".into()),
        right: Value::String("Ada".into()),
        negated: false,
        operator: ConditionOperator::Equals,
    };
    assert!(slots
        .evaluate_condition(&eq_cond, Some(s_name), None)
        .expect("equals"));

    let contains_cond = Condition {
        left: Value::Reference("items".into()),
        right: Value::String("b".into()),
        negated: false,
        operator: ConditionOperator::Contains,
    };
    assert!(slots
        .evaluate_condition(&contains_cond, Some(s_items), None)
        .expect("contains"));

    let mismatched_lists = Condition {
        left: Value::Reference("text_list".into()),
        right: Value::Reference("int_list".into()),
        negated: false,
        operator: ConditionOperator::Equals,
    };
    let err = slots
        .evaluate_condition(&mismatched_lists, Some(s_text_list), Some(s_int_list))
        .unwrap_err();
    assert!(
        err.to_string().contains("list of text") || err.to_string().contains("same type"),
        "unexpected error: {err}"
    );
}

#[test]
fn runtime_executes_compiled_slot_program_with_loops_and_calls() {
    let dir = tempfile::tempdir().expect("tempdir");
    let registry = Registry::default();
    let source = "\
accept who as text
accept payload as json
take text at \"/label\" from payload as label
use value who as greeting
repeat 3 times
  use value label as current
  if current is \"ok\"
    use value greeting as out
use value greeting
";
    let program = flow::parser::parse(source).expect("parse program");
    let mut options = RunOptions::new(dir.path().to_path_buf());
    options
        .inputs
        .insert("who".to_owned(), Value::String("Ada".into()));
    options.inputs.insert(
        "payload".to_owned(),
        Value::Record(BTreeMap::from([(
            "label".to_owned(),
            Value::String("ok".into()),
        )])),
    );
    let result = flow::runtime::run(&program, &registry, &options).expect("run succeeds");
    assert_eq!(result.output, b"Ada");
    assert_eq!(result.binding_types.get("who"), Some(&"string"));
    assert_eq!(result.binding_types.get("label"), Some(&"string"));
    assert_eq!(result.binding_types.get("greeting"), Some(&"string"));
    assert_eq!(result.exit, None);
}

#[test]
fn slot_lookup_matches_btreemap_across_large_binding_set_and_reports_timing() {
    const N: usize = 256;
    const ITERS: usize = 2_000;

    let mut table = SlotTable::with_capacity(N);
    let mut map = BTreeMap::new();
    let mut names = Vec::with_capacity(N);
    let mut compiled = Vec::with_capacity(N);

    for i in 0..N {
        let name = format!("binding_{i:04}");
        let slot = table.intern(&name);
        names.push(name.clone());
        compiled.push(slot);
        map.insert(name, Value::Integer(i as i64));
    }
    let slots = BindingSlots::from_table_and_map(Arc::new(table), map.clone());

    let mut slot_sum = 0i64;
    let t_slot = Instant::now();
    for _ in 0..ITERS {
        for &slot in &compiled {
            if let Some(Value::Integer(v)) = slots.get_slot(slot) {
                slot_sum = slot_sum.wrapping_add(*v);
            }
        }
    }
    let slot_elapsed = t_slot.elapsed();

    let mut map_sum = 0i64;
    let t_map = Instant::now();
    for _ in 0..ITERS {
        for name in &names {
            if let Some(Value::Integer(v)) = map.get(name) {
                map_sum = map_sum.wrapping_add(*v);
            }
        }
    }
    let map_elapsed = t_map.elapsed();

    assert_eq!(slot_sum, map_sum);
    assert!(
        slots.estimated_heap_bytes() > 0,
        "heap byte estimate should cover live slot entries"
    );
    eprintln!(
        "issue #285 lookup parity ({N} bindings x {ITERS} iters): slot={slot_elapsed:?}, btreemap={map_elapsed:?}"
    );
}
