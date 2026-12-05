//! Command-line and interactive terminal explorer for `obj` JSON collections.

pub mod args;
pub mod config;
mod export_io;
pub mod output;
pub mod runner;
mod schema;
#[cfg(feature = "tui")]
pub mod tui;

use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::time::Instant;

use obj_core::FileDelivery;

use crate::args::{Arguments, OutputFormat};
use crate::config::WorkspaceConfig;
use crate::output::{OutputWriter, default_table_columns, format_diagnostic_line, format_ms};
use crate::runner::{OpenedWorkspace, QueryLineSource, build_query};

/// Process exit codes returned by the `obj` CLI.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExitCode {
    Success = 0,
    Operation = 1,
    /// Invalid CLI arguments, or schema validation found invalid records (`--validate`).
    Arguments = 2,
    Cancelled = 130,
}

impl ExitCode {
    /// Exit code `2` when `--validate` reports one or more invalid records.
    pub const VALIDATION_FAILED: Self = Self::Arguments;
}

/// Run the non-interactive CLI pipeline against `cwd`, writing formatted output to `writer`.
pub async fn run_cli<W: Write>(args: &Arguments, cwd: &Path, writer: W) -> ExitCode {
    run_cli_with_cancel(args, cwd, writer, &obj_core::CancelToken::none()).await
}

/// Run the CLI with cooperative request cancellation.
pub async fn run_cli_with_cancel<W: Write>(
    args: &Arguments,
    cwd: &Path,
    writer: W,
    cancel: &obj_core::CancelToken,
) -> ExitCode {
    if let Err(e) = args.validate() {
        eprintln!("obj: {e}");
        return ExitCode::Arguments;
    }
    if let Some(path) = args.output.as_deref().filter(|p| *p != Path::new("-")) {
        let target = cwd.join(path);
        let mut atomic = match export_io::AtomicFileWriter::create(&target) {
            Ok(w) => w,
            Err(e) => {
                eprintln!("obj: {}: {e}", target.display());
                return ExitCode::Operation;
            }
        };
        let exit = run_pipeline(args, cwd, &mut atomic, cancel).await;
        if cancel.is_cancelled() {
            return ExitCode::Cancelled;
        }
        if exit == ExitCode::Success
            && let Err(e) = atomic.commit()
        {
            eprintln!("obj: {}: {e}", target.display());
            return ExitCode::Operation;
        }
        return exit;
    }
    run_pipeline(
        args,
        cwd,
        BufWriter::with_capacity(64 * 1024, writer),
        cancel,
    )
    .await
}
async fn run_pipeline<W: Write>(
    args: &Arguments,
    cwd: &Path,
    writer: W,
    cancel: &obj_core::CancelToken,
) -> ExitCode {
    if cancel.is_cancelled() {
        return ExitCode::Cancelled;
    }
    let started = Instant::now();
    let (ws, selected, sort, source) = match prepare(args, cwd, cancel).await {
        Ok(run) => run,
        Err(code) => return code,
    };
    if args.validate {
        return schema::summarize(&ws, args, cancel, writer)
            .await
            .unwrap_or_else(|e| {
                eprintln!("obj: {e}");
                if cancel.is_cancelled() {
                    ExitCode::Cancelled
                } else {
                    ExitCode::Operation
                }
            });
    }
    if args.diagnostic {
        report_startup(&ws, &selected);
    }
    let mut out = OutputWriter::with_options(
        writer,
        output::OutputOptions {
            format: args.format,
            diagnostic: args.diagnostic,
            pretty: args.pretty,
            envelope: args.envelope || ws.validation.is_some(),
            relations: args.relation_json_mode(),
        },
    );
    if let Err(e) = out.write_run_start(&ws, &selected) {
        return io_exit(e);
    }
    if args.fields {
        return write_fields(&ws, &selected, &mut out)
            .and_then(|()| out.write_run_done(0, 0, started.elapsed().as_nanos()))
            .map_or_else(io_exit, |()| ExitCode::Success);
    }
    let collation = ws.config.scope_collation(
        ws.config
            .collections
            .iter()
            .filter(|s| selected.contains(&s.name)),
    );
    let run = QueryRun {
        ws: &ws,
        selected: &selected,
        args,
        cancel,
        sort,
        collation,
        columns: default_table_columns(&ws, &selected),
    };
    run.write_queries(source, &mut out, started).await
}

