//! Interactive TUI JSON export modal state and async streaming export worker.

use std::io::Write;
use std::path::PathBuf;
use std::time::Instant;

use obj_core::{
    CancelToken, EvidenceOptions, FileDelivery, JsonExportError, JsonOptions, JsonStreamFormat,
    JsonStreamWriter, JsonStyle, Query, RelationJsonMode,
};
use obj_loader_json::JsonIndex;

use crate::export_io::AtomicFileWriter;
use crate::runner::{OwnedHit, OwnedRawHit, SectionEvidence, StreamError};
use crate::tui::input::Input;

/// Whether the TUI exports all matches of the current query or only the selected record.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExportScope {
    AllMatches,
    SelectedRecord,
}

/// Output JSON format selectable in the TUI Export overlay.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExportFormat {
    JsonPretty,
    JsonCompact,
    Ndjson,
}

/// Whether exported JSON contains bare records or metadata+evidence envelopes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExportPayload {
    RecordsOnly,
    MetadataEnvelope,
}

/// Focusable row inside `Overlay::Export`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExportField {
    Path,
    Scope,
    Format,
    Payload,
}

/// UI state for the interactive `Overlay::Export` modal.
#[derive(Clone, Debug)]
pub struct ExportModalState {
    pub path: Input,
    pub path_edited: bool,
    pub scope: ExportScope,
    pub format: ExportFormat,
    pub payload: ExportPayload,
    pub focus: ExportField,
    pub can_export_selected: bool,
    pub total_matches: u64,
    pub selected_collection: Option<String>,
    pub selected_id: Option<String>,
}

/// Telemetry returned when a background TUI export completes.
#[derive(Clone, Debug)]
pub struct ExportOutcome {
    pub path: PathBuf,
    pub records: u64,
    pub bytes: u64,
    pub elapsed_ns: u128,
}

/// Failure from a background TUI export task.
#[derive(Clone, Debug)]
pub enum ExportRunError {
    Cancelled,
    Failed(String),
}
/// Self-contained snapshot passed to the Tokio export task (zero borrowing from `App`).
pub enum ExportJob {
    AllMatches {
        index: JsonIndex,
        collections: Vec<String>,
        query: Query<'static>,
        include_evidence: bool,
    },
    LiveRecord {
        index: JsonIndex,
        hit: OwnedHit,
    },
    StandaloneRecord {
        hit: OwnedHit,
    },
    RawFallback {
        index: JsonIndex,
        hit: OwnedRawHit,
    },
}

fn sanitize_filename_segment(raw: &str) -> String {
    let name: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .skip_while(|c| *c == '.')
        .take(48)
        .collect();
    if name.is_empty() {
        "record".into()
    } else {
        name
    }
}

fn default_filename(
    scope: ExportScope,
    format: ExportFormat,
    col: Option<&str>,
    id: Option<&str>,
) -> String {
    let ext = if format == ExportFormat::Ndjson {
        "ndjson"
    } else {
        "json"
    };
    match scope {
        ExportScope::AllMatches => format!("obj-export.{ext}"),
        ExportScope::SelectedRecord => format!(
            "{}-{}.{ext}",
            sanitize_filename_segment(col.unwrap_or("record")),
            sanitize_filename_segment(id.unwrap_or("item"))
        ),
    }
}
impl ExportModalState {
    pub fn new(
        scope: ExportScope,
        total_matches: u64,
        selected_collection: Option<String>,
        selected_id: Option<String>,
    ) -> Self {
        let can_export_selected = selected_collection.is_some();
        let scope = if can_export_selected {
            scope
        } else {
            ExportScope::AllMatches
        };
        let format = ExportFormat::JsonPretty;
        let path = Input::with_text(default_filename(
            scope,
            format,
            selected_collection.as_deref(),
            selected_id.as_deref(),
        ));
        Self {
            path,
            path_edited: false,
            scope,
            format,
            payload: ExportPayload::RecordsOnly,
            focus: ExportField::Path,
            can_export_selected,
            total_matches,
            selected_collection,
            selected_id,
        }
    }
    pub fn next_field(&mut self) {
        self.move_focus(1);
    }
    pub fn prev_field(&mut self) {
        self.move_focus(3);
    }
    fn move_focus(&mut self, step: usize) {
        use ExportField::*;
        self.focus = [Path, Scope, Format, Payload][(self.focus as usize + step) % 4];
    }
    pub fn toggle_focused(&mut self, forward: bool) {
        match self.focus {
            ExportField::Scope if self.can_export_selected => {
                self.scope = match self.scope {
                    ExportScope::AllMatches => ExportScope::SelectedRecord,
                    ExportScope::SelectedRecord => ExportScope::AllMatches,
                };
            }
            ExportField::Format => {
                use ExportFormat::*;
                self.format = [JsonPretty, JsonCompact, Ndjson]
                    [(self.format as usize + if forward { 1 } else { 2 }) % 3];
            }
            ExportField::Payload => {
                self.payload = match self.payload {
                    ExportPayload::RecordsOnly => ExportPayload::MetadataEnvelope,
                    ExportPayload::MetadataEnvelope => ExportPayload::RecordsOnly,
                };
                return;
            }
            _ => return,
        }
        if !self.path_edited {
            self.path.set_text(default_filename(
                self.scope,
                self.format,
                self.selected_collection.as_deref(),
                self.selected_id.as_deref(),
            ));
        }
    }
}

