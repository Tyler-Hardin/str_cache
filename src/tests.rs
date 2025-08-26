use super::*;
use std::process::Command;
use std::sync::{Arc, Barrier};
use std::thread;

// Helper: count linked chunks in the arena.
fn count_chunks(arena: &StringArena) -> usize {
    let mut n = 0usize;
    let mut cur = arena.head;
    loop {
        n += 1;
        let c = unsafe { &*cur };
        let next = c.next.load(Ordering::Acquire);
        if next.is_null() {
            break;
        }
        cur = next;
    }
    n
}

// Helper: sum total capacity (bytes) across chunks.
fn total_chunk_bytes(arena: &StringArena) -> usize {
    let mut sum = 0usize;
    let mut cur = arena.head;
    loop {
        let c = unsafe { &*cur };
        sum += c.cap;
        let next = c.next.load(Ordering::Acquire);
        if next.is_null() {
            break;
        }
        cur = next;
    }
    sum
}

// Helper: count segments in the jagged table and collect capacities.
fn segment_caps(table: &JaggedTable) -> Vec<usize> {
    let mut caps = Vec::new();
    table.for_each_segment(|s| caps.push(s.cap));
    caps
}

#[test]
fn arena_basic_append_and_resolve_zero_copy() {
    let arena = StringArena::with_first_pages(1);
    let h1 = arena.append("hello".as_bytes());
    let h2 = arena.append("world".as_bytes());

    // Now we can use the handle directly via Deref
    let s1: &str = &*h1;
    let s2: &str = &*h2;
    assert_eq!(s1, "hello");
    assert_eq!(s2, "world");

    // Append duplicate and ensure pointer equality (same bytes region not guaranteed,
    // but interner would ensure dedup; here the arena only appends).
    let h3 = arena.append("hello".as_bytes());
    let s1: &str = &*h1;
    let s3: &str = &*h3;
    assert_eq!(s1, s3);
    // They are distinct copies in the arena (no dedupe at arena layer); ptrs differ.
    assert!(!std::ptr::eq(s1.as_ptr(), s3.as_ptr()));
}

#[test]
fn arena_grows_by_pages_rule_and_min_pages_for_large_string() {
    let arena = StringArena::with_first_pages(1);
    let ps = arena.page_sz;

    // Fill almost one page, then force growth with a write that doesn't fit.
    let big1 = vec![b'a'; ps - 8];
    let _ = arena.append(&big1);
    assert_eq!(count_chunks(&arena), 1);

    // This write won't fit into remaining few bytes -> triggers new chunk.
    let trigger = vec![b'b'; ps / 4];
    let _ = arena.append(&trigger);
    assert_eq!(count_chunks(&arena), 2);

    // Verify the second chunk pages == ceil(prev_pages*1.5) where prev_pages = 1 -> ceil(1.5)=2
    // Head chunk is 1 page; next should be 2 pages.
    let cur = arena.head;
    let c0 = unsafe { &*cur };
    assert_eq!(c0.cap / ps, 1);
    let c1_ptr = c0.next.load(Ordering::Acquire);
    let c1 = unsafe { &*c1_ptr };
    assert_eq!(c1.cap / ps, 2);

    // Now append a string larger than a single page to ensure min_pages override.
    let huge = vec![b'X'; ps * 3 + ps / 2]; // > 3 pages
    let h = arena.append(&huge);

    // The handle should point into a NEW chunk that is at least ceil(len/page_sz) pages.
    // Walk to tail chunk (last).
    let mut last = arena.head;
    loop {
        let n = unsafe { &*last }.next.load(Ordering::Acquire);
        if n.is_null() {
            break;
        }
        last = n;
    }
    let last_ref = unsafe { &*last };
    assert!(last_ref.cap >= huge.len());
    // And it should be >= 4 pages (since huge ~ 3.5 pages)
    assert!(last_ref.cap / ps >= 4);

    let s: &str = &*h;
    assert_eq!(s.as_bytes().len(), huge.len());
    // Sanity check contents.
    assert!(s.as_bytes().iter().all(|&b| b == b'X'));

    // Total capacity increased as expected.
    assert!(total_chunk_bytes(&arena) >= ps * (1 + 2 + 4));
}

