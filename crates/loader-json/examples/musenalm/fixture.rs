use obj_core::{Path, PathStep, Settings};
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
            let mut field: Path = path.parse()?;
            field.0.retain(|step| *step != PathStep::Each);
            if !fields.contains(&field) {
                fields.push(field);
            }
        }
        Ok((
            self.source,
            Settings {
                field_types: Default::default(),
                fields,
                auto_fts: true,
            },
        ))
    }
}

type CollectionSpec = (String, PathBuf, Settings);

pub fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/musenalm")
}

/// Read the seven schema files in collection order.
pub fn schemas() -> Result<Vec<CollectionSpec>, Box<dyn Error>> {
    let root = root();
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
    let mut collections = Vec::new();
    for path in schemas {
        let schema: Schema = serde_json::from_slice(&fs::read(&path)?)
            .map_err(|error| std::io::Error::other(format!("{}: {error}", path.display())))?;
        let (source, settings) = schema.settings()?;
        collections.push((source.name, root.join(source.path), settings));
    }
    Ok(collections)
}
