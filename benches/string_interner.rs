use criterion::{black_box, criterion_group, criterion_main, Criterion};
use rand::prelude::*;
use std::sync::LazyLock;
use std::collections::HashSet;
use str_cache::LockFreeInterner;

// Generate test data once and reuse across all benchmarks
static TEST_STRINGS: LazyLock<Vec<String>> = LazyLock::new(|| {
    let mut rng = StdRng::seed_from_u64(42); // Fixed seed for reproducibility
    let mut strings = Vec::with_capacity(10_000);

    // ASCII printable characters (space through ~)
    let chars: Vec<char> = (32u8..=126u8).map(|b| b as char).collect();

    for _ in 0..10_000 {
        let len = rng.gen_range(3..=6);
        let string: String = (0..len)
            .map(|_| chars[rng.gen_range(0..chars.len())])
            .collect();
        strings.push(string);
    }

    strings
});

// Unique strings subset for deduplication testing
static UNIQUE_STRINGS: LazyLock<Vec<String>> = LazyLock::new(|| {
    let mut unique: HashSet<String> = HashSet::new();
    let mut result = Vec::new();

    for s in TEST_STRINGS.iter() {
        if unique.insert(s.clone()) {
            result.push(s.clone());
        }
    }

    result
});

fn bench_string_clone(c: &mut Criterion) {
    c.bench_function("string_clone_10k", |b| {
        b.iter(|| {
            let clones: Vec<String> = TEST_STRINGS
                .iter()
                .map(|s| black_box(s.clone()))
                .collect();
            black_box(clones)
        })
    });
}

fn bench_interner_insert(c: &mut Criterion) {
    c.bench_function("interner_insert_10k", |b| {
        b.iter_batched(
            // Setup: create fresh interner (not timed)
            || LockFreeInterner::new(),
            // Benchmark: only insertion operations (timed)
            |interner| {
                for s in TEST_STRINGS.iter() {
                    black_box(interner.intern(black_box(s)));
                }
                black_box(interner)
            },
            criterion::BatchSize::SmallInput
        )
    });
}

fn bench_interner_lookup(c: &mut Criterion) {
    // Pre-populate interner
    let interner = LockFreeInterner::new();
    for s in TEST_STRINGS.iter() {
        interner.intern(s);
    }

    c.bench_function("interner_lookup_10k", |b| {
        b.iter(|| {
            for s in TEST_STRINGS.iter() {
                black_box(interner.get(black_box(s)));
            }
        })
    });
}

fn bench_interner_insert_and_lookup(c: &mut Criterion) {
    c.bench_function("interner_insert_and_lookup_10k", |b| {
        b.iter(|| {
            let interner = LockFreeInterner::new();

            // Insert phase
            for s in TEST_STRINGS.iter() {
                black_box(interner.intern(black_box(s)));
            }

            // Lookup phase
            for s in TEST_STRINGS.iter() {
                black_box(interner.get(black_box(s)));
            }

            black_box(interner)
        })
    });
}

fn bench_interner_deduplication(c: &mut Criterion) {
    c.bench_function("interner_deduplication_efficiency", |b| {
        b.iter_batched(
            // Setup: create fresh interner (not timed)
            || LockFreeInterner::new(),
            // Benchmark: only deduplication operations (timed)
            |interner| {
                // Insert duplicates multiple times
                for _ in 0..5 {
                    for s in TEST_STRINGS.iter() {
                        black_box(interner.intern(black_box(s)));
                    }
                }
                black_box(interner)
            },
            criterion::BatchSize::SmallInput
        )
    });
}

fn bench_string_resolve(c: &mut Criterion) {
    // Pre-populate interner and collect handles
    let interner = LockFreeInterner::new();
    let handles: Vec<_> = TEST_STRINGS
        .iter()
        .map(|s| interner.intern(s))
        .collect();

    c.bench_function("interner_resolve_10k", |b| {
        b.iter(|| {
            for &handle in handles.iter() {
                unsafe {
                    black_box(interner.resolve(black_box(handle)));
                }
            }
        })
    });
}

fn bench_memory_efficiency(c: &mut Criterion) {
    c.bench_function("memory_efficiency_comparison", |b| {
        b.iter(|| {
            // Standard approach: Vec of owned strings
            let standard: Vec<String> = TEST_STRINGS.clone();

            // Interner approach: Vec of handles
            let interner = LockFreeInterner::new();
            let interned: Vec<_> = TEST_STRINGS
                .iter()
                .map(|s| interner.intern(s))
                .collect();

            black_box((standard, interner, interned))
        })
    });
}