async fn prepare(
    args: &Arguments,
    cwd: &Path,
    cancel: &obj_core::CancelToken,
) -> Result<
    (
        OpenedWorkspace,
        Vec<String>,
        Vec<obj_core::Sort>,
        QueryLineSource,
    ),
    ExitCode,
> {
    let argument = |err: String| {
        eprintln!("obj: {err}");
        ExitCode::Arguments
    };
    let operation = |err: String| {
        eprintln!("obj: {err}");
        ExitCode::Operation
    };
    let config = WorkspaceConfig::resolve(args, cwd).map_err(|e| {
        if args.validate {
            operation(e)
        } else {
            argument(e)
        }
    })?;
    let selected = config.selected_names(&args.collection).map_err(argument)?;
    let sort = args.parsed_sort().map_err(argument)?;
    let source = QueryLineSource::open(args).map_err(operation)?;
    let validation =
        schema::ActiveSchemas::resolve(args, cwd, &config, &selected).map_err(operation)?;
    let mut ws = OpenedWorkspace::open_or_build_cancellable(
        config,
        args.refresh,
        args.rebuild,
        args.compact,
        cancel,
    )
    .await
    .map_err(|err| match err {
        runner::RunError::Cancelled => ExitCode::Cancelled,
        runner::RunError::Failed(msg) => operation(msg),
    })?;
    ws.validation = validation;
    Ok((ws, selected, sort, source))
}

fn write_fields(
    ws: &OpenedWorkspace,
    names: &[String],
    out: &mut OutputWriter<impl Write>,
) -> io::Result<()> {
    for name in names {
        let col = ws.index.collection(name).expect("selected collection");
        out.write_fields(name, col.known_fields(), col.id_fields(), col.relations())?;
    }
    Ok(())
}

fn report_startup(ws: &OpenedWorkspace, selected: &[String]) {
    eprintln!(
        "obj: startup={} ({}ms) collections={}",
        ws.startup_mode.as_str(),
        format_ms(ws.startup_ns),
        selected.join(",")
    );
    for (name, r) in &ws.refreshed {
        eprintln!(
            "obj: refresh[{name}] unchanged={} meta_only={} updated={} added={} removed={} ({}ms)",
            r.files_unchanged,
            r.files_metadata_only,
            r.files_updated,
            r.files_added,
            r.files_removed,
            format_ms(r.elapsed_ns),
        );
    }
    for (name, c) in &ws.compacted {
        eprintln!(
            "obj: compact[{name}] segs={}->{} reused={} rebuilt={} reclaimed={} ({}ms)",
            c.segments_before,
            c.segments_after,
            c.segments_reused,
            c.segments_rebuilt,
            c.tombstones_reclaimed,
            format_ms(c.elapsed_ns),
        );
    }
}

/// Workspace, scope and formatting settings shared by every request in one CLI run.
struct QueryRun<'a> {
    ws: &'a OpenedWorkspace,
    selected: &'a [String],
    args: &'a Arguments,
    cancel: &'a obj_core::CancelToken,
    sort: Vec<obj_core::Sort>,
    collation: Option<&'a obj_core::SortCollation>,
    columns: Vec<String>,
}

