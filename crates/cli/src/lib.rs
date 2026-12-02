//! Command-line and interactive terminal explorer for `obj` JSON collections.

pub mod args;
pub mod config;
mod export_io;
pub mod output;
pub mod runner;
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
    Arguments = 2,
    Cancelled = 130,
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
    run_pipeline(args, cwd, writer, cancel).await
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
    let config = match WorkspaceConfig::resolve(args, cwd) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("obj: {err}");
            return ExitCode::Arguments;
        }
    };
    let selected = match config.selected_names(&args.collection) {
        Ok(names) => names,
        Err(err) => {
            eprintln!("obj: {err}");
            return ExitCode::Arguments;
        }
    };
    let explicit_sort = match args.parsed_sort() {
        Ok(sort) => sort,
        Err(err) => {
            eprintln!("obj: {err}");
            return ExitCode::Arguments;
        }
    };
    let mut source = match QueryLineSource::open(args) {
        Ok(src) => src,
        Err(err) => {
            eprintln!("obj: {err}");
            return ExitCode::Operation;
        }
    };
    let ws = match OpenedWorkspace::open_or_build(config, args.refresh, args.rebuild, args.compact)
        .await
    {
        Ok(ws) => ws,
        Err(err) => {
            eprintln!("obj: {err}");
            return ExitCode::Operation;
        }
    };
    if args.diagnostic {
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

    let delivery = if args.locator_only || args.format == OutputFormat::Ids {
        FileDelivery::Locator
    } else {
        FileDelivery::Record
    };
    let default_collation = ws.config.scope_collation(
        ws.config
            .collections
            .iter()
            .filter(|s| selected.contains(&s.name)),
    );
    let table_cols = default_table_columns(&ws, &selected);
    let mut out = OutputWriter::with_options(
        BufWriter::with_capacity(64 * 1024, writer),
        output::OutputOptions {
            format: args.format,
            diagnostic: args.diagnostic,
            pretty: args.pretty,
            envelope: args.envelope,
            relations: args.relation_json_mode(),
        },
    );
    if let Err(err) = out.write_run_start(&ws, &selected) {
        return io_exit(err);
    }

    if args.fields {
        for name in &selected {
            let collection = ws.index.collection(name).unwrap();
            if let Err(e) = out.write_fields(
                name,
                collection.known_fields(),
                collection.id_fields(),
                collection.relations(),
            ) {
                return io_exit(e);
            }
        }
        return out
            .write_run_done(0, 0, started.elapsed().as_nanos())
            .map_or_else(io_exit, |_| ExitCode::Success);
    }
    let mut query_id = 0u64;
    let mut queries_ok = 0u64;
    let mut queries_err = 0u64;
    loop {
        if cancel.is_cancelled() {
            return ExitCode::Cancelled;
        }
        let req = match source.next_request() {
            Ok(Some(req)) => req,
            Ok(None) => break,
            Err(err) => {
                eprintln!("obj: {err}");
                queries_err += 1;
                break;
            }
        };
        query_id += 1;
        let mut query = match build_query(
            req.filter.as_deref(),
            req.fts.as_deref(),
            args.case_sensitive,
            explicit_sort.clone(),
            args.offset,
            args.limit,
        ) {
            Ok(q) => q,
            Err(err) => {
                eprintln!("obj: query {query_id}: {err}");
                let _ = out.write_query_error(query_id, &req.display, &err);
                queries_err += 1;
                continue;
            }
        };
        runner::apply_default_collation(&mut query, default_collation);
        if let Some(pattern) = &args.regex {
            query
                .terms
                .push(runner::regex_term(pattern, args.case_sensitive));
        }
        if let Some(request) = args.facet_request(&query) {
            match runner::index_facets(&ws.index, &selected, &request, cancel).await {
                Ok(page) => {
                    if let Err(e) = out.write_facets(query_id, &request.path, page) {
                        return io_exit(e);
                    }
                    queries_ok += 1;
                }
                Err(obj_core::Error::Cancelled) => return ExitCode::Cancelled,
                Err(e) => {
                    eprintln!("obj: {e}");
                    if let Err(e) = out.write_query_error(query_id, &req.display, &e.to_string()) {
                        return io_exit(e);
                    }
                    queries_err += 1;
                }
            }
            continue;
        }
        let evidence =
            if args.format == OutputFormat::Table && !args.evidence && !query.terms.is_empty() {
                runner::SectionEvidence::RawTable
            } else {
                args.evidence
                    .then(obj_core::EvidenceOptions::default)
                    .into()
            };
        if matches!(
            args.format,
            OutputFormat::Ndjson | OutputFormat::Compact | OutputFormat::Json
        ) {
            match out
                .stream_query(
                    &ws,
                    &selected,
                    &query,
                    delivery,
                    evidence,
                    cancel,
                    query_id,
                    &req.display,
                )
                .await
            {
                Ok(summary) => {
                    queries_ok += 1;
                    if args.diagnostic {
                        eprintln!("obj: {}", output::format_stream_diagnostic_line(&summary));
                    }
                }
                Err(runner::StreamError::Sink(e)) => return io_exit(e),
                Err(runner::StreamError::Cancelled) => return ExitCode::Cancelled,
                Err(runner::StreamError::Failed(e)) => {
                    eprintln!("obj: query {query_id}: {e}");
                    if let Err(err) = out.write_query_error(query_id, &req.display, &e) {
                        return io_exit(err);
                    }
                    queries_err += 1;
                }
            }
            continue;
        }
        match ws
            .execute_sections(&selected, &query, delivery, evidence, cancel)
            .await
        {
            Ok(res) => {
                if args.diagnostic {
                    eprintln!("obj: {}", format_diagnostic_line(&res));
                }
                if let Err(err) = out.write_query_result(query_id, &req.display, &res, &table_cols)
                {
                    return io_exit(err);
                }
                queries_ok += 1;
            }
            Err(runner::RunError::Cancelled) => return ExitCode::Cancelled,
            Err(runner::RunError::Failed(err)) => {
                eprintln!("obj: query {query_id}: {err}");
                let _ = out.write_query_error(query_id, &req.display, &err);
                queries_err += 1;
            }
        }
    }

    if let Err(err) = out.write_run_done(queries_ok, queries_err, started.elapsed().as_nanos()) {
        return io_exit(err);
    }
    if queries_err > 0 {
        ExitCode::Operation
    } else {
        ExitCode::Success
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