fn failed(e: impl std::fmt::Display) -> ExportRunError {
    ExportRunError::Failed(e.to_string())
}
fn stream_error(e: StreamError<JsonExportError>) -> ExportRunError {
    match e {
        StreamError::Cancelled => ExportRunError::Cancelled,
        StreamError::Failed(s) => ExportRunError::Failed(s),
        StreamError::Sink(e) => failed(e),
    }
}

async fn write_matches(
    index: JsonIndex,
    collections: Vec<String>,
    query: Query<'static>,
    evidence: bool,
    metadata: bool,
    cancel: &CancelToken,
    mut stream: JsonStreamWriter<&mut AtomicFileWriter>,
) -> Result<u64, ExportRunError> {
    let names = collections.iter().map(String::as_str).collect::<Vec<_>>();
    let ev = SectionEvidence::All((evidence && metadata).then(EvidenceOptions::default));
    crate::runner::stream_on_index_with_options(
        &index,
        &names,
        &query,
        FileDelivery::Record,
        ev,
        cancel,
        |col, r| stream.write_file_result(Some(col), &r, metadata),
        |_, _| Ok(()),
    )
    .await
    .map_err(stream_error)?;
    let records = stream.count();
    stream.finish().map_err(failed)?;
    Ok(records)
}

async fn write_selected(
    job: ExportJob,
    file: &mut AtomicFileWriter,
    opts: &JsonOptions,
    meta: bool,
) -> Result<(), ExportRunError> {
    match job {
        ExportJob::LiveRecord { index, hit } => {
            let col = index
                .collection(&hit.collection)
                .ok_or_else(|| failed("selected collection missing"))?;
            if meta {
                crate::runner::deliver_winner(
                    col,
                    hit.file_hit(),
                    hit.evidence.clone(),
                    FileDelivery::Record,
                    |r| obj_core::write_file_result_json(Some(&hit.collection), &r, file, opts),
                )
                .await
                .map_err(stream_error)?;
            } else {
                col.write_handle_json(hit.handle, file, opts)
                    .await
                    .map_err(failed)?;
            }
        }
        ExportJob::StandaloneRecord { hit } => {
            let val = hit
                .value
                .as_ref()
                .ok_or_else(|| failed("standalone file could not be parsed as structured JSON"))?;
            if meta {
                let r = obj_core::FileResult {
                    validation: None,
                    hit: hit.file_hit(),
                    record: Some(val),
                    payload: None,
                    evidence: hit.evidence.clone(),
                };
                obj_core::write_file_result_json(Some(&hit.collection), &r, file, opts)
                    .map_err(failed)?;
            } else {
                obj_core::write_record_json_with(val, file, opts).map_err(failed)?;
            }
        }
        ExportJob::RawFallback { index, hit } => {
            let loaded;
            let bytes = if let Some(bytes) = hit.payload.as_deref() {
                bytes
            } else {
                let col = index
                    .collection(&hit.collection)
                    .ok_or_else(|| failed("selected collection missing"))?;
                loaded = col.load_raw_bytes(hit.handle).await.map_err(failed)?;
                &loaded
            };
            let r = obj_core::RawFallbackResult {
                hit: hit.file_hit(),
                payload: Some(bytes),
                error: hit.error.as_deref(),
                failure_kind: hit.failure_kind,
                evidence: hit.evidence.clone(),
            };
            obj_core::write_raw_fallback_result_json(Some(&hit.collection), &r, file, opts)
                .map_err(failed)?;
        }
        ExportJob::AllMatches { .. } => unreachable!("all matches use the stream writer"),
    }
    file.write_all(b"\n").map_err(failed)
}

/// Export a snapshot into a sibling temporary file and publish only a completed result.
pub async fn run_export_job(
    job: ExportJob,
    dest: PathBuf,
    format: ExportFormat,
    payload: ExportPayload,
    cancel: CancelToken,
) -> Result<ExportOutcome, ExportRunError> {
    let started = Instant::now();
    let file_error = |e| failed(format!("{}: {e}", dest.display()));
    let mut file = AtomicFileWriter::create(&dest).map_err(file_error)?;
    let meta = payload == ExportPayload::MetadataEnvelope;
    let records = match job {
        ExportJob::AllMatches {
            index,
            collections,
            query,
            include_evidence,
        } => {
            let fmt = match format {
                ExportFormat::JsonPretty => JsonStreamFormat::JsonArrayPretty,
                ExportFormat::JsonCompact => JsonStreamFormat::JsonArray,
                ExportFormat::Ndjson => JsonStreamFormat::Ndjson,
            };
            let stream = JsonStreamWriter::new(&mut file, fmt, RelationJsonMode::Object);
            let count = write_matches(
                index,
                collections,
                query,
                include_evidence,
                meta,
                &cancel,
                stream,
            )
            .await?;
            if fmt == JsonStreamFormat::JsonArray {
                file.write_all(b"\n").map_err(failed)?;
            }
            count
        }
        selected => {
            let style = if format == ExportFormat::JsonPretty {
                JsonStyle::pretty()
            } else {
                JsonStyle::Compact
            };
            let opts = JsonOptions {
                style,
                relations: RelationJsonMode::Object,
            };
            write_selected(selected, &mut file, &opts, meta).await?;
            1
        }
    };
    cancel.check().map_err(|_| ExportRunError::Cancelled)?;
    let bytes = file.commit().map_err(file_error)?;
    Ok(ExportOutcome {
        path: dest,
        records,
        bytes,
        elapsed_ns: started.elapsed().as_nanos(),
    })
}
