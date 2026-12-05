//! CLI output formatters (`ndjson`, `table`, `compact`, `ids`) and diagnostic rendering.

use serde::Serialize;
use std::borrow::Cow;
use std::io::{self, Write};
use std::path::Path;
use std::str::FromStr;
use std::time::UNIX_EPOCH;

use obj_core::diagnostics::{AccessRoute, Explanation, ScanReason, SortRoute};
use obj_core::{Path as FieldPath, SerializableValue, Value};
use serde_json::{Value as JsonValue, json};

use crate::args::OutputFormat;
use crate::runner::{ExecutedQuery, OpenedWorkspace, OwnedHit, OwnedRawHit};

/// Protocol version emitted in `ndjson` event streams.
pub const PROTOCOL_VERSION: u32 = 1;

/// Format nanoseconds as milliseconds with 3 decimal places (e.g. `4.125`).
pub fn format_ms(ns: u128) -> String {
    let whole = ns / 1_000_000;
    let frac = (ns % 1_000_000) / 1_000;
    format!("{whole}.{frac:03}")
}

/// Format an `AccessRoute` as a short human-readable tag.
pub fn format_access_route(route: AccessRoute) -> &'static str {
    match route {
        AccessRoute::RelationExact { .. } => "RelationExact",
        AccessRoute::RelationCandidates { .. } => "RelationCandidates",
        AccessRoute::RelationScan => "RelationScan",
        AccessRoute::Metadata => "Metadata",
        AccessRoute::Exact { .. } => "Exact",
        AccessRoute::Candidates { .. } => "Candidates",
        AccessRoute::Scan(ScanReason::UnindexedPath) => "Scan(Unindexed)",
        AccessRoute::Scan(ScanReason::UnsupportedComparison) => "Scan(Comparison)",
        AccessRoute::Scan(ScanReason::UncoveredSegment) => "Scan(Uncovered)",
        AccessRoute::Scan(ScanReason::TextIndexDisabled) => "Scan(NoFts)",
        AccessRoute::Scan(ScanReason::ShortNeedle) => "Scan(ShortNeedle)",
    }
}

/// Format a `SortRoute` as a short human-readable tag.
pub fn format_sort_route(route: SortRoute) -> &'static str {
    match route {
        SortRoute::Metadata => "MetadataSort",
        SortRoute::MetadataPrefix => "MetadataPrefixSort",
        SortRoute::InputOrder => "InputOrder",
        SortRoute::IndexedPrefix { .. } => "IndexedPrefixSort",
        SortRoute::Indexed { .. } => "IndexedSort",
        SortRoute::Computed => "ComputedSort",
    }
}

/// Serialize an `Explanation` into structured JSON for `--diagnostic` NDJSON output.
pub fn explanation_json(explanation: &Explanation) -> JsonValue {
    let terms: Vec<JsonValue> = explanation
        .terms
        .iter()
        .map(|t| {
            json!({
                "term": t.term_index,
                "route": format_access_route(t.route),
                "covered_segments": t.covered_segments,
            })
        })
        .collect();
    json!({
        "terms": terms,
        "sort": format_sort_route(explanation.sort),
    })
}

/// Borrowed record payload serialized directly into an NDJSON `hit` event's `data` field.
enum NdjsonData<'a> {
    Record(obj_core::SerializableRecord<'a>),
    Value(SerializableValue<'a, 'static>),
}

impl Serialize for NdjsonData<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Record(rec) => rec.serialize(serializer),
            Self::Value(val) => val.serialize(serializer),
        }
    }
}

/// Wire representation of one NDJSON `hit` event streamed directly without intermediate `JsonValue`.
#[derive(Serialize)]
struct NdjsonHit<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    validation: Option<&'a obj_core::ValidationResult>,
    protocol_version: u32,
    sequence: u64,
    #[serde(rename = "type")]
    kind: &'static str,
    query_id: u64,
    position: usize,
    collection: &'a str,
    id: &'a str,
    ordinal: u64,
    path: &'a Path,
    byte_start: u64,
    byte_end: u64,
    size: u64,
    modified_ms: u128,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<NdjsonData<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    raw: Option<Cow<'a, str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    matches: Option<&'a [obj_core::FieldMatch]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    matches_truncated: Option<bool>,
}