#[test]
fn interner_basic_dedup_and_get() {
    let interner = StrCache::with_capacity(1 /* pages */, 64 /* first seg cap */);
    assert!(interner.get("alpha").is_none());

    let h1 = interner.intern("alpha");
    let h2 = interner.intern("alpha");
    let h3 = interner.get("alpha").expect("should exist after insert");

    let s1 = &*h1;
    let s2 = &*h2;
    let s3 = &*h3;
    assert_eq!(s1, "alpha");
    assert_eq!(s2, "alpha");
    assert!(std::ptr::eq(s1.as_ptr(), s2.as_ptr()));
    assert!(std::ptr::eq(s1.as_ptr(), s3.as_ptr()));

    // Different strings yield different pointers.
    let hb = interner.intern("beta");
    let sa = &*h1;
    let sb = &*hb;
    assert_ne!(sa.as_ptr(), sb.as_ptr());
}

#[test]
fn interner_grows_segments_without_rehashing() {
    let interner = StrCache::with_capacity(1 /* pages */, 8 /* tiny first seg */);

    // Insert enough distinct keys to force multiple segment appends.
    #[cfg(not(miri))]
    let num_keys = 200usize;
    #[cfg(miri)]
    let num_keys = 20usize;

    for i in 0..num_keys {
        let s = format!("key-{i:04}");
        interner.intern(&s);
    }

    let caps = segment_caps(&interner.table);
    assert!(
        caps.len() >= 2,
        "expected multiple segments, got {:?}",
        caps
    );

    // Growth rule: new cap >= ceil(prev*1.5) rounded to next power-of-two.
    for w in caps.windows(2) {
        let prev = w[0];
        let need = (prev * 3 + 1) / 2;
        let expected = need.next_power_of_two();
        assert!(
            w[1] >= expected,
            "segment growth cap {} -> {} should be >= {}",
            prev,
            w[1],
            expected
        );
    }

    // Verify all keys are still resolvable.
    for i in 0..num_keys {
        let s = format!("key-{i:04}");
        let h = interner.get(&s);
        assert!(h.is_some(), "missing {}", s);
    }
}

