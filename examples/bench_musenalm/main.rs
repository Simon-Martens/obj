//! Release benchmark over the checked-in Musenalm JSON records.

mod fixture;
mod measure;
mod workload;

use std::{env, error::Error, io, path::Path, time::Instant};

use obj::Settings;
use serde_json::json;

use fixture::Fixture;
use measure::Sink;

fn main() -> Result<(), Box<dyn Error>> {
    if env::args().skip(1).collect::<Vec<_>>() != ["quick"] {
        return Err(io::Error::other("usage: bench_musenalm quick").into());
    }

    let started = Instant::now();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/musenalm/data");
    let fixture = Fixture::load(&root, 512)?;
    let load_ns = started.elapsed().as_nanos();
    let started = Instant::now();
    let collections = fixture.build(|name| Settings {
        auto_fts: false,
        fields: workload::fields(name),
    })?;
    let build_ns = started.elapsed().as_nanos();

    let mut queries = Vec::new();
    for case in workload::cases() {
        let mut measurements = Vec::new();
        for sink in [Sink::Search, Sink::Delivery] {
            let sample = measure::run(&fixture, &collections, &case, sink)?;
            measurements.push(sample.json(sink));
        }
        queries.push(json!({"case": case.name, "measurements": measurements}));
    }

    let report = json!({
        "profile": "quick",
        "load_ns": load_ns,
        "build_ns": build_ns,
        "corpus": fixture.identity(),
        "queries": queries,
    });
    serde_json::to_writer_pretty(io::stdout().lock(), &report)?;
    println!();
    Ok(())
}