/// Raw hit protocol event with optional whole-file parse diagnostics.
#[derive(Serialize)]
struct NdjsonRawHit<'a> {
    #[serde(flatten)]
    hit: NdjsonHit<'a>,
    error: Option<&'a str>,
    failure_kind: Option<&'static str>,
}

fn failure_kind_name(kind: obj_core::ingestion::FailureKind) -> &'static str {
    use obj_core::ingestion::FailureKind::*;
    match kind {
        Open => "open",
        Read => "read",
        Parse => "parse",
        Schema => "schema",
        InvalidRange => "invalid_range",
    }
}
/// Formatting flags controlling CLI output serialization.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct OutputOptions {
    pub format: OutputFormat,
    pub diagnostic: bool,
    pub pretty: bool,
    pub envelope: bool,
    pub relations: obj_core::RelationJsonMode,
}

/// Stateful output sink formatting CLI run and query results.
pub struct OutputWriter<W: Write> {
    writer: W,
    format: OutputFormat,
    diagnostic: bool,
    sequence: u64,
    pretty: bool,
    envelope: bool,
    relations: obj_core::RelationJsonMode,
    json_fields: Vec<JsonValue>,
    fields_mode: bool,
}

impl<W: Write> OutputWriter<W> {
    pub fn new(writer: W, format: OutputFormat, diagnostic: bool) -> Self {
        Self::with_options(
            writer,
            OutputOptions {
                format,
                diagnostic,
                ..Default::default()
            },
        )
    }
    pub fn with_options(writer: W, opts: OutputOptions) -> Self {
        Self {
            writer,
            format: opts.format,
            diagnostic: opts.diagnostic,
            pretty: opts.pretty,
            relations: opts.relations,
            envelope: opts.envelope,
            json_fields: Vec::new(),
            fields_mode: false,
            sequence: 0,
        }
    }

