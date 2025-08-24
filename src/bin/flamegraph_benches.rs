use std::hint::black_box;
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

pub fn bench_string_clone() {
    println!("Running string_clone benchmark...");
    for _ in 0..100 {
        let clones: Vec<String> = TEST_STRINGS
            .iter()
            .map(|s| black_box(s.clone()))
            .collect();
        black_box(clones);
    }
    println!("Completed string_clone benchmark");
}

pub fn bench_interner_insert() {
    println!("Running interner_insert benchmark...");
    for _ in 0..100 {
        let interner = LockFreeInterner::with_capacity(4, 256);
        for s in TEST_STRINGS.iter() {
            black_box(interner.intern(black_box(s)));
        }
        black_box(interner);
    }
    println!("Completed interner_insert benchmark");
}

pub fn bench_interner_lookup() {
    println!("Running interner_lookup benchmark...");
    // Pre-populate interner
    let interner = LockFreeInterner::with_capacity(4, 256);
    for s in TEST_STRINGS.iter() {
        interner.intern(s);
    }

    for _ in 0..100 {
        for s in TEST_STRINGS.iter() {
            black_box(interner.get(black_box(s)));
        }
    }
    println!("Completed interner_lookup benchmark");
}

pub fn bench_interner_insert_and_lookup() {
    println!("Running interner_insert_and_lookup benchmark...");
    for _ in 0..100 {
        let interner = LockFreeInterner::with_capacity(4, 256);

        // Insert phase
        for s in TEST_STRINGS.iter() {
            black_box(interner.intern(black_box(s)));
        }

        // Lookup phase
        for s in TEST_STRINGS.iter() {
            black_box(interner.get(black_box(s)));
        }

        black_box(interner);
    }
    println!("Completed interner_insert_and_lookup benchmark");
}

pub fn bench_interner_deduplication() {
    println!("Running interner_deduplication benchmark...");
    for _ in 0..100 {
        let interner = LockFreeInterner::with_capacity(4, 256);

        // Insert duplicates multiple times
        for _ in 0..5 {
            for s in TEST_STRINGS.iter() {
                black_box(interner.intern(black_box(s)));
            }
        }

        black_box(interner);
    }
    println!("Completed interner_deduplication benchmark");
}

pub fn bench_string_resolve() {
    println!("Running string_resolve benchmark...");
    // Pre-populate interner and collect handles
    let interner = LockFreeInterner::with_capacity(4, 256);
    let handles: Vec<_> = TEST_STRINGS
        .iter()
        .map(|s| interner.intern(s))
        .collect();

    for _ in 0..100 {
        for &handle in handles.iter() {
            unsafe {
                black_box(interner.resolve(black_box(handle)));
            }
        }
    }
    println!("Completed string_resolve benchmark");
}

pub fn bench_memory_efficiency() {
    println!("Running memory_efficiency benchmark...");
    for _ in 0..100 {
        // Standard approach: Vec of owned strings
        let standard: Vec<String> = TEST_STRINGS.clone();

        // Interner approach: Vec of handles
        let interner = LockFreeInterner::with_capacity(4, 256);
        let interned: Vec<_> = TEST_STRINGS
            .iter()
            .map(|s| interner.intern(s))
            .collect();

        black_box((standard, interner, interned));
    }
    println!("Completed memory_efficiency benchmark");
}

pub fn bench_unique_vs_duplicate_insert_unique() {
    println!("Running unique_vs_duplicate_insert (unique) benchmark...");
    for _ in 0..100 {
        let interner = LockFreeInterner::with_capacity(4, 256);
        for s in UNIQUE_STRINGS.iter() {
            black_box(interner.intern(black_box(s)));
        }
        black_box(interner);
    }
    println!("Completed unique_vs_duplicate_insert (unique) benchmark");
}

pub fn bench_unique_vs_duplicate_insert_duplicate() {
    println!("Running unique_vs_duplicate_insert (duplicate) benchmark...");
    for _ in 0..100 {
        let interner = LockFreeInterner::with_capacity(4, 256);
        for s in TEST_STRINGS.iter() {
            black_box(interner.intern(black_box(s)));
        }
        black_box(interner);
    }
    println!("Completed unique_vs_duplicate_insert (duplicate) benchmark");
}