impl QueryRun<'_> {
    async fn write_queries(
        &self,
        mut source: QueryLineSource,
        out: &mut OutputWriter<impl Write>,
        started: Instant,
    ) -> ExitCode {
        use runner::StreamError;
        let (mut ok, mut errors) = (0, 0);
        loop {
            if self.cancel.is_cancelled() {
                return ExitCode::Cancelled;
            }
            let req = match source.next_request() {
                Ok(Some(req)) => req,
                Ok(None) => break,
                Err(err) => {
                    eprintln!("obj: {err}");
                    errors += 1;
                    break;
                }
            };
            let id = ok + errors + 1;
            match self.write_query(id, &req, out).await {
                Ok(()) => ok += 1,
                Err(StreamError::Cancelled) => return ExitCode::Cancelled,
                Err(StreamError::Sink(err)) => return io_exit(err),
                Err(StreamError::Failed(err)) => {
                    eprintln!("obj: query {id}: {err}");
                    if let Err(e) = out.write_query_error(id, &req.display, &err) {
                        return io_exit(e);
                    }
                    errors += 1;
                }
            }
        }
        if let Err(e) = out.write_run_done(ok, errors, started.elapsed().as_nanos()) {
            return io_exit(e);
        }
        if errors == 0 {
            ExitCode::Success
        } else {
            ExitCode::Operation
        }
    }

    fn query(&self, req: &runner::QueryRequest) -> Result<obj_core::Query<'static>, String> {
        let args = self.args;
        let mut query = build_query(
            req.filter.as_deref(),
            req.fts.as_deref(),
            args.case_sensitive,
            self.sort.clone(),
            args.offset,
            args.limit,
        )?;
        runner::append_tag_filters(&mut query, &args.tags)?;
        runner::apply_default_collation(&mut query, self.collation);
        if let Some(pattern) = &args.regex {
            query
                .terms
                .push(runner::regex_term(pattern, args.case_sensitive));
        }
        Ok(query)
    }

    async fn write_query(
        &self,
        id: u64,
        req: &runner::QueryRequest,
        out: &mut OutputWriter<impl Write>,
    ) -> Result<(), runner::StreamError<io::Error>> {
        use runner::StreamError::{Cancelled, Failed, Sink};
        let args = self.args;
        let query = self.query(req).map_err(Failed)?;
        if let Some(request) = args.facet_request(&query) {
            let page = runner::index_facets(&self.ws.index, self.selected, &request, self.cancel)
                .await
                .map_err(|e| {
                    if e == obj_core::Error::Cancelled {
                        Cancelled
                    } else {
                        Failed(e.to_string())
                    }
                })?;
            return out.write_facets(id, &request.path, page).map_err(Sink);
        }
        let evidence =
            if args.format == OutputFormat::Table && !args.evidence && !query.terms.is_empty() {
                runner::SectionEvidence::RawTable
            } else {
                args.evidence
                    .then(obj_core::EvidenceOptions::default)
                    .into()
            };
        let delivery = if args.locator_only || args.format == OutputFormat::Ids {
            FileDelivery::Locator
        } else {
            FileDelivery::Record
        };
        if matches!(
            args.format,
            OutputFormat::Json | OutputFormat::Compact | OutputFormat::Ndjson
        ) {
            let summary = out
                .stream_query(
                    self.ws,
                    self.selected,
                    &query,
                    delivery,
                    evidence,
                    self.cancel,
                    id,
                    &req.display,
                )
                .await?;
            if args.diagnostic {
                eprintln!("obj: {}", output::format_stream_diagnostic_line(&summary));
            }
        } else {
            let result = self
                .ws
                .query(self.selected, &query)
                .delivery(delivery)
                .section_evidence(evidence)
                .cancel(self.cancel)
                .run()
                .await?;
            if args.diagnostic {
                eprintln!("obj: {}", format_diagnostic_line(&result));
            }
            out.write_query_result(id, &req.display, &result, &self.columns)
                .map_err(Sink)?;
        }
        Ok(())
    }
}

fn io_exit(err: io::Error) -> ExitCode {
    if err.kind() == io::ErrorKind::BrokenPipe {
        ExitCode::Success
    } else {
        eprintln!("obj: output error: {err}");
        ExitCode::Operation
    }
}