    pub(crate) fn write_fields<'a>(
        &mut self,
        collection: &str,
        fields: Vec<obj_core::KnownField>,
        id_fields: impl Iterator<Item = &'a obj_core::Path>,
        relations: impl Iterator<Item = (&'a obj_core::Path, &'a [String])>,
    ) -> io::Result<()> {
        self.fields_mode = true;
        if !matches!(self.format, OutputFormat::Ndjson | OutputFormat::Json) {
            writeln!(
                self.writer,
                "{collection}  PATH | INDEXED | SCALAR ORDER | MULTIVALUED | KIND"
            )?;
        }
        let ids: std::collections::BTreeSet<_> = id_fields.collect();
        let rels: std::collections::BTreeMap<_, _> = relations.collect();
        for field in fields {
            let (kind, names) = if let Some(&targets) = rels.get(&field.path) {
                ("Relation", targets)
            } else if ids.contains(&field.path) {
                ("Id", &[][..])
            } else if field.indexed {
                ("Field", &[][..])
            } else {
                ("", &[][..])
            };
            let path = crate::runner::format_field_path(&field.path);
            if self.format == OutputFormat::Json {
                self.json_fields.push(json!({"collection":collection,"path":path,"indexed":field.indexed,
                    "scalar_order":field.scalar_order,"kind":kind,"targets":names,"is_multivalued":field.is_multivalued}));
            } else if self.format == OutputFormat::Ndjson {
                self.emit_ndjson(json!({
                    "type":"field","collection":collection,"path":path,
                    "indexed":field.indexed,"scalar_order":field.scalar_order,
                    "kind":kind,"targets":names,
                    "is_multivalued":field.is_multivalued
                }))?;
            } else {
                let label = if kind == "Relation" {
                    format!("Relation -> [{}]", names.join(", "))
                } else {
                    kind.to_owned()
                };
                writeln!(
                    self.writer,
                    "{path} | {} | {} | {} | {label}",
                    field.indexed, field.scalar_order, field.is_multivalued
                )?;
            }
        }
        Ok(())
    }
    pub(crate) fn write_facets(
        &mut self,
        id: u64,
        path: &obj_core::Path,
        page: obj_core::FacetPage,
    ) -> io::Result<()> {
        let field = crate::runner::format_field_path(path);
        if self.format == OutputFormat::Json {
            let buckets = page
                .buckets
                .iter()
                .map(|b| {
                    let value = match (&b.value, self.relations) {
                        (Value::Relation { id, .. }, obj_core::RelationJsonMode::IdString) => {
                            json!(id)
                        }
                        (v, _) => json!(v.as_serializable()),
                    };
                    json!({"value":value,"count":b.count})
                })
                .collect::<Vec<_>>();
            return self.json_document(
                &json!({"field":field,"buckets":buckets,"distinct_total":page.distinct_total,
                "truncated":page.truncated,"scanned_candidates":page.scanned_candidates}),
            );
        }
        if self.format == OutputFormat::Ndjson {
            for bucket in page.buckets {
                self.emit_ndjson(json!({
                    "type":"facet","query_id":id,"field":field,
                    "value":bucket.value.as_serializable(),"count":bucket.count
                }))?;
            }
            self.emit_ndjson(json!({
                "type":"facet_done","query_id":id,"field":field,
                "distinct_total":page.distinct_total,"truncated":page.truncated,
                "scanned_candidates":page.scanned_candidates
            }))
        } else {
            let rows = page
                .buckets
                .iter()
                .map(|b| {
                    (
                        match &b.value {
                            Value::Id(_)
                            | Value::Url(_)
                            | Value::Email(_)
                            | Value::File(_)
                            | Value::Directory(_)
                            | Value::Relation { .. } => compact_scalar(&b.value),
                            value => serde_json::to_string(&value.as_serializable()).unwrap(),
                        },
                        b.count,
                    )
                })
                .collect::<Vec<_>>();
            let width = rows
                .iter()
                .map(|(s, _)| s.chars().count())
                .max()
                .unwrap_or(0)
                .max(5);
            writeln!(self.writer, "{:<width$} | COUNT", "VALUE")?;
            for (s, count) in rows {
                writeln!(self.writer, "{s:<width$} | {count}")?;
            }
            writeln!(self.writer, "{} distinct", page.distinct_total)
        }
    }

    /// Emit the initial `run_start` metadata event (NDJSON mode) or lifecycle status.
    pub fn write_run_start(&mut self, ws: &OpenedWorkspace, selected: &[String]) -> io::Result<()> {
        if self.format != OutputFormat::Ndjson {
            return Ok(());
        }
        let cols: Vec<JsonValue> = ws
            .config
            .collections
            .iter()
            .filter(|c| selected.contains(&c.name))
            .map(|c| {
                let rec_count = ws
                    .index
                    .collection(&c.name)
                    .map_or(0, |col| col.catalog().len());
                json!({
                    "name": c.name,
                    "path": c.path,
                    "records": rec_count,
                    "auto_fts": c.settings.auto_fts,
                    "fields": c.field_labels,
                })
            })
            .collect();
        self.emit_ndjson(json!({
            "type": "run_start",
            "workspace": ws.config.label,
            "config_file": ws.config.config_file,
            "cache_dir": ws.config.cache_dir,
            "startup_mode": ws.startup_mode.as_str(),
            "startup_ms": format_ms(ws.startup_ns),
            "collections": cols,
        }))
    }

    /// Emit all hits and completion summary for one executed query.
    pub fn write_query_result(
        &mut self,
        query_id: u64,
        query_text: &str,
        result: &ExecutedQuery,
        table_columns: &[String],
    ) -> io::Result<()> {
        match self.format {
            OutputFormat::Ndjson => self.write_ndjson_query(query_id, query_text, result),
            OutputFormat::Table => self.write_table_query(result, table_columns),
            OutputFormat::Compact | OutputFormat::Json => self.write_json_query(result),
            OutputFormat::Ids => self.write_ids_query(result),
        }
    }

    /// Emit a per-query parse or execution error event.
    pub fn write_query_error(
        &mut self,
        query_id: u64,
        query_text: &str,
        error: &str,
    ) -> io::Result<()> {
        if self.format == OutputFormat::Ndjson {
            self.emit_ndjson(json!({
                "type": "query_error",
                "query_id": query_id,
                "query": query_text,
                "error": error,
            }))
        } else {
            Ok(())
        }
    }

    /// Emit the terminal `run_done` event (NDJSON mode) and flush.
    pub fn write_run_done(
        &mut self,
        queries_ok: u64,
        queries_err: u64,
        total_ns: u128,
    ) -> io::Result<()> {
        if self.format == OutputFormat::Json && self.fields_mode {
            let fields = std::mem::take(&mut self.json_fields);
            self.json_document(&fields)?;
        }
        if self.format == OutputFormat::Ndjson {
            self.emit_ndjson(json!({
                "type": "run_done",
                "queries_ok": queries_ok,
                "queries_err": queries_err,
                "total_ms": format_ms(total_ns),
            }))?;
        }
        self.writer.flush()
    }

    fn json_document(&mut self, value: &impl Serialize) -> io::Result<()> {
        if self.pretty {
            serde_json::to_writer_pretty(&mut self.writer, value)?;
        } else {
            serde_json::to_writer(&mut self.writer, value)?;
        }
        self.writer.write_all(b"\n")
    }

    fn emit_ndjson(&mut self, mut value: JsonValue) -> io::Result<()> {
        self.sequence += 1;
        let map = value
            .as_object_mut()
            .expect("NDJSON event must be a JSON object");
        map.insert("protocol_version".into(), json!(PROTOCOL_VERSION));
        map.insert("sequence".into(), json!(self.sequence));
        serde_json::to_writer(&mut self.writer, &value)?;
        self.writer.write_all(b"\n")
    }

    fn write_ndjson_query(
        &mut self,
        query_id: u64,
        query_text: &str,
        result: &ExecutedQuery,
    ) -> io::Result<()> {
        for (pos, hit) in result.hits.iter().enumerate() {
            self.write_ndjson_hit(query_id, pos, hit)?;
        }
        for (pos, hit) in result.raw_hits.iter().enumerate() {
            self.write_raw_hit(query_id, pos, hit)?;
        }
        self.write_ndjson_query_done(query_id, query_text, &result.into())
    }
    pub fn write_ndjson_query_done(
        &mut self,
        query_id: u64,
        query_text: &str,
        result: &crate::runner::StreamQuerySummary,
    ) -> io::Result<()> {
        let mut done = json!({
            "type": "query_done",
            "query_id": query_id,
            "query": query_text,
            "total": result.total,
            "emitted": result.emitted,
            "complete": result.complete,
            "elapsed_ms": format_ms(result.elapsed_ns),
            "first_hit_ms": result.first_hit_ns.map(format_ms),
        });
        if result.raw_total > 0 {
            done["raw_total"] = result.raw_total.into();
        }
        if result.raw_emitted > 0 {
            done["raw_emitted"] = result.raw_emitted.into();
        }
        if self.diagnostic {
            let map = done.as_object_mut().unwrap();
            let plans: Vec<JsonValue> = result
                .explanations
                .iter()
                .map(|(col, exp)| {
                    json!({
                        "collection": col,
                        "plan": explanation_json(exp),
                    })
                })
                .collect();
            map.insert("plans".into(), JsonValue::Array(plans));
            map.insert(
                "io".into(),
                json!({
                    "candidates_scanned": result.io.candidates_scanned,
                    "scan_files_opened": result.io.scan_files_opened,
                    "delivery_files_opened": result.io.delivery_files_opened,
                    "payload_bytes_reused": result.io.payload_bytes_reused,
                    "payload_bytes_read": result.io.payload_bytes_read,
                }),
            );
        }
        self.emit_ndjson(done)
    }

    fn write_ndjson_hit(&mut self, query_id: u64, pos: usize, hit: &OwnedHit) -> io::Result<()> {
        let data = hit
            .value
            .as_ref()
            .map(|v| NdjsonData::Value(v.as_serializable()));
        self.write_hit_event(
            query_id,
            pos,
            &hit.collection,
            &hit.file_hit(),
            hit.evidence.as_ref(),
            hit.validation.as_ref(),
            hit.payload.as_deref(),
            data,
        )
    }

    /// Write a versioned hit event directly from a borrowed engine result.
    pub fn write_stream_ndjson_hit(
        &mut self,
        query_id: u64,
        pos: usize,
        collection: &str,
        res: &obj_core::FileResult<'_, '_>,
    ) -> io::Result<()> {
        self.write_hit_event(
            query_id,
            pos,
            collection,
            &res.hit,
            res.evidence.as_ref(),
            res.validation.as_ref(),
            res.payload,
            res.serializable_record().map(NdjsonData::Record),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn write_hit_event(
        &mut self,
        query_id: u64,
        pos: usize,
        collection: &str,
        hit: &obj_core::ingestion::FileHit<'_>,
        evidence: Option<&obj_core::MatchEvidence>,
        validation: Option<&obj_core::ValidationResult>,
        payload: Option<&[u8]>,
        data: Option<NdjsonData<'_>>,
    ) -> io::Result<()> {
        self.sequence += 1;
        let modified_ms = hit
            .version
            .modified
            .duration_since(UNIX_EPOCH)
            .map_or(0u128, |d| d.as_millis());
        let raw = if data.is_none() {
            payload.map(String::from_utf8_lossy)
        } else {
            None
        };
        let event = NdjsonHit {
            validation,
            protocol_version: PROTOCOL_VERSION,
            sequence: self.sequence,
            kind: "hit",
            query_id,
            position: pos,
            collection,
            id: hit.id,
            ordinal: hit.ordinal,
            path: &hit.path,
            byte_start: hit.range.start,
            byte_end: hit.range.end,
            size: hit.version.len,
            modified_ms,
            matches: evidence.map(|e| e.matches.as_slice()),
            matches_truncated: evidence.map(|e| e.truncated),
            data,
            raw,
        };
        serde_json::to_writer(&mut self.writer, &event)?;
        self.writer.write_all(b"\n")
    }

    pub fn write_stream_ndjson_raw_hit(
        &mut self,
        query_id: u64,
        position: usize,
        collection: &str,
        res: &obj_core::RawFallbackResult<'_, '_>,
    ) -> io::Result<()> {
        let hit = &res.hit;
        self.sequence += 1;
        let event = NdjsonRawHit {
            hit: NdjsonHit {
                validation: None,
                protocol_version: PROTOCOL_VERSION,
                sequence: self.sequence,
                kind: "raw_hit",
                query_id,
                position,
                collection,
                id: hit.id,
                ordinal: hit.ordinal,
                path: &hit.path,
                byte_start: hit.range.start,
                byte_end: hit.range.end,
                size: hit.version.len,
                modified_ms: hit
                    .version
                    .modified
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |v| v.as_millis()),
                data: None,
                raw: res.payload.map(String::from_utf8_lossy),
                matches: res.evidence.as_ref().map(|e| e.matches.as_slice()),
                matches_truncated: res.evidence.as_ref().map(|e| e.truncated),
            },
            error: res.error,
            failure_kind: res.failure_kind.map(failure_kind_name),
        };
        serde_json::to_writer(&mut self.writer, &event)?;
        self.writer.write_all(b"\n")
    }

    fn write_raw_hit(
        &mut self,
        query_id: u64,
        position: usize,
        hit: &OwnedRawHit,
    ) -> io::Result<()> {
        self.write_stream_ndjson_raw_hit(
            query_id,
            position,
            &hit.collection,
            &obj_core::RawFallbackResult {
                hit: hit.file_hit(),
                payload: hit.payload.as_deref(),
                error: hit.error.as_deref(),
                failure_kind: hit.failure_kind,
                evidence: hit.evidence.clone(),
            },
        )
    }
    fn write_json_query(&mut self, result: &ExecutedQuery) -> io::Result<()> {
        let format = self.stream_format();
        let mut stream = obj_core::JsonStreamWriter::new(&mut self.writer, format, self.relations);
        for hit in &result.hits {
            let item = obj_core::FileResult {
                validation: hit.validation.clone(),
                hit: hit.file_hit(),
                record: hit.value.as_ref().map(|r| r as &dyn obj_core::Record),
                payload: hit.payload.as_deref(),
                evidence: hit.evidence.clone(),
            };
            let metadata = self.envelope || item.evidence.is_some() || item.record.is_none();
            stream
                .write_file_result(Some(&hit.collection), &item, metadata)
                .map_err(export_io_error)?;
        }
        stream.finish().map_err(export_io_error)?;
        if format == obj_core::JsonStreamFormat::JsonArray {
            self.writer.write_all(b"\n")?;
        }
        raw_note(result.raw_total);
        Ok(())
    }
    fn stream_format(&self) -> obj_core::JsonStreamFormat {
        use obj_core::JsonStreamFormat::*;
        match (self.format, self.pretty) {
            (OutputFormat::Compact, _) => Ndjson,
            (OutputFormat::Json, true) => JsonArrayPretty,
            (OutputFormat::Json, false) => JsonArray,
            _ => unreachable!("record stream format"),
        }
    }

    fn write_ids_query(&mut self, result: &ExecutedQuery) -> io::Result<()> {
        for hit in &result.hits {
            writeln!(
                self.writer,
                "{}\t{}\t{}",
                hit.collection,
                hit.id,
                hit.path.display()
            )?;
        }
        for hit in &result.raw_hits {
            writeln!(
                self.writer,
                "{}\t{}\t{}\traw",
                hit.collection,
                hit.id,
                hit.path.display()
            )?;
        }
        Ok(())
    }

    fn write_table_query(
        &mut self,
        result: &ExecutedQuery,
        table_columns: &[String],
    ) -> io::Result<()> {
        let parsed_cols: Vec<(String, FieldPath)> = table_columns
            .iter()
            .filter_map(|name| FieldPath::from_str(name).ok().map(|p| (name.clone(), p)))
            .collect();
        let show_col = result
            .hits
            .first()
            .is_some_and(|first| result.hits.iter().any(|h| h.collection != first.collection));
        if show_col {
            write!(self.writer, "{:<14} ", "COLLECTION")?;
        }
        write!(self.writer, "{:<22}", "ID")?;
        for (name, _) in &parsed_cols {
            write!(self.writer, "  {:<20}", truncate(name, 20))?;
        }
        let validated = result.hits.iter().any(|h| h.validation.is_some());
        if validated {
            write!(self.writer, "  {:<7}", "VALID")?;
        }
        writeln!(self.writer, "  SUMMARY")?;
        for hit in &result.hits {
            if show_col {
                write!(self.writer, "{:<14} ", truncate(&hit.collection, 14))?;
            }
            write!(self.writer, "{:<22}", truncate(&hit.id, 22))?;
            for (_, path) in &parsed_cols {
                let cell = hit
                    .value
                    .as_ref()
                    .and_then(|v| v.get(path))
                    .map(compact_scalar)
                    .unwrap_or_default();
                write!(self.writer, "  {:<20}", truncate(&cell, 20))?;
            }
            if validated {
                let status = hit
                    .validation
                    .as_ref()
                    .map(|v| {
                        if v.valid {
                            "ok".into()
                        } else {
                            format!("{} err", v.violations.len())
                        }
                    })
                    .unwrap_or_default();
                write!(self.writer, "  {status:<7}")?;
            }
            let summary = hit
                .value
                .as_ref()
                .map(summarize_value)
                .unwrap_or_else(|| hit.path.display().to_string());
            if let Some(m) = hit.evidence.as_ref().and_then(|e| e.matches.first()) {
                writeln!(
                    self.writer,
                    "  {}  {}",
                    m.target,
                    truncate(
                        &m.value
                            .as_deref()
                            .unwrap_or("")
                            .replace(['\n', '\r', '\t'], " "),
                        60
                    )
                )?;
            } else {
                writeln!(self.writer, "  {}", truncate(&summary, 60))?;
            }
            if let Some(v) = &hit.validation {
                for violation in &v.violations {
                    writeln!(
                        self.writer,
                        "  ! {}  {}",
                        violation.path,
                        serde_json::to_value(&violation.kind)?
                    )?;
                }
            }
        }
        writeln!(
            self.writer,
            "-- {} matches ({} shown) in {} ms",
            result.total,
            result.emitted,
            format_ms(result.elapsed_ns),
        )?;
        self.write_raw_table(result)
    }

    fn write_raw_table(&mut self, result: &ExecutedQuery) -> io::Result<()> {
        if !result.raw_hits.is_empty() {
            writeln!(
                self.writer,
                "--- Raw fallback matches ({}) ---",
                result.raw_total
            )?;
            for hit in &result.raw_hits {
                let snippet = hit
                    .evidence
                    .as_ref()
                    .and_then(|e| {
                        e.matches.iter().find(
                            |m| matches!(&m.target,obj_core::Target::Data(p) if p.0.is_empty()),
                        )
                    })
                    .and_then(|m| {
                        let value = m.value.as_deref()?;
                        let at = m.spans.first().map_or(0, |span| span.start);
                        let start = value[..at]
                            .char_indices()
                            .rev()
                            .nth(15)
                            .map_or(0, |(i, _)| i);
                        Some(Cow::Borrowed(&value[start..]))
                    })
                    .or_else(|| hit.payload.as_deref().map(String::from_utf8_lossy))
                    .unwrap_or_default();
                writeln!(
                    self.writer,
                    "{}  {}  {}  {}  {}",
                    hit.collection,
                    hit.id,
                    hit.path.display(),
                    hit.error.as_deref().unwrap_or("Malformed record"),
                    truncate(&snippet, 60).replace(['\n', '\r', '\t'], " ")
                )?;
            }
        }
        Ok(())
    }
}

