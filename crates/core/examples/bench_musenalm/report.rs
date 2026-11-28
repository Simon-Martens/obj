use std::{env, process::Command};

use obj_core::{
    CaseSensitivity, Comparison, IndexTarget, Path, PathStep, Query, Settings, SortDirection, Term,
    diagnostics::{
        AccessRoute, BuildDiagnostics, QueryDiagnostics, ScanReason, SortRoute, TermWork,
    },
};
use serde_json::{Value, json};

use crate::fixture::Fixture;

pub(crate) fn milliseconds(nanoseconds: u128) -> f64 {
    nanoseconds as f64 / 1_000_000.0
}

pub(crate) fn environment() -> Value {
    let rustc = env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    json!({
        "revision": command(Command::new("git").current_dir(env!("CARGO_MANIFEST_DIR"))
            .args(["rev-parse","HEAD"])),
        "rustc": command(Command::new(rustc).args(["--version", "--verbose"])),
        "cargo": command(Command::new(cargo).arg("--version")),
        "os": env::consts::OS,
        "arch": env::consts::ARCH,
        "kernel": command(Command::new("uname").args(["-sr"])),
        "cpu": command(Command::new("sysctl").args(["-n", "machdep.cpu.brand_string"])),
        "logical_threads_available": std::thread::available_parallelism().ok().map(|n| n.get()),
        "optimized": !cfg!(debug_assertions),
    })
}

fn command(command: &mut Command) -> Option<String> {
    let output = command.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let output = String::from_utf8(output.stdout).ok()?;
    Some(output.trim().to_owned())
}

pub(crate) fn settings(fixture: &Fixture, settings: &[Settings]) -> Value {
    let entries = fixture
        .collections
        .iter()
        .zip(settings)
        .map(|(input, settings)| {
            (
                input.name.to_owned(),
                json!({
                    "auto_fts": settings.auto_fts,
                    "fields": settings.fields.iter().map(path).collect::<Vec<_>>(),
                }),
            )
        })
        .collect::<serde_json::Map<_, _>>();
    Value::Object(entries)
}

pub(crate) fn build(name: &str, diagnostics: BuildDiagnostics) -> Value {
    let indexes: Vec<_> = diagnostics
        .indexes
        .iter()
        .map(|inventory| {
            let target = match &inventory.info.target {
                IndexTarget::Field(field) => json!({"field": path(field)}),
                IndexTarget::WholeRecord => json!("whole_record"),
            };
            json!({
                "target": target,
                "equality": inventory.info.equality,
                "range": inventory.info.range,
                "literal_text": inventory.info.literal_text,
                "scalar_order": inventory.info.scalar_order,
                "covered_segments": inventory.info.covered_segments,
                "covered_slots": inventory.info.covered_slots,
                "distinct_keys": inventory.distinct_keys,
                "posting_memberships": inventory.posting_memberships,
                "payload_bytes": inventory.payload_bytes,
            })
        })
        .collect();
    json!({
        "collection": name,
        "records": diagnostics.records,
        "segments": diagnostics.segments,
        "workers": diagnostics.workers,
        "total_ms": milliseconds(diagnostics.total_ns),
        "field_ms": milliseconds(diagnostics.field_ns),
        "fts_ms": milliseconds(diagnostics.fts_ns),
        "finalization_ms": milliseconds(diagnostics.finalization_ns),
        "payload_bytes_definition": "logical key bytes plus portable serialized Roaring bytes",
        "indexes": indexes,
    })
}

pub(crate) fn query(name: &str, diagnostics: QueryDiagnostics) -> Value {
    let terms: Vec<_> = diagnostics
        .explanation
        .terms
        .iter()
        .map(|term| {
            json!({
                "term_index": term.term_index,
                "route": access(term.route),
                "covered_segments": term.covered_segments,
                "work": work(diagnostics.work_by_term[term.term_index]),
            })
        })
        .collect();
    let observations: Vec<_> = diagnostics
        .observations
        .iter()
        .map(|observation| {
            json!({
                "segment_index": observation.segment_index,
                "term_index": observation.term_index,
                "route": access(observation.route),
                "skipped": observation.skipped,
                "work": work(observation.work),
            })
        })
        .collect();
    let sort = match diagnostics.explanation.sort {
        SortRoute::InputOrder => json!({"kind":"input_order"}),
        SortRoute::Indexed { index } => json!({"kind":"indexed","index":index}),
        SortRoute::Computed => json!({"kind":"computed"}),
    };
    json!({
        "collection": name,
        "sort": sort,
        "terms_in_caller_order": terms,
        "observations": observations,
        "total": diagnostics.summary.total,
        "emitted": diagnostics.summary.emitted,
        "first_hit_ms": diagnostics.first_hit_ns.map(milliseconds),
        "total_ms": milliseconds(diagnostics.total_ns),
    })
}

