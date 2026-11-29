//! Load every collection specified under examples/musenalm/.objekte/collections.
//! cargo run --release -p obj-loader-json --example musenalm
use obj_core::{BuildOptions, Path, PathStep, Settings};
use obj_loader_json::JsonLoader;
use serde::Deserialize;
use std::{collections::BTreeMap, error::Error, fs, path::PathBuf};

/// Fixture-specific annotations that declare collection location and indexes.
#[derive(Deserialize)]
struct Schema {
    properties: BTreeMap<String, Property>,
    #[serde(rename = "x-index-paths", default)]
    paths: Vec<String>,
    #[serde(rename = "x-objekte")]
    source: Source,
}

/// Index selection on a top-level schema property.
#[derive(Deserialize)]
struct Property {
    #[serde(default)]
    index: bool,
}

/// Name and directory relative to the Musenalm project.
#[derive(Deserialize)]
struct Source {
    name: String,
    path: PathBuf,
}

impl Schema {
    fn settings(self) -> Result<(Source, Settings), obj_core::Error> {
        let mut fields: Vec<_> = self
            .properties
            .into_iter()
            .filter(|(_, prop)| prop.index)
            .map(|(name, _)| Path(vec![PathStep::Key(name)]))
            .collect();
        for path in self.paths {
            fields.push(path.parse()?);
        }
        Ok((
            self.source,
            Settings {
                fields,
                auto_fts: true,
            },
        ))
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/musenalm");
    let mut schemas = Vec::new();
    for entry in fs::read_dir(root.join(".objekte/collections"))? {
        let path = entry?.path();
        if path
            .file_name()
            .and_then(|p| p.to_str())
            .is_some_and(|name| name.ends_with(".schema.json"))
        {
            schemas.push(path);
        }
    }
    schemas.sort();
    let runtime = tokio::runtime::Builder::new_multi_thread().build()?;
    let mut total = 0;
    for path in schemas {
        let schema: Schema = serde_json::from_slice(&fs::read(&path)?)
            .map_err(|error| std::io::Error::other(format!("{}: {error}", path.display())))?;
        let (source, settings) = schema.settings()?;
        let collection = runtime.block_on(
            JsonLoader::new(root.join(source.path))?.load(settings, BuildOptions::default()),
        )?;
        let count = collection.catalog().len();
        println!(
            "{}: {count} records, {} indexes",
            source.name,
            collection.indexes().len()
        );
        total += count;
    }
    println!("Total: {total} records");
    Ok(())
}