/// Format a concise diagnostic line for stderr (`--diagnostic`).
pub fn format_diagnostic_line(result: &ExecutedQuery) -> String {
    format_stream_diagnostic_line(&result.into())
}
pub fn format_stream_diagnostic_line(result: &crate::runner::StreamQuerySummary) -> String {
    let routes = result
        .explanations
        .iter()
        .map(|(col, exp)| {
            let terms = if exp.terms.is_empty() {
                "All".to_owned()
            } else {
                exp.terms
                    .iter()
                    .map(|t| format_access_route(t.route))
                    .collect::<Vec<_>>()
                    .join("+")
            };
            format!("{col}:[{terms} | {}]", format_sort_route(exp.sort))
        })
        .collect::<Vec<_>>()
        .join(" ");
    let first = result
        .first_hit_ns
        .map_or_else(|| "-".into(), |ns| format!("{}ms", format_ms(ns)));
    format!(
        "diag: total={} emitted={} elapsed={}ms first={} scan={} scan_io={} deliv_io={} reused={}B read={}B {}",
        result.total,
        result.emitted,
        format_ms(result.elapsed_ns),
        first,
        result.io.candidates_scanned,
        result.io.scan_files_opened,
        result.io.delivery_files_opened,
        result.io.payload_bytes_reused,
        result.io.payload_bytes_read,
        routes,
    )
}

