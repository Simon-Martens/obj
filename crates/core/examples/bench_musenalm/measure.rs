use std::{error::Error, io, time::Instant};

use obj_core::{Collection, QuerySummary};
use serde_json::{Value, json};

use crate::{
    check::Verified,
    fixture::{Digest, Fixture},
    report,
    workload::Case,
};

#[derive(Clone, Copy)]
enum Sink {
    Search,
    Delivery,
}

impl Sink {
    fn name(self) -> &'static str {
        match self {
            Self::Search => "search",
            Self::Delivery => "delivery",
        }
    }
}

/// Observed work for one execution through a benchmark sink.
struct Sample {
    elapsed_ns: u128,
    first_hit_ns: Option<u128>,
    total: u64,
    emitted: u64,
    digest: Digest,
    bytes: u64,
}

impl Sample {
    fn json(&self, repetition: usize) -> Value {
        json!({
            "repetition": repetition,
            "elapsed_ms": report::milliseconds(self.elapsed_ns),
            "first_hit_ms": self.first_hit_ns.map(report::milliseconds),
            "total": self.total,
            "emitted": self.emitted,
            "ordinal_checksum": self.digest.hex(),
            "bytes": self.bytes,
        })
    }
}

fn run(
    fixture: &Fixture,
    collections: &[Collection<'_, serde_json::Value>],
    case: &Case,
    sink: Sink,
) -> Result<Sample, Box<dyn Error>> {
    assert_eq!(fixture.collections.len(), collections.len());
    let mut bytes = CountingWriter(0);
    let mut digest = Digest::new();
    let mut total = 0;
    let mut emitted = 0;
    let mut first_hit_ns = None;
    let started = Instant::now();
    for (index, (input, collection)) in fixture.collections.iter().zip(collections).enumerate() {
        if !case.includes(input.name) {
            continue;
        }
        let summary = collection.execute(&case.query, |hit| {
            if first_hit_ns.is_none() {
                first_hit_ns = Some(started.elapsed().as_nanos());
            }
            digest.word(index as u64);
            digest.word(hit.ordinal);
            if matches!(sink, Sink::Delivery) {
                serde_json::to_writer(&mut bytes, hit.record)?;
            }
            Ok::<_, serde_json::Error>(())
        })?;
        total += summary.total;
        emitted += summary.emitted;
    }
    let elapsed_ns = started.elapsed().as_nanos();
    Ok(Sample {
        elapsed_ns,
        first_hit_ns,
        total,
        emitted,
        digest,
        bytes: bytes.0,
    })
}

const QUERY_REPETITIONS: usize = 5;

pub(crate) fn queries(
    fixture: &Fixture,
    indexed: &[Collection<'_, serde_json::Value>],
    scans: &[Collection<'_, serde_json::Value>],
    cases: &[Case],
    checked: &[Verified],
) -> Result<Vec<Value>, Box<dyn Error>> {
    assert_eq!(cases.len(), checked.len());
    cases
        .iter()
        .zip(checked)
        .map(|(case, verified)| {
            let mut groups = Vec::new();
            for (mode, collections) in [("indexed", indexed), ("scan", scans)] {
                for sink in [Sink::Search, Sink::Delivery] {
                    let samples = repetitions(fixture, collections, case, sink, verified)?;
                    groups.push(json!({"mode": mode, "sink": sink.name(), "timings": samples}));
                }
            }
            if groups[1]["timings"]["warmup"]["bytes"] != groups[3]["timings"]["warmup"]["bytes"] {
                return Err(
                    io::Error::other(format!("{} delivery byte counts differ", case.name)).into(),
                );
            }
            Ok(json!({
                "case": case.name,
                "request": report::request(&case.query),
                "expected_full_count": case.expected_full(),
                "diagnostics": verified.diagnostics,
                "measurements": groups,
            }))
        })
        .collect()
}

fn repetitions(
    fixture: &Fixture,
    collections: &[Collection<'_, serde_json::Value>],
    case: &Case,
    sink: Sink,
    verified: &Verified,
) -> Result<Value, Box<dyn Error>> {
    let warmup = run(fixture, collections, case, sink)?;
    let mut times = [0; QUERY_REPETITIONS];
    let mut samples = Vec::with_capacity(QUERY_REPETITIONS);
    for (index, elapsed) in times.iter_mut().enumerate() {
        let sample = run(fixture, collections, case, sink)?;
        if sample.bytes != warmup.bytes {
            return Err(io::Error::other(format!("{} delivery bytes changed", case.name)).into());
        }
        verify_sample(&sample, case, verified)?;
        *elapsed = sample.elapsed_ns;
        samples.push(sample.json(index + 1));
    }
    verify_sample(&warmup, case, verified)?;
    Ok(json!({
        "warmup": warmup.json(0),
        "samples": samples,
        "median_ms": report::milliseconds(median(times)),
    }))
}

fn verify_sample(sample: &Sample, case: &Case, verified: &Verified) -> io::Result<()> {
    let summary = QuerySummary {
        total: sample.total,
        emitted: sample.emitted,
    };
    if summary != verified.summary || sample.digest != verified.checksum {
        return Err(io::Error::other(format!(
            "{} measured rows disagree with the verified ordered page",
            case.name
        )));
    }
    Ok(())
}

pub(crate) fn median<const COUNT: usize>(mut samples: [u128; COUNT]) -> u128 {
    assert!(COUNT > 0);
    samples.sort_unstable();
    samples[COUNT / 2]
}

/// A serialization destination that measures bytes without retaining the output.
struct CountingWriter(u64);

impl io::Write for CountingWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self
            .0
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| io::Error::other("serialized byte count exceeds u64"))?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
