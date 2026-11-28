use std::{error::Error, io, time::Instant};

use obj::Collection;
use serde_json::{Value, json};

use crate::{
    fixture::{Digest, Fixture},
    workload::Case,
};

#[derive(Clone, Copy)]
pub(crate) enum Sink {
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
pub(crate) struct Sample {
    elapsed_ns: u128,
    first_hit_ns: Option<u128>,
    total: u64,
    emitted: u64,
    digest: Digest,
    bytes: u64,
}

impl Sample {
    pub(crate) fn json(&self, sink: Sink) -> Value {
        json!({
            "sink": sink.name(),
            "elapsed_ns": self.elapsed_ns,
            "first_hit_ns": self.first_hit_ns,
            "total": self.total,
            "emitted": self.emitted,
            "ordinal_checksum": self.digest.hex(),
            "bytes": self.bytes,
        })
    }
}

pub(crate) fn run(
    fixture: &Fixture,
    collections: &[Collection<'_>],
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