/// Format a compact one-line preview of a structured record value.
pub fn summarize_value(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut parts = Vec::new();
            for (k, v) in map {
                let text = compact_scalar(v);
                if text.is_empty() || text == "null" || text == "[]" || text == "{}" {
                    continue;
                }
                parts.push(format!("{k}: {}", truncate(&text, 36)));
                if parts.len() >= 4 {
                    break;
                }
            }
            parts.join(" · ")
        }
        other => compact_scalar(other),
    }
}

/// Format one structured value as a short single-line cell string.
pub fn compact_scalar(value: &Value) -> String {
    match value {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::Relation { collection, id } => {
            format!("{collection}:{id}").replace(['\n', '\r', '\t'], " ")
        }
        Value::String(s)
        | Value::Id(s)
        | Value::Url(s)
        | Value::Email(s)
        | Value::File(s)
        | Value::Directory(s) => s.replace(['\n', '\r', '\t'], " "),
        Value::Array(items) => {
            if items.is_empty() {
                "[]".into()
            } else if items.iter().all(|v| {
                matches!(
                    v,
                    Value::String(_)
                        | Value::Id(_)
                        | Value::Url(_)
                        | Value::Email(_)
                        | Value::File(_)
                        | Value::Directory(_)
                        | Value::Number(_)
                )
            }) {
                let joined = items
                    .iter()
                    .take(4)
                    .map(compact_scalar)
                    .collect::<Vec<_>>()
                    .join(", ");
                if items.len() > 4 {
                    format!("[{joined}, +{}]", items.len() - 4)
                } else {
                    format!("[{joined}]")
                }
            } else {
                format!("[{} items]", items.len())
            }
        }
        Value::Date(v) => v.format(),
        Value::Time(v) => v.format(),
        Value::Datetime(v) => v.format(),
        Value::Ip(v) => v.format(),
        Value::DatePeriod(v) => format!("{}/{}", v.start.format(), v.end.format()),
        Value::Cidr(v) => format!("{}/{}", v.net.format(), v.prefix_len),
        Value::TemporalMacro(v) => v.to_string(),
        Value::Object(map) => format!("{{{} keys}}", map.len()),
    }
}

