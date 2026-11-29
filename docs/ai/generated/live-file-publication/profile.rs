//! Same fixture, source order, schemas and lookup probes for main and live builds.
#[path = "musenalm/fixture.rs"]
mod fixture;
use obj_core::{BuildOptions, Settings};
use obj_loader_json::JsonLoader;
use std::{error::Error, hint::black_box, num::NonZeroUsize, path::PathBuf, time::Instant};

fn main() -> Result<(), Box<dyn Error>> {
    let arg = std::env::args().nth(1).unwrap();
    let specs = if arg == "musenalm" {
        fixture::schemas()?
    } else {
        vec![(
            "reviews".into(),
            PathBuf::from(arg),
            Settings {
                fields: vec!["rating".parse()?, "helpful_vote".parse()?],
                auto_fts: true,
            },
        )]
    };
    let mut inputs = Vec::new();
    for (_, path, schema) in specs {
        let path = path.canonicalize()?;
        let ids = std::fs::read_dir(&path)?
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "json"))
            .take(512)
            .map(|p| p.file_stem().unwrap().to_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        inputs.push((path, schema, ids));
    }
    let rt = tokio::runtime::Runtime::new()?;
    let mut collections = Vec::new();
    let options = BuildOptions {
        max_workers: NonZeroUsize::new(10),
    };
    let mut first_file = None;
    let mut first_segment = None;
    let start = Instant::now();
    for (path, schema, ids) in inputs {
        let loader = JsonLoader::new(path)?;
        #[cfg(live)]
        let col = rt.block_on(async {
            let session = loader.start(schema, options)?;
            if first_segment.is_none() {
                let mut rx = session.subscribe();
                loop {
                    let progress = session.progress();
                    if progress.visible_files > 0 {
                        first_file.get_or_insert_with(|| start.elapsed().as_nanos());
                    }
                    if progress.records > 0 {
                        first_segment = Some(start.elapsed().as_nanos());
                        break;
                    }
                    if progress.state != obj_core::ingestion::BuildState::Building {
                        break;
                    }
                    rx.changed().await.unwrap();
                }
            }
            session.finish().await
        })?;
        #[cfg(not(live))]
        let col = {
            let col = rt.block_on(loader.load(schema, options))?;
            if col.catalog().len() > 0 {
                first_file.get_or_insert_with(|| start.elapsed().as_nanos());
                first_segment.get_or_insert_with(|| start.elapsed().as_nanos());
            }
            col
        };
        #[cfg(live)]
        assert!(col.failed_files().is_empty());
        collections.push((col, ids));
    }
    let build = start.elapsed().as_nanos();
    let mut id_ns = 0;
    let mut range_ns = 0;
    let mut n = 0;
    let mut records = 0;
    for (col, ids) in &collections {
        records += col.catalog().len();
        let start = Instant::now();
        let hits: Vec<_> = ids
            .iter()
            .flat_map(|id| col.catalog().metadata(black_box(id)))
            .collect();
        id_ns += start.elapsed().as_nanos();
        assert_eq!(hits.len(), ids.len());
        let start = Instant::now();
        for h in &hits {
            assert_eq!(
                col.catalog().record_id(black_box(h.path), h.range.clone()),
                Some(h.id)
            );
        }
        range_ns += start.elapsed().as_nanos();
        n += hits.len();
    }
    println!(
        "{}",
        serde_json::json!({"records":records,"first_file_ns":first_file,"first_segment_ns":first_segment,
        "build_ns":build,"id_lookup_ns":id_ns/n as u128,"range_lookup_ns":range_ns/n as u128,"probes":n})
    );
    Ok(())
}
