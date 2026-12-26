use flow::ast::{SharedValue, Value};
use flow::runtime::SharedBindings;
use std::collections::BTreeMap;
use std::sync::Arc;

const ONE_MIB: usize = 1024 * 1024;

#[test]
fn shared_value_clones_share_arc_allocation_in_o1() {
    let payload = "x".repeat(ONE_MIB);
    let original = SharedValue::from(Value::String(payload));
    assert_eq!(original.strong_count(), 1);
    assert!(original.shared_bytes_estimate() >= ONE_MIB);

    let clones: Vec<SharedValue> = (0..16).map(|_| original.clone()).collect();
    assert_eq!(original.strong_count(), 17);
    for cloned in &clones {
        assert!(original.ptr_eq(cloned));
        assert!(Arc::ptr_eq(original.as_arc(), cloned.as_arc()));
        assert_eq!(original, *cloned);
    }

    let from_arc = SharedValue::from_arc(Arc::clone(original.as_arc()));
    assert!(original.ptr_eq(&from_arc));
    assert_eq!(original.strong_count(), 18);
    assert_eq!(
        from_arc.as_value(),
        original.as_value(),
        "as_value must expose the identical inner payload"
    );
    drop(from_arc);
    drop(clones);
    assert_eq!(original.strong_count(), 1);
}

#[test]
fn shared_value_into_owned_or_clone_isolates_shared_and_moves_unique() {
    // Shared case: detaches cleanly without disturbing the peer handle.
    let shared_a = SharedValue::from(Value::String("a".repeat(ONE_MIB)));
    let shared_b = shared_a.clone();
    assert_eq!(shared_a.strong_count(), 2);

    let mut owned = shared_a.into_owned_or_clone();
    assert_eq!(shared_b.strong_count(), 1);
    if let Value::String(text) = &mut owned {
        text.replace_range(0..1, "Z");
    } else {
        panic!("expected Value::String");
    }
    assert!(matches!(shared_b.as_value(), Value::String(s) if s.starts_with('a')));
    assert!(matches!(&owned, Value::String(s) if s.starts_with('Z')));

    // Unique case: unwraps in place without copying the string buffer.
    let unique = SharedValue::from(Value::String("u".repeat(ONE_MIB)));
    let before_ptr = match unique.as_value() {
        Value::String(text) => text.as_ptr(),
        _ => panic!("expected Value::String"),
    };
    let unwrapped = unique.into_owned_or_clone();
    let after_ptr = match &unwrapped {
        Value::String(text) => text.as_ptr(),
        _ => panic!("expected Value::String"),
    };
    assert_eq!(before_ptr, after_ptr);
}

#[test]
fn shared_value_make_mut_performs_copy_on_write() {
    let mut primary = SharedValue::from(Value::List(vec![Value::String("keep".into())]));
    let unique_ptr = std::sync::Arc::as_ptr(primary.as_arc());
    if let Value::List(items) = primary.make_mut() {
        items.push(Value::Integer(1));
    }
    assert_eq!(std::sync::Arc::as_ptr(primary.as_arc()), unique_ptr);

    let frozen = primary.clone();
    assert!(primary.ptr_eq(&frozen));
    if let Value::List(items) = primary.make_mut() {
        items.push(Value::Integer(2));
    }
    assert!(!primary.ptr_eq(&frozen));
    assert_eq!(
        frozen.as_value(),
        &Value::List(vec![Value::String("keep".into()), Value::Integer(1)])
    );
    assert_eq!(
        primary.as_value(),
        &Value::List(vec![
            Value::String("keep".into()),
            Value::Integer(1),
            Value::Integer(2),
        ])
    );
}

#[test]
fn value_estimated_heap_bytes_reports_scalars_and_large_containers() {
    assert_eq!(Value::Integer(42).estimated_heap_bytes(), 0);
    assert_eq!(Value::Bool(true).estimated_heap_bytes(), 0);
    assert_eq!(Value::Null.estimated_heap_bytes(), 0);
    assert_eq!(
        Value::Number(serde_json::Number::from_f64(3.5).expect("finite float"))
            .estimated_heap_bytes(),
        0
    );
    assert_eq!(Value::String(String::new()).estimated_heap_bytes(), 0);
    assert_eq!(Value::List(Vec::new()).estimated_heap_bytes(), 0);
    assert_eq!(Value::Record(BTreeMap::new()).estimated_heap_bytes(), 0);

    let large_string = Value::String("s".repeat(ONE_MIB));
    assert!(large_string.estimated_heap_bytes() >= ONE_MIB);

    let large_list = Value::List(vec![Value::String("l".repeat(ONE_MIB / 2)); 2]);
    assert!(large_list.estimated_heap_bytes() >= ONE_MIB);

    let large_record = Value::Record(BTreeMap::from([(
        "blob".into(),
        Value::String("r".repeat(ONE_MIB)),
    )]));
    assert!(large_record.estimated_heap_bytes() >= ONE_MIB);
}

