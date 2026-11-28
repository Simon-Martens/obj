use std::{convert::Infallible, error::Error, io};

use obj_core::{
    Collection, Query, QuerySummary,
    diagnostics::{AccessRoute, QueryDiagnostics, TermWork},
};
use serde_json::Value;

use crate::{
    fixture::{Digest, Fixture, Input},
    report,
    workload::Case,
};

/// Exact page identities and diagnostics collected before benchmarking.
pub(crate) struct Verified {
    pub(crate) summary: QuerySummary,
    pub(crate) checksum: Digest,
    pub(crate) diagnostics: Vec<Value>,
}

pub(crate) fn query(
    fixture: &Fixture,
    indexed: &[Collection<'_, serde_json::Value>],
    scans: &[Collection<'_, serde_json::Value>],
    case: &Case,
    full_profile: bool,
) -> Result<Verified, Box<dyn Error>> {
    let mut verified = Verified {
        summary: QuerySummary {
            total: 0,
            emitted: 0,
        },
        checksum: Digest::new(),
        diagnostics: Vec::new(),
    };
    for (index, ((input, indexed), scans)) in fixture
        .collections
        .iter()
        .zip(indexed)
        .zip(scans)
        .enumerate()
    {
        if !case.includes(input.name) {
            continue;
        }
        let (diagnostics, page) = shard(input, indexed, scans, case)?;
        verified.summary.total += diagnostics.summary.total;
        verified.summary.emitted += diagnostics.summary.emitted;
        for ordinal in page {
            verified.checksum.word(index as u64);
            verified.checksum.word(ordinal);
        }
        verified
            .diagnostics
            .push(report::query(input.name, diagnostics));
    }
    match (full_profile, case.expected_full()) {
        (true, Some(expected)) if verified.summary.total != expected => {
            Err(io::Error::other(format!(
                "{} matched {} records, expected {expected}",
                case.name, verified.summary.total
            ))
            .into())
        }
        _ => Ok(verified),
    }
}

fn shard(
    input: &Input,
    indexed: &Collection<'_, serde_json::Value>,
    scans: &Collection<'_, serde_json::Value>,
    case: &Case,
) -> Result<(QueryDiagnostics, Vec<u64>), Box<dyn Error>> {
    let mut all = case.query.clone();
    all.offset = 0;
    all.limit = None;
    let (scan_total, expected) = collect(scans, &all)?;
    let (actual_total, actual) = collect(indexed, &all)?;
    equal_ordinals(input, case, "full order", &expected, &actual)?;
    require(
        scan_total == actual_total,
        case,
        input,
        "full count differs",
    )?;
    require(
        scan_total.total == expected.len() as u64,
        case,
        input,
        "full count differs from rows",
    )?;

    let start = case.query.offset.min(expected.len() as u64) as usize;
    let remaining = expected.len() - start;
    let count = case
        .query
        .limit
        .unwrap_or(remaining as u64)
        .min(remaining as u64) as usize;
    let expected_page = &expected[start..start + count];
    let expected_summary = QuerySummary {
        total: scan_total.total,
        emitted: count as u64,
    };

    for collection in [scans, indexed] {
        let (summary, page) = collect(collection, &case.query)?;
        equal_ordinals(input, case, "page", expected_page, &page)?;
        require(
            summary == expected_summary,
            case,
            input,
            "page count differs",
        )?;
    }
    let mut page = Vec::new();
    let diagnostics = indexed.execute_with_diagnostics(&case.query, |hit| {
        page.push(hit.ordinal);
        Ok::<_, Infallible>(())
    })?;
    equal_ordinals(input, case, "diagnostic page", expected_page, &page)?;
    require(
        diagnostics.summary == expected_summary,
        case,
        input,
        "diagnostic count differs",
    )?;
    require(
        observations_agree(&diagnostics),
        case,
        input,
        "diagnostic counters disagree",
    )?;
    Ok((diagnostics, page))
}

pub(crate) fn collect(
    collection: &Collection<'_, serde_json::Value>,
    query: &Query,
) -> Result<(QuerySummary, Vec<u64>), obj_core::ExecuteError<Infallible>> {
    let mut ordinals = Vec::new();
    let summary = collection.execute(query, |hit| {
        ordinals.push(hit.ordinal);
        Ok::<_, Infallible>(())
    })?;
    Ok((summary, ordinals))
}

pub(crate) fn equal_ordinals(
    input: &Input,
    case: &Case,
    scope: &str,
    expected: &[u64],
    actual: &[u64],
) -> io::Result<()> {
    if expected == actual {
        return Ok(());
    }
    let row = expected
        .iter()
        .zip(actual)
        .position(|(left, right)| left != right)
        .unwrap_or_else(|| expected.len().min(actual.len()));
    let identity = |ordinals: &[u64]| {
        ordinals
            .get(row)
            .and_then(|ordinal| input.stems.get(*ordinal as usize))
    };
    Err(io::Error::other(format!(
        "{} / {} / {scope} row {row}: expected {:?}, observed {:?}",
        case.name,
        input.name,
        identity(expected),
        identity(actual),
    )))
}

fn require(valid: bool, case: &Case, input: &Input, message: &str) -> io::Result<()> {
    if valid {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "{} / {}: {message}",
            case.name, input.name
        )))
    }
}

fn observations_agree(diagnostics: &QueryDiagnostics) -> bool {
    let terms = diagnostics.work_by_term.len();
    let mut sums = vec![TermWork::default(); terms];
    for observation in &diagnostics.observations {
        let work = observation.work;
        if observation.skipped && work != TermWork::default() {
            return false;
        }
        if work.output_slots > work.input_slots {
            return false;
        }
        let valid = match observation.route {
            AccessRoute::Exact { .. } => {
                work.output_slots <= work.index_hits
                    && work.candidates_checked == 0
                    && work.candidates_rejected == 0
                    && work.records_scanned == 0
            }
            AccessRoute::Candidates { .. } => {
                work.candidates_checked <= work.input_slots
                    && work.candidates_checked <= work.index_hits
                    && work
                        .candidates_checked
                        .checked_sub(work.candidates_rejected)
                        == Some(work.output_slots)
                    && work.records_scanned == 0
            }
            AccessRoute::Scan(_) => {
                work.index_hits == 0
                    && work.candidates_checked == 0
                    && work.candidates_rejected == 0
                    && work.records_scanned == work.input_slots
            }
        };
        if !valid {
            return false;
        }
        let sum = &mut sums[observation.term_index];
        sum.input_slots += work.input_slots;
        sum.index_hits += work.index_hits;
        sum.candidates_checked += work.candidates_checked;
        sum.candidates_rejected += work.candidates_rejected;
        sum.records_scanned += work.records_scanned;
        sum.output_slots += work.output_slots;
    }
    sums == diagnostics.work_by_term
        && sums
            .last()
            .is_none_or(|work| work.output_slots == diagnostics.summary.total)
        && diagnostics.first_hit_ns.is_some() == (diagnostics.summary.emitted != 0)
}
