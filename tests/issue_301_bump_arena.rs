use flow::runtime::{ArenaError, ArenaStr, RunArena, ScratchPool};

#[test]
fn bump_allocates_strings_and_bytes_simultaneously() {
    let mut arena = RunArena::with_max_bytes(4096);
    assert!(arena.is_empty());
    assert_eq!(arena.chunk_count(), 0);
    assert_eq!(arena.bytes_allocated(), 0);
    assert_eq!(arena.bytes_used(), 0);
    assert_eq!(arena.allocation_count(), 0);

    let s1 = arena.alloc_str("pipeline").unwrap();
    let b1 = arena.alloc_bytes(&[0, 1, 2, 255]).unwrap();
    let s2 = arena.alloc_str("validation").unwrap();
    let empty_s = arena.alloc_str("").unwrap();
    let empty_b = arena.alloc_bytes(&[]).unwrap();

    assert_eq!(arena.get_str(s1), "pipeline");
    assert_eq!(arena.get_bytes(b1), &[0, 1, 2, 255]);
    assert_eq!(arena.get_str(s2), "validation");
    assert_eq!(arena.get_str(empty_s), "");
    assert_eq!(arena.get_bytes(empty_b), &b""[..]);
    assert_eq!(s1.len(), "pipeline".len());
    assert_eq!(b1.len(), 4);
    assert!(empty_s.is_empty());
    assert!(empty_b.is_empty());
    assert_eq!(arena.get_bytes(s1.as_bytes()), b"pipeline");

    let expected_used = "pipeline".len() + 4 + "validation".len();
    assert_eq!(arena.bytes_used(), expected_used);
    assert_eq!(arena.allocation_count(), 5);
    assert_eq!(arena.chunk_count(), 1);
    assert!(arena.bytes_allocated() >= expected_used);
}

#[test]
fn intern_str_deduplicates_across_growth_and_rehashes() {
    let mut arena = RunArena::with_capacity(256, 64 * 1024);
    let mut first_handles: Vec<(String, ArenaStr)> = Vec::new();

    // Insert enough unique strings to force multiple open-addressing rehashes
    // and multiple chunk allocations.
    for i in 0..256 {
        let token = format!("field_name_{i:04}");
        let handle = arena.intern_str(&token).unwrap();
        first_handles.push((token, handle));
    }

    let used_after_unique = arena.bytes_used();
    let allocs_after_unique = arena.allocation_count();
    let chunks_after_unique = arena.chunk_count();
    assert_eq!(arena.intern_count(), 256);
    assert_eq!(arena.intern_hits(), 0);
    assert!(chunks_after_unique > 1);

    // Re-intern every string: must return identical handles without bumping
    // bytes_used, allocation_count, or chunk_count.
    for (token, expected) in &first_handles {
        let repeated = arena.intern_str(token).unwrap();
        assert_eq!(repeated, *expected);
        assert_eq!(arena.get_str(repeated), token.as_str());
    }

    assert_eq!(arena.bytes_used(), used_after_unique);
    assert_eq!(arena.allocation_count(), allocs_after_unique);
    assert_eq!(arena.chunk_count(), chunks_after_unique);
    assert_eq!(arena.intern_count(), 256);
    assert_eq!(arena.intern_hits(), 256);

    // Empty string interning is canonical and consumes no chunk bytes.
    let e1 = arena.intern_str("").unwrap();
    let e2 = arena.intern_str("").unwrap();
    assert_eq!(e1, e2);
    assert_eq!(arena.get_str(e1), "");
    assert_eq!(arena.bytes_used(), used_after_unique);
}