#[test]
fn shared_value_equality_and_serde_match_value() {
    let number = serde_json::Number::from_f64(12.25).expect("finite float");
    let raw = Value::Record(BTreeMap::from([
        ("str".into(), Value::String("hello".into())),
        ("int".into(), Value::Integer(-7)),
        ("bool".into(), Value::Bool(true)),
        ("null".into(), Value::Null),
        ("num".into(), Value::Number(number)),
        ("ref".into(), Value::Reference("prev".into())),
        (
            "list".into(),
            Value::List(vec![Value::Integer(1), Value::String("two".into())]),
        ),
    ]));

    let a = SharedValue::from(raw.clone());
    let b = SharedValue::from(raw.clone());
    assert!(!a.ptr_eq(&b));
    assert_eq!(a, b);
    assert_eq!(a.clone(), a);

    let value_json = serde_json::to_string(&raw).expect("serialize Value");
    let shared_json = serde_json::to_string(&a).expect("serialize SharedValue");
    assert_eq!(shared_json, value_json);

    let roundtrip: SharedValue = serde_json::from_str(&shared_json).expect("deserialize");
    assert_eq!(roundtrip, a);
    assert_eq!(roundtrip.as_value(), &raw);
}

#[test]
fn shared_bindings_snapshot_and_cow_preserve_large_payload_sharing() {
    let big_string = Value::String("S".repeat(ONE_MIB));
    let big_list = Value::List(
        (0..4)
            .map(|i| Value::String(format!("{i}:{}", "L".repeat(ONE_MIB / 4))))
            .collect(),
    );
    let big_record = Value::Record(BTreeMap::from([(
        "data".into(),
        Value::String("R".repeat(ONE_MIB)),
    )]));

    let base = SharedBindings::from_values(BTreeMap::from([
        ("big_string".into(), big_string.clone()),
        ("big_list".into(), big_list.clone()),
        ("big_record".into(), big_record.clone()),
        ("counter".into(), Value::Integer(0)),
    ]));
    assert!(base.estimated_heap_bytes() >= 3 * ONE_MIB);
    assert_eq!(base.map_strong_count(), 1);

    let mut branch = base.snapshot();
    assert!(base.ptr_eq(&branch));
    assert_eq!(base.map_strong_count(), 2);
    assert_eq!(base, branch);

    // Mutate only `counter` in the child branch; all 1 MiB payloads stay shared.
    branch.insert("counter", Value::Integer(1));
    branch.insert("scratch", Value::Bool(true));
    assert!(!base.ptr_eq(&branch));
    assert_eq!(base.map_strong_count(), 1);
    assert_eq!(branch.map_strong_count(), 1);

    for key in ["big_string", "big_list", "big_record"] {
        let base_entry = base.get(key).expect("base entry");
        let branch_entry = branch.get(key).expect("branch entry");
        assert!(
            base_entry.ptr_eq(branch_entry),
            "expected untouched entry {key:?} to share the same Arc payload"
        );
        assert_eq!(base_entry.strong_count(), 2);
    }

    assert_eq!(base.get_value("counter"), Some(&Value::Integer(0)));
    assert_eq!(branch.get_value("counter"), Some(&Value::Integer(1)));
    assert!(!base.contains_key("scratch"));
    assert!(branch.contains_key("scratch"));

    // Replacing a large entry in `branch` leaves `base` untouched and drops share count.
    branch.insert("big_string", Value::String("small".into()));
    assert_eq!(base.get("big_string").expect("base").strong_count(), 1);
    assert_eq!(base.get_value("big_string"), Some(&big_string));
    assert_eq!(
        branch.get_value("big_string"),
        Some(&Value::String("small".into()))
    );

    // Removing and retaining copy only the spine; remaining large entries stay shared.
    branch.remove("scratch");
    branch.retain(|name, _| name != "counter");
    assert!(base.contains_key("counter"));
    assert!(!branch.contains_key("counter"));
    assert!(base
        .get("big_list")
        .expect("base")
        .ptr_eq(branch.get("big_list").expect("branch")));
    assert!(base
        .get("big_record")
        .expect("base")
        .ptr_eq(branch.get("big_record").expect("branch")));
}

#[test]
fn shared_bindings_resolve_shared_and_serde_parity() {
    let payload = SharedValue::from(Value::String("P".repeat(ONE_MIB)));
    let mut bindings = SharedBindings::new();
    assert!(bindings.is_empty());
    bindings.insert_shared("blob", payload.clone());
    bindings.insert("tag", Value::String("v1".into()));
    assert_eq!(bindings.len(), 2);

    let resolved_ref = bindings
        .resolve_shared(&Value::Reference("blob".into()))
        .expect("resolve direct reference");
    assert!(resolved_ref.ptr_eq(&payload));
    assert_eq!(payload.strong_count(), 3);

    let missing_err = bindings
        .resolve_shared(&Value::Reference("missing".into()))
        .expect_err("undefined reference must error");
    assert!(missing_err.to_string().contains("missing"));

    let composite = Value::Record(BTreeMap::from([(
        "tag".into(),
        Value::Reference("tag".into()),
    )]));
    assert_eq!(
        bindings.resolve(&composite).expect("resolve composite"),
        Value::Record(BTreeMap::from([("tag".into(), Value::String("v1".into()))]))
    );

    let owned = bindings.to_owned_values();
    let owned_json = serde_json::to_string(&owned).expect("serialize owned map");
    let shared_json = serde_json::to_string(&bindings).expect("serialize SharedBindings");
    assert_eq!(shared_json, owned_json);

    let decoded: SharedBindings = serde_json::from_str(&shared_json).expect("deserialize");
    assert_eq!(decoded, bindings);
    assert_eq!(decoded.to_owned_values(), owned);
}