/// Truncate a string to at most `max_chars` Unicode scalar values, adding `…` when clipped.
pub fn truncate(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Convenience helper for extracting default table columns from selected collections.
pub fn default_table_columns(ws: &OpenedWorkspace, selected: &[String]) -> Vec<String> {
    let mut cols = Vec::new();
    for spec in &ws.config.collections {
        if !selected.contains(&spec.name) {
            continue;
        }
        let source = if !spec.columns.is_empty() {
            &spec.columns
        } else {
            &spec.field_labels
        };
        for name in source {
            if !cols.contains(name) && cols.len() < 4 {
                cols.push(name.clone());
            }
        }
    }
    cols
}

/// Suppress unused import warnings when OwnedHit is referenced externally.
pub fn hit_display_path(hit: &OwnedHit) -> String {
    hit.path.display().to_string()
}

#[cfg(test)]
#[path = "output.test.rs"]
mod tests;

fn export_io_error(e: obj_core::JsonExportError) -> io::Error {
    match e {
        obj_core::JsonExportError::Io(e) => e,
        obj_core::JsonExportError::Record(e) => io::Error::other(e),
    }
}
fn raw_note(raw: u64) {
    if raw > 0 {
        eprintln!(
            concat!(
                "note: {} raw fallback match(es) omitted from JSON output; ",
                "use --format ndjson or --format table to view"
            ),
            raw
        );
    }
}

impl<W: Write> OutputWriter<W> {
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn stream_query(
        &mut self,
        ws: &OpenedWorkspace,
        names: &[String],
        query: &obj_core::Query<'static>,
        delivery: obj_core::FileDelivery,
        evidence: crate::runner::SectionEvidence,
        cancel: &obj_core::CancelToken,
        query_id: u64,
        query_text: &str,
    ) -> Result<crate::runner::StreamQuerySummary, crate::runner::StreamError<io::Error>> {
        use crate::runner::{StreamError, stream_with_schemas};
        let names = names.iter().map(String::as_str).collect::<Vec<_>>();
        if self.format == OutputFormat::Ndjson {
            use std::cell::RefCell;
            let out = RefCell::new(&mut *self);
            let mut pos = 0;
            let mut raw_pos = 0;
            let summary = stream_with_schemas(
                &ws.index,
                &names,
                query,
                delivery,
                evidence,
                cancel,
                ws.validation.as_ref(),
                |col, r| {
                    let i = pos;
                    pos += 1;
                    out.borrow_mut()
                        .write_stream_ndjson_hit(query_id, i, col, &r)
                },
                |col, r| {
                    let i = raw_pos;
                    raw_pos += 1;
                    out.borrow_mut()
                        .write_stream_ndjson_raw_hit(query_id, i, col, &r)
                },
            )
            .await?;
            self.write_ndjson_query_done(query_id, query_text, &summary)
                .map_err(StreamError::Sink)?;
            return Ok(summary);
        }
        let format = self.stream_format();
        let meta = self.envelope
            || evidence.structured().is_some()
            || delivery == obj_core::FileDelivery::Locator;
        let mut stream = obj_core::JsonStreamWriter::new(&mut self.writer, format, self.relations);
        let summary = stream_with_schemas(
            &ws.index,
            &names,
            query,
            delivery,
            evidence,
            cancel,
            ws.validation.as_ref(),
            |col, r| stream.write_file_result(Some(col), &r, meta),
            |_, _| Ok(()),
        )
        .await
        .map_err(map_export_error)?;
        stream
            .finish()
            .map_err(|e| map_export_error(StreamError::Sink(e)))?;
        if format == obj_core::JsonStreamFormat::JsonArray {
            self.writer.write_all(b"\n").map_err(StreamError::Sink)?;
        }
        raw_note(summary.raw_total);
        Ok(summary)
    }
}
fn map_export_error(
    e: crate::runner::StreamError<obj_core::JsonExportError>,
) -> crate::runner::StreamError<io::Error> {
    use crate::runner::StreamError::*;
    match e {
        Cancelled => Cancelled,
        Failed(s) => Failed(s),
        Sink(obj_core::JsonExportError::Io(e)) => Sink(e),
        Sink(obj_core::JsonExportError::Record(e)) => Failed(e.to_string()),
    }
}