#[test]
fn reset_reuses_chunks_with_zero_extra_allocations_and_invalidates_stale_handles() {
    let mut arena = RunArena::with_capacity(64, 16 * 1024);

    let mut run1_handles = Vec::new();
    for i in 0..40 {
        let text = format!("stage_{i:02}_payload_data");
        run1_handles.push(arena.intern_str(&text).unwrap());
    }
    let chunks_run1 = arena.chunk_count();
    let allocated_run1 = arena.bytes_allocated();
    let used_run1 = arena.bytes_used();
    assert!(chunks_run1 > 1);

    // Reset clears logical state while retaining backing chunk capacity.
    arena.reset();
    assert!(arena.is_empty());
    assert_eq!(arena.bytes_used(), 0);
    assert_eq!(arena.allocation_count(), 0);
    assert_eq!(arena.intern_count(), 0);
    assert_eq!(arena.intern_hits(), 0);
    assert_eq!(arena.chunk_count(), chunks_run1);
    assert_eq!(arena.bytes_allocated(), allocated_run1);

    // Stale handles from the prior generation must not alias reused memory.
    for stale in &run1_handles {
        assert_eq!(arena.try_get_str(*stale), None);
        assert_eq!(arena.try_get_bytes(stale.as_bytes()), None);
    }

    // Second run with identical workload performs zero new chunk allocations.
    for i in 0..40 {
        let text = format!("stage_{i:02}_payload_data");
        let h = arena.intern_str(&text).unwrap();
        assert_eq!(arena.get_str(h), text.as_str());
        assert_ne!(h, run1_handles[i]);
    }
    assert_eq!(arena.chunk_count(), chunks_run1);
    assert_eq!(arena.bytes_allocated(), allocated_run1);
    assert_eq!(arena.bytes_used(), used_run1);
}

#[test]
fn max_bytes_guard_fails_closed_without_mutating_state() {
    // Zero-budget arena accepts empty values and rejects any non-empty input.
    let mut zero = RunArena::with_max_bytes(0);
    let s0 = zero.alloc_str("").unwrap();
    assert_eq!(zero.get_str(s0), "");
    let b0 = zero.alloc_bytes(&[]).unwrap();
    assert_eq!(zero.get_bytes(b0), &b""[..]);
    let i0 = zero.intern_str("").unwrap();
    assert_eq!(zero.get_str(i0), "");
    assert!(matches!(
        zero.alloc_str("a"),
        Err(ArenaError::CapacityExceeded {
            requested: 1,
            used: 0,
            max_bytes: 0,
        })
    ));
    assert!(matches!(
        zero.alloc_bytes(&[1]),
        Err(ArenaError::CapacityExceeded {
            requested: 1,
            used: 0,
            max_bytes: 0,
        })
    ));
    assert!(matches!(
        zero.intern_str("a"),
        Err(ArenaError::CapacityExceeded {
            requested: 1,
            used: 0,
            max_bytes: 0,
        })
    ));
    assert_eq!(zero.chunk_count(), 0);
    assert_eq!(zero.bytes_allocated(), 0);

    // Bounded arena enforces both logical max_bytes and backing chunk budget.
    let mut arena = RunArena::with_max_bytes(100);
    let first = arena.alloc_bytes(&[7u8; 60]).unwrap();
    let err = arena.alloc_bytes(&[9u8; 41]).unwrap_err();
    assert_eq!(
        err,
        ArenaError::CapacityExceeded {
            requested: 41,
            used: 60,
            max_bytes: 100,
        }
    );
    // Failed allocation must not corrupt existing data or stats.
    assert_eq!(arena.bytes_used(), 60);
    assert_eq!(arena.allocation_count(), 1);
    assert_eq!(arena.get_bytes(first), &[7u8; 60]);

    // Filling up to the exact limit succeeds.
    let tail = arena.alloc_bytes(&[3u8; 40]).unwrap();
    assert_eq!(arena.bytes_used(), 100);
    assert_eq!(arena.get_bytes(tail), &[3u8; 40]);

    // Rejected intern_str must not pollute the intern table.
    assert!(matches!(
        arena.intern_str("overflow"),
        Err(ArenaError::CapacityExceeded { .. })
    ));
    assert_eq!(arena.intern_count(), 0);

    // Fragmentation across small fixed chunks also fails closed instead of
    // exceeding max_bytes backing memory.
    let mut fragmented = RunArena::with_capacity(64, 128);
    let _a = fragmented.alloc_bytes(&[1u8; 50]).unwrap();
    let _b = fragmented.alloc_bytes(&[2u8; 50]).unwrap();
    assert_eq!(fragmented.bytes_allocated(), 128);
    assert!(matches!(
        fragmented.alloc_bytes(&[3u8; 20]),
        Err(ArenaError::ChunkBudgetExceeded {
            requested: 20,
            allocated: 128,
            max_bytes: 128,
        })
    ));
    assert!(fragmented.bytes_allocated() <= fragmented.max_bytes());
}

