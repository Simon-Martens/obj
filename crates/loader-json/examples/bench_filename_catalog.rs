//! Compare name discovery, versioned ingestion and filename-only ingestion on Musenalm.
#[path = "musenalm/fixture.rs"]
mod fixture;

use obj_core::{BuildOptions, FileCollection, FileLoader, Query};
use obj_loader_json::JsonLoader;
use serde_json::json;
use std::{convert::Infallible, error::Error, hint::black_box, time::Instant};

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let [source, indexes] = args.as_slice() else {
        return Err(
            "usage: bench_filename_catalog <names|versioned|filename-only> <no-index|no-fts|full>"
                .into(),
        );
    };
    if !matches!(source.as_str(), "names" | "versioned" | "filename-only")
        || !matches!(indexes.as_str(), "no-index" | "no-fts" | "full")
        || (source == "names" && indexes != "no-index")
    {
        return Err("invalid source or index configuration".into());
    }
    let schemas = fixture::schemas()?;
    let options = BuildOptions {
        max_workers: std::env::var("PROFILE_WORKERS")
            .ok()
            .map(|v| v.parse())
            .transpose()?,
    };
    let runtime = tokio::runtime::Runtime::new()?;
    let mut collections = Vec::new();
    let mut names = Vec::new();
    let started = Instant::now();
    for (_, path, mut settings) in schemas {
        let loader = JsonLoader::new(path)?;
        if source == "names" {
            names.push(runtime.block_on(loader.files())?);
            continue;
        }
        if indexes != "full" {
            settings.auto_fts = false;
        }
        if indexes == "no-index" {
            settings.fields.clear();
        }
        let collection = if source == "filename-only" {
            runtime.block_on(FileCollection::build_filename_only(
                loader, settings, options,
            ))?
        } else {
            runtime.block_on(loader.load(settings, options))?
        };
        collections.push(collection);
    }
    let elapsed = started.elapsed();

    // The timer ends with all catalogs resident. Verify IDs, byte ranges and reverse lookups outside it.
    let mut counts = Vec::new();
    let mut bytes = 0;
    for paths in black_box(&names) {
        counts.push(paths.len());
    }
    for collection in &collections {
        let catalog = collection.catalog();
        let result = runtime.block_on(collection.execute(Query::default(), |hit| {
            assert_eq!(hit.version.is_some(), source == "versioned");
            assert_eq!(hit.range.start, 0);
            assert_eq!(hit.path.file_stem().unwrap().to_str(), Some(hit.id));
            assert_eq!(catalog.record_id(hit.path, hit.range.clone()), Some(hit.id));
            bytes += hit.range.end;
            Ok::<_, Infallible>(())
        }))?;
        assert_eq!(result.emitted as usize, catalog.len());
        counts.push(catalog.len());
    }
    assert_eq!(counts, [4010, 133948, 4928, 4180, 8, 210, 1202]);
    if source != "names" {
        assert_eq!(bytes, 193_297_230);
    }
    println!(
        "{}",
        json!({"source":source,"indexes":indexes,"workers":options.max_workers,
        "elapsed_ns":elapsed.as_nanos(),"counts":counts,"record_bytes":bytes})
    );
    Ok(())
}