fn bench_unique_vs_duplicate_insert(c: &mut Criterion) {
    let mut group = c.benchmark_group("insert_patterns");

    // Benchmark inserting unique strings
    group.bench_function("unique_strings", |b| {
        b.iter_batched(
            || LockFreeInterner::new(),
            |interner| {
                for s in UNIQUE_STRINGS.iter() {
                    black_box(interner.intern(black_box(s)));
                }
                black_box(interner)
            },
            criterion::BatchSize::SmallInput
        )
    });

    // Benchmark inserting many duplicates
    group.bench_function("duplicate_strings", |b| {
        b.iter_batched(
            || LockFreeInterner::new(),
            |interner| {
                for s in TEST_STRINGS.iter() {
                    black_box(interner.intern(black_box(s)));
                }
                black_box(interner)
            },
            criterion::BatchSize::SmallInput
        )
    });

    group.finish();
}

fn bench_different_capacities(c: &mut Criterion) {
    let mut group = c.benchmark_group("initial_capacity");

    for pages in &[1, 2, 4, 8, 16, 32, 64, 128, 256] {
        let pages = *pages;
        let table_cap = pages * 256;
        group.bench_with_input(
            format!("pages_{}_table_{}", pages, table_cap),
            &(pages, table_cap),
            |b, &(p, t)| {
                b.iter_batched(
                    || LockFreeInterner::with_capacity(p, t),
                    |interner| {
                        for s in TEST_STRINGS.iter() {
                            black_box(interner.intern(black_box(s)));
                        }
                        black_box(interner)
                    },
                    criterion::BatchSize::SmallInput
                )
            },
        );
    }

    group.finish();
}

fn bench_lookup_miss_vs_hit(c: &mut Criterion) {
    let interner = LockFreeInterner::new();
    // Insert only half the strings
    for (i, s) in TEST_STRINGS.iter().enumerate() {
        if i % 2 == 0 {
            interner.intern(s);
        }
    }

    let mut group = c.benchmark_group("lookup_patterns");

    // Lookup hits (strings that exist)
    group.bench_function("lookup_hits", |b| {
        b.iter(|| {
            for (i, s) in TEST_STRINGS.iter().enumerate() {
                if i % 2 == 0 {
                    black_box(interner.get(black_box(s)));
                }
            }
        })
    });

    // Lookup misses (strings that don't exist)
    group.bench_function("lookup_misses", |b| {
        b.iter(|| {
            for (i, s) in TEST_STRINGS.iter().enumerate() {
                if i % 2 == 1 {
                    black_box(interner.get(black_box(s)));
                }
            }
        })
    });

    group.finish();
}

// Print test data statistics for debugging
fn print_test_data_stats() {
    let total_strings = TEST_STRINGS.len();
    let unique_strings = UNIQUE_STRINGS.len();
    let total_bytes: usize = TEST_STRINGS.iter().map(|s| s.len()).sum();
    let unique_bytes: usize = UNIQUE_STRINGS.iter().map(|s| s.len()).sum();
    let avg_len = total_bytes as f64 / total_strings as f64;

    // Test the actual page size being used
    let test_interner = LockFreeInterner::new();
    let page_sz = test_interner.page_size();

    println!("=== Test Data Statistics ===");
    println!("Total strings: {}", total_strings);
    println!("Unique strings: {} ({:.1}% deduplication)",
             unique_strings,
             (total_strings - unique_strings) as f64 / total_strings as f64 * 100.0);
    println!("Total bytes: {}", total_bytes);
    println!("Unique bytes: {}", unique_bytes);
    println!("Average string length: {:.2}", avg_len);
    println!("Duplicate ratio: {:.1}x", total_strings as f64 / unique_strings as f64);
    println!("Page size being used: {} bytes", page_sz);
    println!("Config: {}", if page_sz == 64 { "MIRI (small)" } else { "FULL SIZE (normal)" });
    println!("==============================\n");
}

fn bench_print_stats(c: &mut Criterion) {
    print_test_data_stats();
    c.bench_function("test_data_stats", |b| b.iter(|| {}));
}

criterion_group!(
    benches,
    bench_print_stats,
    bench_string_clone,
    bench_interner_insert,
    bench_interner_lookup,
    bench_interner_insert_and_lookup,
    bench_interner_deduplication,
    bench_string_resolve,
    bench_memory_efficiency,
    bench_unique_vs_duplicate_insert,
    bench_different_capacities,
    bench_lookup_miss_vs_hit
);

criterion_main!(benches);