#[test]
fn realistic_parse_validation_workload_reduces_allocations_and_reuses_pool() {
    let keys = ["kind", "name", "command", "args", "cwd", "env", "timeout"];
    let mut pool = ScratchPool::with_chunk_bytes(2, 512, 64 * 1024);

    let mut steady_chunks = 0usize;
    let mut steady_allocated = 0usize;

    for run in 0..8 {
        let mut arena = pool.acquire();
        let mut parsed_pairs = Vec::new();
        let mut raw_bytes_seen = 0usize;

        // Simulate parsing 200 AST records per run with repeated field names
        // and transient validation payloads.
        for item in 0..200 {
            let key = keys[item % keys.len()];
            let key_handle = arena.intern_str(key).unwrap();
            let val = format!("val_{item}");
            raw_bytes_seen += key.len() + val.len();
            let val_handle = arena.alloc_str(&val).unwrap();
            parsed_pairs.push((key_handle, val_handle));
        }

        // Verify all transient slices stayed intact and deduplicated.
        for (item, (key_h, val_h)) in parsed_pairs.iter().enumerate() {
            assert_eq!(arena.get_str(*key_h), keys[item % keys.len()]);
            assert_eq!(arena.get_str(*val_h), format!("val_{item}"));
        }

        // Interning collapsed 200 key occurrences into just 7 unique copies.
        assert_eq!(arena.intern_count(), keys.len());
        assert_eq!(arena.intern_hits(), 200 - keys.len());
        assert!(arena.bytes_used() < raw_bytes_seen);
        // 200 values + 7 unique keys = 207 bump allocations (vs 400 individual heap strings).
        assert_eq!(arena.allocation_count(), 200 + keys.len());

        if run == 0 {
            steady_chunks = arena.chunk_count();
            steady_allocated = arena.bytes_allocated();
        } else {
            // Subsequent pooled runs reuse the exact same backing chunks.
            assert_eq!(arena.chunk_count(), steady_chunks);
            assert_eq!(arena.bytes_allocated(), steady_allocated);
        }

        pool.release(arena);
        assert_eq!(pool.retained_count(), 1);
    }

    // Pool caps retained arenas and drops extras or oversized arenas.
    let a = pool.acquire();
    let b = pool.acquire();
    let c = pool.acquire();
    let oversized = RunArena::with_max_bytes(128 * 1024);
    pool.release(a);
    pool.release(b);
    pool.release(c);
    pool.release(oversized);
    assert_eq!(pool.retained_count(), 2);
}

#[test]
fn handles_single_oversized_chunk_within_max_bytes() {
    let mut arena = RunArena::with_capacity(64, 16 * 1024);
    let payload = vec![0xABu8; 4096];
    let h = arena.alloc_bytes(&payload).unwrap();
    assert_eq!(arena.get_bytes(h), payload.as_slice());
    assert_eq!(arena.chunk_count(), 1);
    assert_eq!(arena.bytes_used(), 4096);
    assert!(arena.bytes_allocated() >= 4096);
    assert!(arena.bytes_allocated() <= arena.max_bytes());
}
