//! Load all seven Musenalm collections with tags, entry sub-record projections, filename IDs,
//! and cross-collection relations.
#[path = "musenalm/fixture.rs"]
mod fixture;
use obj_core::{BuildOptions, FileDelivery, Query};
use obj_loader_json::{JsonIndex, JsonLoader, RecordIdMode};
use std::error::Error;

fn main() -> Result<(), Box<dyn Error>> {
    let runtime = tokio::runtime::Builder::new_multi_thread().build()?;
    let mut index = JsonIndex::new();
    let mut total = 0;
    for (name, path, mut settings) in fixture::schemas()? {
        let tag = match name.as_str() {
            "entries" => "entry",
            "series" => "series",
            other => other.strip_suffix('s').unwrap(),
        };
        let mut loader = JsonLoader::new(path)?
            .record_id_mode(RecordIdMode::Filename)
            .tags([tag])?;
        let extra_fields: &[&str] = match name.as_str() {
            "agents" | "places" => &["name"],
            "contents" => &["contributors.agents"],
            "entries" => &[
                "owner",
                "condition",
                "location",
                "identifier",
                "basis",
                "public",
                "type",
                "agent",
                "agents.agent",
                "places",
                "preferred_title",
            ],
            "series" => &["entries", "related_entries.entry"],
            _ => &[],
        };
        for field in extra_fields {
            let parsed = field.parse()?;
            if !settings.fields.contains(&parsed) {
                settings.fields.push(parsed);
            }
        }
        let relations: &[(&str, &str)] = match name.as_str() {
            "contents" => &[("contributors[*].agents", "agents"), ("entry", "entries")],
            "entries" => &[
                ("agent", "agents"),
                ("agents[*].agent", "agents"),
                ("places[*]", "places"),
            ],
            "series" => &[
                ("entries[*]", "entries"),
                ("related_entries[*].entry", "entries"),
            ],
            _ => &[],
        };
        for &(rel_path, target) in relations {
            loader = loader.with_relation(rel_path.parse()?, Some(target))?;
        }
        if name == "entries" {
            loader = loader
                .sub_record_with_id("items", "source_id", ["entry_item"])?
                .sub_record_with_id("agents", "source_id", ["entry_agent"])?;
        }
        runtime.block_on(loader.settings(settings).build_into(
            &mut index,
            name.as_str(),
            BuildOptions::default(),
        ))?;
        let collection = index.collection(&name).unwrap();
        let count = collection.catalog().len();
        println!(
            "{name}: {count} records, {} indexes, {:?}",
            collection.indexes().len(),
            collection.tag_counts_sync()
        );
        total += count;
    }
    let entries = index.collection("entries").unwrap();
    let entry_count = entries.catalog().len();
    let mut counts = Vec::new();
    for filter in [
        "",
        "#entry",
        "#entry_item",
        "#entry_agent",
        "#entry && items.basis = true",
        "#entry_item && basis = true",
    ] {
        let query = if filter.is_empty() {
            Query::default()
        } else {
            Query::parse(filter)?
        };
        let hits = runtime.block_on(index.query("entries", query).count())?;
        println!("entries {filter:?}: {hits}");
        counts.push(hits);
    }
    assert_eq!(counts[0], entry_count as u64);
    assert_eq!(counts[1..4].iter().sum::<u64>(), entry_count as u64);
    for (col, filter) in [
        ("entries", r#"#entry && agents.agent.name ?= "Krause""#),
        ("entries", r#"#entry_agent && agent.name = "Krause""#),
        ("entries", r#"#entry && places.name ?= "Berlin""#),
        (
            "contents",
            r#"#content && entry.agents.agent.name ?= "Krause""#,
        ),
    ] {
        let summary = runtime.block_on(
            index
                .query(col, Query::parse(filter)?)
                .delivery(FileDelivery::Locator)
                .for_each(|_| {}),
        )?;
        println!(
            "{col} {filter:?}: {} (scanned={}, files_opened={})",
            summary.total, summary.candidates_scanned, summary.scan_files_opened
        );
        assert!(summary.total > 0, "{col} {filter}");
        assert_eq!(summary.candidates_scanned, 0, "{col} {filter}");
        assert_eq!(summary.scan_files_opened, 0, "{col} {filter}");
    }
    println!("Total: {total} records");
    Ok(())
}