pub fn bench_different_capacities_small() {
    println!("Running different_capacities (1 page, 64 table) benchmark...");
    for _ in 0..100 {
        let interner = LockFreeInterner::with_capacity(1, 64);
        for s in TEST_STRINGS.iter() {
            black_box(interner.intern(black_box(s)));
        }
        black_box(interner);
    }
    println!("Completed different_capacities (small) benchmark");
}

pub fn bench_different_capacities_medium() {
    println!("Running different_capacities (2 pages, 128 table) benchmark...");
    for _ in 0..100 {
        let interner = LockFreeInterner::with_capacity(2, 128);
        for s in TEST_STRINGS.iter() {
            black_box(interner.intern(black_box(s)));
        }
        black_box(interner);
    }
    println!("Completed different_capacities (medium) benchmark");
}

pub fn bench_different_capacities_large() {
    println!("Running different_capacities (4 pages, 256 table) benchmark...");
    for _ in 0..100 {
        let interner = LockFreeInterner::with_capacity(4, 256);
        for s in TEST_STRINGS.iter() {
            black_box(interner.intern(black_box(s)));
        }
        black_box(interner);
    }
    println!("Completed different_capacities (large) benchmark");
}

pub fn bench_different_capacities_xlarge() {
    println!("Running different_capacities (8 pages, 512 table) benchmark...");
    for _ in 0..100 {
        let interner = LockFreeInterner::with_capacity(8, 512);
        for s in TEST_STRINGS.iter() {
            black_box(interner.intern(black_box(s)));
        }
        black_box(interner);
    }
    println!("Completed different_capacities (xlarge) benchmark");
}

pub fn bench_lookup_hits() {
    println!("Running lookup_hits benchmark...");
    let interner = LockFreeInterner::with_capacity(4, 256);
    // Insert only half the strings
    for (i, s) in TEST_STRINGS.iter().enumerate() {
        if i % 2 == 0 {
            interner.intern(s);
        }
    }

    for _ in 0..100 {
        for (i, s) in TEST_STRINGS.iter().enumerate() {
            if i % 2 == 0 {
                black_box(interner.get(black_box(s)));
            }
        }
    }
    println!("Completed lookup_hits benchmark");
}

pub fn bench_lookup_misses() {
    println!("Running lookup_misses benchmark...");
    let interner = LockFreeInterner::with_capacity(4, 256);
    // Insert only half the strings
    for (i, s) in TEST_STRINGS.iter().enumerate() {
        if i % 2 == 0 {
            interner.intern(s);
        }
    }

    for _ in 0..100 {
        for (i, s) in TEST_STRINGS.iter().enumerate() {
            if i % 2 == 1 {
                black_box(interner.get(black_box(s)));
            }
        }
    }
    println!("Completed lookup_misses benchmark");
}

pub fn print_test_data_stats() {
    let total_strings = TEST_STRINGS.len();
    let unique_strings = UNIQUE_STRINGS.len();
    let total_bytes: usize = TEST_STRINGS.iter().map(|s| s.len()).sum();
    let unique_bytes: usize = UNIQUE_STRINGS.iter().map(|s| s.len()).sum();
    let avg_len = total_bytes as f64 / total_strings as f64;

    // Test the actual page size being used
    let test_interner = LockFreeInterner::with_capacity(1, 64);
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

fn main() {
    // Print stats first
    print_test_data_stats();

    // Change this function call to run different benchmarks
    // Comment out all but one to profile that specific benchmark

    // bench_string_clone();
    bench_interner_insert();
    // bench_interner_lookup();
    // bench_interner_insert_and_lookup();
    // bench_interner_deduplication();
    // bench_string_resolve();
    // bench_memory_efficiency();
    // bench_unique_vs_duplicate_insert_unique();
    // bench_unique_vs_duplicate_insert_duplicate();
    // bench_different_capacities_small();
    // bench_different_capacities_medium();
    // bench_different_capacities_large();
    // bench_different_capacities_xlarge();
    // bench_lookup_hits();
    // bench_lookup_misses();
}