pub(crate) fn request(query: &Query) -> Value {
    let terms: Vec<_> = query.terms.iter().map(describe_term).collect();
    let sort = query.sort.as_ref().map(|sort| {
        json!({
            "field": path(&sort.path),
            "direction": match sort.direction {
                SortDirection::Ascending => "ascending",
                SortDirection::Descending => "descending",
            },
        })
    });
    json!({"terms": terms, "sort": sort, "offset": query.offset, "limit": query.limit})
}

fn describe_term(term: &Term) -> Value {
    match term {
        Term::And(children) => {
            json!({"and":children.iter().map(describe_term).collect::<Vec<_>>()})
        }
        Term::Or(children) => json!({"or":children.iter().map(describe_term).collect::<Vec<_>>()}),
        Term::Not(child) => json!({"not":describe_term(child)}),
        Term::Predicate {
            path: field,
            comparison,
            quantifier,
            operand,
        } => {
            let mut leaf = json!({"field":path(field), "comparison":comparison_name(*comparison),
                "quantifier":match quantifier { obj_core::Quantifier::All => "all", obj_core::Quantifier::Any => "any" }});
            match operand {
                obj_core::Operand::Literal(l) => leaf["literal"] = literal_json(l),
                obj_core::Operand::Field(p) => leaf["rhs_field"] = path(p).into(),
            }
            leaf
        }
        Term::Compare {
            path: field,
            comparison,
            literal,
        } => json!({
            "field": path(field),
            "comparison": comparison_name(*comparison),
            "literal": literal_json(literal),
        }),
        Term::Fts { needle, case } => json!({
            "fts": needle,
            "case": match case {
                CaseSensitivity::Sensitive => "sensitive",
                CaseSensitivity::Insensitive => "insensitive",
            },
        }),
    }
}

fn path(path: &Path) -> Vec<Value> {
    path.0
        .iter()
        .map(|step| match step {
            PathStep::Key(key) => json!({"key":key}),
            PathStep::Each => json!("each"),
            PathStep::Index(i) => json!({"index":i}),
        })
        .collect()
}

fn comparison_name(comparison: Comparison) -> &'static str {
    match comparison {
        Comparison::Eq => "eq",
        Comparison::Ne => "ne",
        Comparison::Lt => "lt",
        Comparison::Le => "le",
        Comparison::Gt => "gt",
        Comparison::Ge => "ge",
        Comparison::Contains => "contains",
        Comparison::NotContains => "not_contains",
    }
}

fn access(route: AccessRoute) -> Value {
    match route {
        AccessRoute::Exact { index } => json!({"kind":"exact","index":index}),
        AccessRoute::Candidates { index } => json!({"kind":"candidates","index":index}),
        AccessRoute::Scan(reason) => json!({"kind":"scan","reason": match reason {
            ScanReason::UnindexedPath => "unindexed_path",
            ScanReason::UnsupportedComparison => "unsupported_comparison",
            ScanReason::UncoveredSegment => "uncovered_segment",
            ScanReason::TextIndexDisabled => "text_index_disabled",
            ScanReason::ShortNeedle => "short_needle",
        }}),
    }
}

fn work(work: TermWork) -> Value {
    json!({
        "input_slots": work.input_slots,
        "index_hits": work.index_hits,
        "candidates_checked": work.candidates_checked,
        "candidates_rejected": work.candidates_rejected,
        "records_scanned": work.records_scanned,
        "output_slots": work.output_slots,
    })
}

fn literal_json(literal: &obj_core::Literal) -> Value {
    use obj_core::Literal;
    match literal {
        Literal::Null => Value::Null,
        Literal::Bool(b) => Value::Bool(*b),
        Literal::Number(n) => Value::Number(n.parse().expect("validated numeric literal")),
        Literal::String(s) => Value::String(s.to_string()),
        Literal::Array(a) => Value::Array(a.iter().map(literal_json).collect()),
        Literal::Object(o) => Value::Object(
            o.iter()
                .map(|(k, v)| (k.clone(), literal_json(v)))
                .collect(),
        ),
    }
}
