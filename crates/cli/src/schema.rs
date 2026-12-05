use crate::{
    ExitCode,
    args::{Arguments, OutputFormat},
    config::WorkspaceConfig,
    runner::{self, OpenedWorkspace},
};
use obj_core::{CancelToken, CompiledSchema, Schema, SchemaOptions};
use std::{collections::BTreeMap, io::Write, path::Path, sync::Arc};

/// Schemas selected explicitly for this invocation.
pub(crate) struct ActiveSchemas {
    pub schemas: BTreeMap<String, Arc<CompiledSchema>>,
    pub options: SchemaOptions,
}
impl ActiveSchemas {
    pub fn resolve(
        args: &Arguments,
        cwd: &Path,
        config: &WorkspaceConfig,
        names: &[String],
    ) -> Result<Option<Self>, String> {
        if !args.schema_requested() {
            return Ok(None);
        }
        let override_schema = args
            .schema
            .as_ref()
            .map(|p| {
                let path = cwd.join(p);
                let bytes = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
                let schema: Schema = serde_json::from_slice(&bytes)
                    .map_err(|e| format!("{}: {e}", path.display()))?;
                schema.compile().map(Arc::new).map_err(|e| e.to_string())
            })
            .transpose()?;
        let mut schemas = BTreeMap::new();
        for spec in &config.collections {
            if names.contains(&spec.name)
                && let Some(s) = override_schema.as_ref().or(spec.schema.as_ref())
            {
                schemas.insert(spec.name.clone(), s.clone());
            }
        }
        if schemas.is_empty() {
            return Err(
                "no schema configured; pass --schema <FILE> or configure schema in obj.json".into(),
            );
        }
        Ok(Some(Self {
            schemas,
            options: SchemaOptions {
                mode: args.schema_mode.unwrap_or_default().into(),
                check_filesystem: args.check_fs,
                strict_scalar_tags: args.strict_schema_tags,
                allow_scan: !args.no_schema_scan,
                ..Default::default()
            },
        }))
    }
}

pub(crate) async fn summarize(
    ws: &OpenedWorkspace,
    args: &Arguments,
    cancel: &CancelToken,
    mut writer: impl Write,
) -> Result<ExitCode, String> {
    let active = ws.validation.as_ref().expect("validate resolves schemas");
    let mut query = runner::build_query(
        args.query.as_deref(),
        args.fts.as_deref(),
        args.case_sensitive,
        Vec::new(),
        0,
        None,
    )?;
    runner::append_tag_filters(&mut query, &args.tags)?;
    if let Some(p) = &args.regex {
        query.terms.push(runner::regex_term(p, args.case_sensitive));
    }
    let query = Arc::new(query);
    let mut invalid = false;
    let mut summaries = Vec::new();
    for (name, schema) in &active.schemas {
        let result = ws
            .index
            .validate(
                name,
                schema.clone(),
                active.options.clone(),
                Some(query.clone()),
                cancel,
            )
            .await
            .map_err(|e| e.to_string())?;
        invalid |= result.invalid > 0;
        if args.format == OutputFormat::Table {
            write_table(&mut writer, name, &result)?;
        } else {
            let mut row = serde_json::to_value(result).map_err(|e| e.to_string())?;
            row["collection"] = name.clone().into();
            if args.format == OutputFormat::Json {
                summaries.push(row);
            } else {
                writeln!(writer, "{row}").map_err(|e| e.to_string())?;
            }
        }
    }
    if args.format == OutputFormat::Json {
        let array = serde_json::Value::Array(summaries);
        let encoded = if args.pretty {
            serde_json::to_string_pretty(&array)
        } else {
            serde_json::to_string(&array)
        }
        .map_err(|e| e.to_string())?;
        writeln!(writer, "{encoded}").map_err(|e| e.to_string())?;
    }
    writer.flush().map_err(|e| e.to_string())?;
    Ok(if invalid {
        ExitCode::VALIDATION_FAILED
    } else {
        ExitCode::Success
    })
}

fn write_table(
    mut writer: impl Write,
    name: &str,
    result: &obj_core::SchemaSummary,
) -> Result<(), String> {
    writeln!(
        writer,
        "{name}\n{:<30}  {:<18}  VIOLATIONS",
        "PATH", "ROUTE"
    )
    .map_err(|e| e.to_string())?;
    for rule in &result.by_rule {
        writeln!(
            writer,
            "{:<30}  {:<18}  {}",
            rule.path.to_string(),
            serde_json::to_value(rule.route).unwrap().as_str().unwrap(),
            rule.violating_records
        )
        .map_err(|e| e.to_string())?;
    }
    writeln!(
        writer,
        "{}/{} valid, {} invalid",
        result.valid, result.checked, result.invalid
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}
