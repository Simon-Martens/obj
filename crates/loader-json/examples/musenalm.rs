//! Load all Musenalm collections and verify the projections of entry sub-records.
#[path = "musenalm/fixture.rs"]
mod fixture;
use obj_core::{BuildOptions, Query};
use obj_loader_json::JsonLoader;
use std::error::Error;

fn main() -> Result<(), Box<dyn Error>> {
    let runtime = tokio::runtime::Builder::new_multi_thread().build()?;
    let mut total = 0;
    for (name, path, mut settings) in fixture::schemas()? {
        let tag = match name.as_str() {
            "entries" => "entry",
            "series" => "series",
            name => name.strip_suffix('s').unwrap(),
        };
        let mut loader = JsonLoader::new(path)?.tags([tag])?;
        if name == "entries" {
            loader = loader
                .sub_record_with_id("items", "source_id", ["entry_item"])?
                .sub_record_with_id("agents", "source_id", ["entry_agent"])?;
            for name in [
                "owner",
                "condition",
                "location",
                "identifier",
                "basis",
                "public",
                "type",
                "agent",
            ] {
                let path = name.parse()?;
                if !settings.fields.contains(&path) {
                    settings.fields.push(path);
                }
            }
        }
        let collection =
            runtime.block_on(loader.settings(settings).build(BuildOptions::default()))?;
        let count = collection.catalog().len();
        println!(
            "{name}: {count} records, {} indexes, {:?}",
            collection.indexes().len(),
            collection.tag_counts_sync()
        );
        if name == "entries" {
            let mut counts = Vec::new();
            for filter in [
                "",
                "#entry",
                "#entry_item",
                "#entry_agent",
                "#entry_item && basis = true",
            ] {
                let query = if filter.is_empty() {
                    Query::default()
                } else {
                    Query::parse(filter)?
                };
                let hits = runtime.block_on(collection.query(query).count())?;
                println!("{filter:?}: {hits}");
                counts.push(hits);
            }
            assert_eq!(counts[0], count as u64);
            assert_eq!(counts[1..4].iter().sum::<u64>(), count as u64);
        }
        total += count;
    }
    println!("Total: {total} records");
    Ok(())
}