#[test]
fn interner_concurrent_intern_dedup() {
    let interner = Arc::new(StrCache::with_capacity(1, 64));
    // We’ll have many threads insert the same small set of strings.
    #[cfg(not(miri))]
    let (num_keys, repeats, n_threads) = (50, 200, 8);
    #[cfg(miri)]
    let (num_keys, repeats, n_threads) = (5, 10, 2);

    let keys: Vec<String> = (0..num_keys).map(|i| format!("K{i}")).collect();
    let barrier = Arc::new(Barrier::new(n_threads));
    let mut handles = Vec::new();
    for _t in 0..n_threads {
        let it = interner.clone();
        let ks = keys.clone();
        let b = barrier.clone();
        handles.push(thread::spawn(move || {
            b.wait();
            for _ in 0..repeats {
                for k in &ks {
                    let _ = it.intern(k);
                }
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    // After concurrent inserts, ensure dedup worked: same pointer for identical keys.
    for k in &keys {
        let h1 = interner.intern(k);
        let h2 = interner.get(k).unwrap();
        let s1 = &*h1;
        let s2 = &*h2;
        assert!(
            std::ptr::eq(s1.as_ptr(), s2.as_ptr()),
            "pointer mismatch for {k}"
        );
    }

    // Also validate that we can still resolve a bunch of keys.
    for k in &keys {
        assert!(interner.get(k).is_some());
    }
}

#[test]
fn interner_concurrent_mix_get_and_insert() {
    let interner = Arc::new(StrCache::with_capacity(1, 32));

    #[cfg(not(miri))]
    let (producers, consumers) = (4usize, 4usize);
    #[cfg(miri)]
    let (producers, consumers) = (2usize, 2usize);
    let total = producers + consumers;
    let barrier = Arc::new(Barrier::new(total));

    let mut producer_ths = Vec::new();
    let mut consumer_ths = Vec::new();

    // Producers continuously insert keys
    for p in 0..producers {
        let it = interner.clone();
        let b = barrier.clone();
        producer_ths.push(thread::spawn(move || {
            b.wait();
            #[cfg(not(miri))]
            let num_ops = 500usize;
            #[cfg(miri)]
            let num_ops = 50usize;

            for i in 0..num_ops {
                let s = format!("P{p}-{}", i % 200);
                it.intern(&s);
            }
        }));
    }

    // Consumers repeatedly get keys (some may not exist yet on first attempts)
    for _c in 0..consumers {
        let it = interner.clone();
        let b = barrier.clone();
        consumer_ths.push(thread::spawn(move || {
            b.wait();
            let mut hits = 0usize;
            #[cfg(not(miri))]
            let num_ops = 500usize;
            #[cfg(miri)]
            let num_ops = 50usize;

            for i in 0..num_ops {
                let s = format!("P{}-{}", i % producers, i % 200);
                if it.get(&s).is_some() {
                    hits += 1;
                }
            }
            hits
        }));
    }

    // Join producers
    for h in producer_ths {
        h.join().unwrap();
    }

    // Join consumers and count hits
    let mut consumer_hits = 0usize;
    for h in consumer_ths {
        consumer_hits += h.join().unwrap();
    }
    // Should see a non-zero number of hits.
    assert!(consumer_hits > 0);
}

#[test]
fn jagged_table_segment_append_api_behavior() {
    // Directly exercise JaggedTable growth rule with a tiny initial capacity.
    let jt = JaggedTable::with_capacity_pow2(4);
    let caps0 = segment_caps(&jt);
    assert_eq!(caps0, vec![4]);

    // Append a few segments explicitly and check rule.
    jt.append_segment();
    jt.append_segment();
    let caps = segment_caps(&jt);
    assert!(caps.len() >= 3);
    for w in caps.windows(2) {
        let prev = w[0];
        let need = (prev * 3 + 1) / 2;
        let expected = need.next_power_of_two();
        assert!(w[1] >= expected);
    }
}

#[test]
fn arena_handles_are_stable() {
    let interner = StrCache::with_capacity(1, 32);
    let h1 = interner.intern("stable");
    let h2 = interner.intern("stable");
    // Handles themselves should compare equal by content resolution and also produce
    // the same pointer upon resolve.
    let s1 = &*h1;
    let s2 = &*h2;
    assert!(std::ptr::eq(s1.as_ptr(), s2.as_ptr()));
}

#[test]
fn long_strings_across_many_segments() {
    let interner = StrCache::with_capacity(1, 8);
    // Insert many long-ish strings to exercise both arena chunk growth and table growth.
    #[cfg(not(miri))]
    let (base_size, num_strings) = (10_000, 150);
    #[cfg(miri)]
    let (base_size, num_strings) = (100, 15);

    let base = "x".repeat(base_size);
    for i in 0..num_strings {
        let s = format!("{}-{i}", base);
        interner.intern(&s);
    }
    // Expect multiple chunks and multiple segments.
    assert!(count_chunks(&interner.arena) >= 2);
    assert!(segment_caps(&interner.table).len() >= 2);
}

// Helper function to get current process memory usage in bytes
fn get_memory_usage() -> Option<u64> {
    let output = Command::new("ps")
        .arg("-o")
        .arg("rss=")
        .arg("-p")
        .arg(&std::process::id().to_string())
        .output()
        .ok()?;

    let rss_str = String::from_utf8_lossy(&output.stdout);
    let rss_kb = rss_str.trim().parse::<u64>().ok()?;
    Some(rss_kb * 1024) // Convert KB to bytes
}

#[test]
fn interner_memory_cleanup_on_drop() {
    // Skip this test on platforms where process memory measurement isn't reliable
    // Also skip under Miri since it doesn't support external process execution
    if cfg!(windows) || cfg!(miri) || get_memory_usage().is_none() {
        return;
    }

    let _initial_memory = get_memory_usage().unwrap_or(0);

    // Test with multiple iterations to ensure memory is properly freed each time
    for iteration in 1..=3 {
        let memory_before = get_memory_usage().unwrap_or(0);

        {
            // Create interner in a scope so it definitely goes out of scope
            let interner = StrCache::with_capacity(8, 1024);

            // Add a significant amount of data that would show leaks
            #[cfg(not(miri))]
            let num_strings = 5000;
            #[cfg(miri)]
            let num_strings = 50;

            for i in 0..num_strings {
                interner.intern(&format!("test_string_{}", i));
                interner.intern(&format!("another_string_{}", i));
                interner.intern(&format!("yet_another_{}", i));
            }

            // Verify the interner is actually working
            assert!(interner.get("test_string_0").is_some());
            assert!(interner.get("test_string_999").is_some() || num_strings <= 999);

            // Force some growth by adding long strings
            let long_string = "x".repeat(1000);
            for i in 0..100.min(num_strings / 10) {
                interner.intern(&format!("{}_long_{}", long_string, i));
            }

            // Interner should be dropped here when it goes out of scope
        }

        // Give the system a moment to update memory stats
        std::thread::sleep(std::time::Duration::from_millis(50));

        let memory_after = get_memory_usage().unwrap_or(0);

        // Allow for reasonable growth due to heap fragmentation and test overhead
        // But detect significant leaks (more than 2MB per iteration)
        let max_acceptable_growth = 2 * 1024 * 1024; // 2MB
        let memory_increase = memory_after.saturating_sub(memory_before);

        // On the first iteration, some memory growth is normal due to allocator overhead
        // On subsequent iterations, we should see much less growth if memory is being freed
        let acceptable_growth = if iteration == 1 {
            max_acceptable_growth * 2 // More lenient on first iteration
        } else {
            max_acceptable_growth / 2 // Stricter on subsequent iterations
        };

        assert!(
            memory_increase < acceptable_growth,
            "Iteration {}: Memory increase of {} bytes exceeds acceptable limit of {} bytes. \
             This suggests a memory leak in Drop implementations.",
            iteration,
            memory_increase,
            acceptable_growth
        );
    }

    // Final check: total memory growth should be reasonable
    let final_memory = get_memory_usage().unwrap_or(0);
    let total_growth = final_memory.saturating_sub(_initial_memory);
    let max_total_growth = 5 * 1024 * 1024; // 5MB total

    assert!(
        total_growth < max_total_growth,
        "Total memory growth of {} bytes exceeds maximum acceptable growth of {} bytes. \
         This indicates significant memory leaks.",
        total_growth,
        max_total_growth
    );
}

#[test]
fn arena_memory_cleanup_on_drop() {
    // Skip this test on platforms where process memory measurement isn't reliable
    // Also skip under Miri since it doesn't support external process execution
    if cfg!(windows) || cfg!(miri) || get_memory_usage().is_none() {
        return;
    }

    let _initial_memory = get_memory_usage().unwrap_or(0);

    // Test StringArena alone without the interner wrapper
    for iteration in 1..=3 {
        let memory_before = get_memory_usage().unwrap_or(0);

        {
            let arena = StringArena::with_first_pages(4);

            #[cfg(not(miri))]
            let num_strings = 2000;
            #[cfg(miri)]
            let num_strings = 20;

            // Add strings to force multiple chunk allocations
            for i in 0..num_strings {
                arena.append(format!("arena_test_string_{}", i).as_bytes());
            }

            // Add some large strings to force chunk growth
            let large_string = "y".repeat(5000);
            for i in 0..10 {
                arena.append(format!("{}_large_{}", large_string, i).as_bytes());
            }

            // Verify we got multiple chunks
            assert!(
                count_chunks(&arena) >= 2,
                "Expected multiple chunks for growth test"
            );

            // Arena should be dropped here
        }

        std::thread::sleep(std::time::Duration::from_millis(50));

        let memory_after = get_memory_usage().unwrap_or(0);
        let memory_increase = memory_after.saturating_sub(memory_before);

        let acceptable_growth = if iteration == 1 {
            2 * 1024 * 1024 // 2MB for first iteration
        } else {
            1024 * 1024 // 1MB for subsequent iterations
        };

        assert!(
            memory_increase < acceptable_growth,
            "Arena iteration {}: Memory increase of {} bytes exceeds acceptable limit of {} bytes.",
            iteration,
            memory_increase,
            acceptable_growth
        );
    }
}

#[test]
fn str_handle_equality_comparison_efficiency() {
    let interner = StrCache::with_capacity(1, 64);

    // Test pointer equality fast path
    let h1 = interner.intern("hello");
    let h2 = interner.intern("hello"); // Should be same pointer due to deduplication

    assert_eq!(h1, h2);
    // Verify they are actually the same pointer (fast path)
    assert_eq!(h1.as_ptr(), h2.as_ptr());

    // Test content equality slow path with different arena contents
    // (This is harder to trigger in a real interner since dedup should work,
    // but we can simulate by creating handles from different sources)
    let arena1 = StringArena::with_first_pages(1);
    let arena2 = StringArena::with_first_pages(1);

    let h3 = arena1.append("world".as_bytes());
    let h4 = arena2.append("world".as_bytes());

    // Different pointers but same content
    assert_ne!(h3.as_ptr(), h4.as_ptr());
    assert_eq!(h3, h4); // Should still compare equal via content comparison

    // Different content should not be equal
    let h5 = arena1.append("different".as_bytes());
    assert_ne!(h3, h5);
}

#[test]
fn str_handle_ordering_comparison() {
    let interner = StrCache::with_capacity(1, 64);

    let h_apple = interner.intern("apple");
    let h_banana = interner.intern("banana");
    let h_cherry = interner.intern("cherry");
    let h_apple2 = interner.intern("apple");

    // Test self equality (pointer equality fast path)
    assert_eq!(h_apple.cmp(&h_apple2), std::cmp::Ordering::Equal);

    // Test lexicographical ordering
    assert_eq!(h_apple.cmp(&h_banana), std::cmp::Ordering::Less);
    assert_eq!(h_banana.cmp(&h_apple), std::cmp::Ordering::Greater);
    assert_eq!(h_banana.cmp(&h_cherry), std::cmp::Ordering::Less);
    assert_eq!(h_cherry.cmp(&h_banana), std::cmp::Ordering::Greater);

    // Test with vector sorting
    let mut handles = vec![h_cherry, h_apple, h_banana];
    handles.sort();

    // Should be sorted lexicographically
    assert_eq!(&*handles[0], "apple");
    assert_eq!(&*handles[1], "banana");
    assert_eq!(&*handles[2], "cherry");
}

#[test]
fn str_handle_hash_consistency() {
    use std::collections::HashMap;
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let interner = StrCache::with_capacity(1, 64);

    let h1 = interner.intern("test");
    let h2 = interner.intern("test");

    // Same handles should hash to same value
    let mut hasher1 = DefaultHasher::new();
    let mut hasher2 = DefaultHasher::new();
    h1.hash(&mut hasher1);
    h2.hash(&mut hasher2);
    assert_eq!(hasher1.finish(), hasher2.finish());

    // Should work as HashMap keys
    let mut map = HashMap::new();
    map.insert(h1, "value1");
    map.insert(h2, "value2"); // Should update, not insert new
    assert_eq!(map.len(), 1);
    assert_eq!(map.get(&h1), Some(&"value2"));
    assert_eq!(map.get(&h2), Some(&"value2"));

    // Different strings should have different hashes (usually)
    let h3 = interner.intern("different");
    let mut hasher3 = DefaultHasher::new();
    h3.hash(&mut hasher3);
    let hash3 = hasher3.finish();

    // While hash collisions are possible, for different strings it's very unlikely
    assert_ne!(hasher1.finish(), hash3);
}

#[test]
fn str_handle_comparison_with_deref() {
    let interner = StrCache::with_capacity(1, 64);

    let h1 = interner.intern("hello");
    let h2 = interner.intern("world");

    // Test that handle comparison matches string comparison
    let s1: &str = &*h1;
    let s2: &str = &*h2;

    assert_eq!(h1.cmp(&h2), s1.cmp(s2));
    assert_eq!(h1 == h2, s1 == s2);
    assert_eq!(h1 < h2, s1 < s2);
    assert_eq!(h1 > h2, s1 > s2);
}

#[test]
fn global_api_basic_usage() {
    use crate::{get, intern};

    // Test basic interning
    let h1 = intern("hello");
    let h2 = intern("hello"); // Should be same handle
    assert_eq!(h1, h2);
    assert_eq!(h1.as_ptr(), h2.as_ptr()); // Should be pointer-equal

    // Test deref to get string
    assert_eq!(&*h1, "hello");
    assert_eq!(&*h2, "hello");

    // Test get with existing string
    assert_eq!(get("hello"), Some(h1));

    // Test get with non-existing string
    assert_eq!(get("not-found"), None);

    // Test different strings
    let h3 = intern("world");
    assert_ne!(h1, h3);
    assert_ne!(h1.as_ptr(), h3.as_ptr());

    assert_eq!(&*h3, "world");
}

#[test]
fn global_api_concurrent_usage() {
    use crate::{get, intern};
    use std::sync::{Arc, Barrier};
    use std::thread;

    // Test concurrent usage of global API
    #[cfg(not(miri))]
    let n_threads = 8;
    #[cfg(miri)]
    let n_threads = 2;

    let barrier = Arc::new(Barrier::new(n_threads));
    let mut handles = Vec::new();

    for t in 0..n_threads {
        let b = barrier.clone();
        handles.push(thread::spawn(move || {
            b.wait();

            let test_strings = [
                format!("thread-{}", t),
                "shared-string".to_string(),
                format!("data-{}", t % 3),
            ];

            let mut thread_handles = Vec::new();
            for s in &test_strings {
                thread_handles.push(intern(s));
            }

            // Verify we can access all handles via deref
            for (i, &h) in thread_handles.iter().enumerate() {
                assert_eq!(&*h, test_strings[i]);
            }

            thread_handles
        }));
    }

    // Collect all handles from all threads
    let mut all_handles = Vec::new();
    for h in handles {
        all_handles.extend(h.join().unwrap());
    }

    // Verify all handles are still valid
    for h in all_handles {
        let s = &*h;
        // Should be able to get the same handle again
        assert_eq!(get(s), Some(h));
    }
}
