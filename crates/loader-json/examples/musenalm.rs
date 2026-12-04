//! Load the entire Musenalm dataset into a single tagged collection using per-folder rules
//! and self-relations resolved by filename ID.
#[path = "musenalm/fixture.rs"]
mod fixture;
use obj_core::{BuildOptions, FileDelivery, Query, Settings};
use obj_loader_json::{FolderRule, JsonIndex, JsonLoader, RecordIdMode, SubRecordRule};
use std::error::Error;

fn main() -> Result<(), Box<dyn Error>> {
    let runtime = tokio::runtime::Builder::new_multi_thread().build()?;
    let mut settings = Settings {
        auto_fts: true,
        ..Default::default()
    };
    let mut folder_rules = Vec::new();
    for (name, _, schema) in fixture::schemas()? {
        for field in schema.fields {
            if !settings.fields.contains(&field) {
                settings.fields.push(field);
            }
        }
        let tag = match name.as_str() {
            "entries" => "entry",
            "series" => "series",
            other => other.strip_suffix('s').unwrap(),
        }
        .to_owned();
        let sub_records = if name == "entries" {
            vec![
                SubRecordRule {
                    field: "items".into(),
                    id_field: Some("source_id".into()),
                    tags: vec!["entry_item".into()],
                },
                SubRecordRule {
                    field: "agents".into(),
                    id_field: Some("source_id".into()),
                    tags: vec!["entry_agent".into()],
                },
            ]
        } else {
            Vec::new()
        };
        folder_rules.push(FolderRule {
            path: name,
            tags: vec![tag],
            sub_records,
        });
    }
    for name in [
        "owner",
        "condition",
        "location",
        "identifier",
        "basis",
        "public",
        "type",
        "agent",
        "agents.agent",
        "contributors.agents",
        "entries",
        "media",
        "name",
        "places",
        "preferred_title",
        "related_entries.entry",
    ] {
        let path = name.parse()?;
        if !settings.fields.contains(&path) {
            settings.fields.push(path);
        }
    }
    let mut loader = JsonLoader::new(fixture::root().join("data"))?
        .recursive(true)
        .record_id_mode(RecordIdMode::Filename)
        .folder_rules(folder_rules)?
        .settings(settings);
    for rel in [
        "agent",
        "agents[*].agent",
        "contributors[*].agents",
        "entries[*]",
        "entry",
        "places[*]",
        "related_entries[*].entry",
    ] {
        loader = loader.with_relation(rel.parse()?, Some("musenalm"))?;
    }
    let mut index = JsonIndex::new();
    runtime.block_on(loader.build_into(&mut index, "musenalm", BuildOptions::default()))?;
    let collection = index.collection("musenalm").unwrap();
    let total = collection.catalog().len();
    println!(
        "musenalm: {total} records, {} indexes, {:?}",
        collection.indexes().len(),
        collection.tag_counts_sync()
    );
    let mut tag_sum = 0u64;
    for filter in [
        "",
        "#agent",
        "#content",
        "#entry",
        "#entry_item",
        "#entry_agent",
        "#item",
        "#page",
        "#place",
        "#series",
        "#entry && items.basis = true",
        "#entry_item && basis = true",
    ] {
        let query = if filter.is_empty() {
            Query::default()
        } else {
            Query::parse(filter)?
        };
        let hits = runtime.block_on(index.query("musenalm", query).count())?;
        println!("{filter:?}: {hits}");
        if filter.starts_with('#') && !filter.contains("&&") {
            tag_sum += hits;
        }
    }
    assert_eq!(tag_sum, total as u64);
    for filter in [
        r#"#entry && agents.agent.name ?= "Krause""#,
        r#"#entry_agent && agent.name = "Krause""#,
        r#"#entry && places.name ?= "Berlin""#,
        r#"#content && entry.agents.agent.name ?= "Krause""#,
    ] {
        let summary = runtime.block_on(
            index
                .query("musenalm", Query::parse(filter)?)
                .delivery(FileDelivery::Locator)
                .for_each(|_| {}),
        )?;
        println!(
            "{filter:?}: {} (scanned={}, files_opened={})",
            summary.total, summary.candidates_scanned, summary.scan_files_opened
        );
        assert!(summary.total > 0, "{filter}");
        assert_eq!(summary.candidates_scanned, 0, "{filter}");
        assert_eq!(summary.scan_files_opened, 0, "{filter}");
    }
    Ok(())
}
