//! Reproduction probe for the index build allocation report.

use obj_core::{Collection, Error, Event, Path, Records, Settings, Visitor};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    hint::black_box,
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
    time::Instant,
};

/// Counts allocation traffic during a single-threaded build.
struct Count;
#[cfg(count)]
#[global_allocator]
static ALLOC: Count = Count;
static CALLS: AtomicUsize = AtomicUsize::new(0);
static BYTES: AtomicUsize = AtomicUsize::new(0);
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
fn grow(size: usize) {
    PEAK.fetch_max(LIVE.fetch_add(size, Relaxed) + size, Relaxed);
}
unsafe impl GlobalAlloc for Count {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        CALLS.fetch_add(1, Relaxed);
        BYTES.fetch_add(l.size(), Relaxed);
        grow(l.size());
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        LIVE.fetch_sub(l.size(), Relaxed);
        unsafe { System.dealloc(p, l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        CALLS.fetch_add(1, Relaxed);
        BYTES.fetch_add(n, Relaxed);
        LIVE.fetch_sub(l.size(), Relaxed);
        grow(n);
        unsafe { System.realloc(p, l, n) }
    }
}

fn main() {
    for case in ["repeated", "unique", "numeric", "fts"] {
        let rows: Vec<_> = (0..65536)
            .map(|i| match case {
                "numeric" => format!("{}", 100 + i % 4),
                "unique" => format!("field-{i:08}"),
                "repeated" => format!("field-{:08}", i % 4),
                _ => format!("Straße {i:08} river language field"),
            })
            .collect();
        let read = |s: &String, v: &mut Visitor<'_>| -> Result<(), Error> {
            v(if case == "numeric" {
                Event::Number(s)
            } else {
                Event::Text(s)
            })
        };
        for _ in 0..5 {
            let settings = Settings {
                fields: if case == "fts" {
                    vec![]
                } else {
                    vec![Path(vec![])]
                },
                auto_fts: case == "fts",
            };
            let start = LIVE.load(Relaxed);
            PEAK.store(start, Relaxed);
            CALLS.store(0, Relaxed);
            BYTES.store(0, Relaxed);
            let timer = Instant::now();
            let index =
                Collection::build_serial(Records::with_reader(&rows, &read), settings).unwrap();
            let micros = timer.elapsed().as_micros();
            black_box(&index);
            println!(
                "{case} {} {} {} {micros}",
                CALLS.load(Relaxed),
                BYTES.load(Relaxed),
                PEAK.load(Relaxed) - start
            );
        }
    }
}
