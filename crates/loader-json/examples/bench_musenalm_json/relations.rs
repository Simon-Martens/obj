//! Exercise the workspace join path separately from the original 150 local requests.
use super::*;

pub(super) async fn run(build: BuildOptions) -> Result<(), Box<dyn std::error::Error>> {
    let mut index = JsonIndex::new();
    for (name, edges, fields) in [
        ("contents", vec![("entry", "entries")], vec!["entry"]),
        (
            "entries",
            vec![("places[*]", "places")],
            vec!["year", "preferred_title", "places"],
        ),
        ("places", vec![], vec!["name"]),
    ] {
        let mut loader = JsonLoader::new(fixture::root().join("data").join(name))?;
        for (path, target) in edges {
            loader = loader.with_relation(path.parse()?, Some(target))?;
        }
        let settings = Settings {
            fields: fields
                .into_iter()
                .map(str::parse)
                .collect::<Result<_, _>>()?,
            auto_fts: true,
            ..Default::default()
        };
        if name == "contents" {
            index
                .build_collection(
                    "unindexed",
                    JsonLoader::new(fixture::root().join("data/contents"))?
                        .with_relation("entry".parse()?, Some("entries"))?,
                    Settings::default(),
                    build,
                )
                .await?;
        }
        index
            .build_collection(name, loader, settings, build)
            .await?;
    }
    let range = "entry.year >= 1800 && entry.year <= 1810";
    let mut results = Vec::new();
    let mut totals = Vec::new();
    for (i, (collection, filter)) in [
        ("contents", range),
        ("contents", r#"entry.preferred_title ~i "%musen%""#),
        ("entries", r#"places.name ?= "Berlin""#),
        ("contents", r#"entry.places.name ?= "Berlin""#),
        ("contents", "entry.year >= 1800 SORT BY entry.year DESC"),
        ("unindexed", range),
    ]
    .into_iter()
    .enumerate()
    {
        let mut query = Query::parse(filter)?;
        query.limit = Some(25);
        let start = Instant::now();
        let summary = index
            .query(collection, query)
            .delivery(FileDelivery::Locator)
            .for_each(|_| {})
            .await?;
        if matches!(i, 0 | 2 | 3) {
            assert_eq!(summary.candidates_scanned, 0);
            assert_eq!(summary.scan_files_opened, 0);
        } else if i == 1 {
            // `preferred_title ~i "%musen%"` narrows `entries` via FTS bigrams and verifies targets.
            assert!(summary.candidates_scanned > 0 && summary.candidates_scanned < 2_520);
            assert!(summary.scan_files_opened > 0);
        }
        assert!(summary.total > 0);
        totals.push(summary.total);
        results.push(json!({
            "case": format!("Q_REL_{}", i + 1),
            "total": summary.total,
            "ms": ms(start.elapsed()),
            "candidates_scanned": summary.candidates_scanned,
            "scan_files_opened": summary.scan_files_opened,
        }));
    }
    assert_eq!(totals[0], totals[5]);
    println!("{}", serde_json::to_string_pretty(&results)?);
    Ok(())
}
