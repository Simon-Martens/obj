//! Extended 330-query benchmark suite (`Q151`-`Q480`) covering every `obj-core` query feature.
use super::*;
use obj_core::{
    CancelToken, CidrRange, DateKey, DatetimeKey, EvidenceOptions, FacetOrder, FacetRequest,
    FieldType, Literal, Path as FieldPath,
};
use std::collections::BTreeSet;

const MUSENALM_COLLECTIONS: [&str; 7] = [
    "agents", "contents", "entries", "items", "pages", "places", "series",
];
const EVENTS_COUNT: usize = 4_000;

#[derive(Clone, Deserialize)]
pub(super) struct ExtendedCase {
    pub id: String,
    pub category: String,
    pub collection: String,
    #[serde(default)]
    pub filter: Option<String>,
    #[serde(default = "default_limit")]
    pub limit: u64,
    #[serde(default)]
    pub offset: u64,
    #[serde(default = "default_return_mode")]
    pub return_mode: String,
    #[serde(default)]
    pub evidence: bool,
    #[serde(default)]
    pub expect_zero_scan: bool,
    #[serde(default)]
    pub now_utc: Option<String>,
    #[serde(default)]
    pub params: Option<BTreeMap<String, Value>>,
    #[serde(default)]
    pub facet: Option<FacetCase>,
}

#[derive(Clone, Deserialize)]
pub(super) struct FacetCase {
    pub path: String,
    #[serde(default)]
    pub prefix: Option<String>,
    #[serde(default)]
    pub prefix_case: Option<String>,
    #[serde(default)]
    pub order: String,
    #[serde(default = "default_facet_limit")]
    pub limit: usize,
}

fn default_limit() -> u64 {
    50
}
fn default_facet_limit() -> usize {
    20
}
fn default_return_mode() -> String {
    "locator".into()
}

pub(super) struct ExtendedOutput {
    pub build_ms: f64,
    pub pass_ms: f64,
    pub queries: Vec<Value>,
    pub by_category: Value,
    pub invalid: Vec<String>,
}

pub(super) fn load_extended_cases() -> Result<Vec<ExtendedCase>, serde_json::Error> {
    serde_json::from_str(include_str!("extended_queries.json"))
}

pub(super) fn load_extended_counts() -> Result<BTreeMap<String, u64>, serde_json::Error> {
    serde_json::from_str(include_str!("extended_counts.json"))
}

fn add_field(settings: &mut Settings, raw: &str) -> Result<(), Error> {
    let path: FieldPath = raw.parse()?;
    if !settings.fields.contains(&path) {
        settings.fields.push(path);
    }
    Ok(())
}

fn configure_musenalm_loader(
    name: &str,
    path: PathBuf,
    settings: &mut Settings,
) -> Result<JsonLoader, Error> {
    let mut loader = JsonLoader::new(path)?
        .with_field_type("created".parse()?, FieldType::Datetime)?
        .with_field_type("updated".parse()?, FieldType::Datetime)?;
    match name {
        "contents" => {
            loader = loader
                .with_relation("entry".parse()?, Some("entries"))?
                .with_relation("contributors[*].agents".parse()?, Some("agents"))?;
            for f in ["entry", "contributors.agents", "updated"] {
                add_field(settings, f)?;
            }
        }
        "entries" => {
            loader = loader
                .with_relation("places[*]".parse()?, Some("places"))?
                .with_relation("agents[*].agent".parse()?, Some("agents"))?;
            for f in ["places", "agents.agent", "created", "updated"] {
                add_field(settings, f)?;
            }
        }
        "series" => {
            loader = loader
                .with_relation("entries[*]".parse()?, Some("entries"))?
                .with_relation("related_entries[*].entry".parse()?, Some("entries"))?;
            for f in ["entries", "related_entries.entry", "updated"] {
                add_field(settings, f)?;
            }
        }
        "places" => add_field(settings, "name")?,
        "agents" => {
            add_field(settings, "name")?;
            add_field(settings, "updated")?;
        }
        "items" => {
            loader = loader.with_field_type("identifier".parse()?, FieldType::Id)?;
            add_field(settings, "identifier")?;
            add_field(settings, "updated")?;
        }
        _ => {}
    }
    Ok(loader)
}

fn event_record(i: usize, places: &[&str; 4], agents: &[&str; 2]) -> Value {
    let (year, month, day) = (1780 + (i % 70), 1 + (i % 12), 1 + (i % 28));
    let (h, m, s) = (i % 24, (i * 7) % 60, (i * 13) % 60);
    let zone = if i.is_multiple_of(2) { "Z" } else { "+02:00" };
    let ip = match i % 4 {
        0 => format!(
            "10.{}.{}.{}",
            (i / 65536) % 256,
            (i / 256) % 4,
            (i % 250) + 1
        ),
        1 => format!("192.168.{}.{}", i % 8, (i % 250) + 1),
        2 => format!("2001:db8:{:x}::{:x}", i % 16, (i % 256) + 1),
        _ => format!("fe80::{:x}", (i % 1000) + 1),
    };
    let ref_place = match i % 5 {
        0 => json!(places[(i / 5) % places.len()]),
        1 => json!({"name": "InlinePlace", "fictional": true}),
        2 => json!("missing_place_id"),
        3 => json!("plain_label"),
        _ => Value::Null,
    };
    let links = match i % 3 {
        0 => json!([
            {"target": places[0], "role": "Edited"},
            {"target": places[1], "role": "Edited"}
        ]),
        1 => json!([
            {"target": places[0], "role": "Edited"},
            {"target": places[1], "role": "Review"}
        ]),
        _ => json!([
            {"target": places[0], "role": "Review"},
            {"target": places[1], "role": "Unknown"}
        ]),
    };
    let tags = match i % 4 {
        0 => json!([]),
        1 => json!(["alpha", "beta"]),
        2 => json!([["nested_a", "nested_b"]]),
        _ => json!(["gamma"]),
    };
    let mut doc = json!({
        "pub_date": format!("{year:04}-{month:02}-{day:02}"),
        "alt_date": format!("{:04}-{month:02}-{day:02}", year + (i % 3)),
        "recorded_at": format!("{h:02}:{m:02}:{s:02}"),
        "end_time": format!("{:02}:{m:02}:{s:02}", (h + 2) % 24),
        "ts": format!("{:04}-{month:02}-{day:02}T{h:02}:{m:02}:{s:02}{zone}", 2024 + (i % 3)),
        "client_ip": ip,
        "raw_ip": ip,
        "ext_id": format!("EXT-{i:04}"),
        "ref_place": ref_place,
        "ref_agent": agents[i % agents.len()],
        "links": links,
        "tags": tags,
    });
    if i >= 4 {
        doc["parent"] = json!(format!("e{:04}", i - 4));
    }
    doc
}

fn write_events_fixture() -> Result<TempDirGuard, Box<dyn std::error::Error>> {
    let dir = TempDirGuard::create("obj_bench_events")?;
    let places = [
        "0tnbaim8zcehbp7",
        "31n865keags4n1n",
        "d7kbujq7399g22j",
        "lvwi5tdquuz526c",
    ];
    let agents = ["1rzr5ghkrk52eb2", "z7x6qq4zgxumydc"];
    for i in 0..EVENTS_COUNT {
        let doc = event_record(i, &places, &agents);
        fs::write(dir.path.join(format!("e{i:04}.json")), doc.to_string())?;
    }
    Ok(dir)
}

fn events_loader_and_settings(dir: &Path) -> Result<(JsonLoader, Settings), Error> {
    let loader = JsonLoader::new(dir)?
        .with_field_type("pub_date".parse()?, FieldType::Date)?
        .with_field_type("alt_date".parse()?, FieldType::Date)?
        .with_field_type("recorded_at".parse()?, FieldType::Time)?
        .with_field_type("end_time".parse()?, FieldType::Time)?
        .with_field_type("ts".parse()?, FieldType::Datetime)?
        .with_field_type("client_ip".parse()?, FieldType::Ip)?
        .with_field_type("raw_ip".parse()?, FieldType::Ip)?
        .with_field_type("ext_id".parse()?, FieldType::Id)?
        .with_relation("parent".parse()?, Some("events"))?
        .with_relation("ref_place".parse()?, Some("places"))?
        .with_relation("ref_agent".parse()?, Some("agents"))?
        .with_relation("links[*].target".parse()?, Some("places"))?;
    let fields = [
        "pub_date",
        "recorded_at",
        "ts",
        "client_ip",
        "ext_id",
        "parent",
        "ref_place",
        "ref_agent",
        "links.target",
    ]
    .into_iter()
    .map(str::parse)
    .collect::<Result<Vec<_>, _>>()?;
    Ok((
        loader,
        Settings {
            fields,
            auto_fts: true,
        },
    ))
}

pub(super) async fn build_extended_index(
    build: BuildOptions,
) -> Result<(JsonIndex, TempDirGuard, f64), Box<dyn std::error::Error>> {
    let started = Instant::now();
    let mut index = JsonIndex::new();
    let root = fixture::root().canonicalize()?;
    for (name, path, mut settings) in fixture::schemas()? {
        if name == "contents" {
            let unindexed =
                JsonLoader::new(&path)?.with_relation("entry".parse()?, Some("entries"))?;
            index
                .build_collection("unindexed_contents", unindexed, Settings::default(), build)
                .await?;
        }
        let loader = configure_musenalm_loader(&name, path, &mut settings)?;
        index
            .build_collection(&name, loader, settings, build)
            .await?;
    }
    let events_dir = write_events_fixture()?;
    let (events_loader, events_settings) = events_loader_and_settings(&events_dir.path)?;
    index
        .build_collection("events", events_loader, events_settings, build)
        .await?;
    index.set_path_root(&root);
    Ok((index, events_dir, ms(started.elapsed())))
}

fn param_literal(value: &Value) -> Option<Literal<'static>> {
    match value {
        Value::Null => Some(Literal::Null),
        Value::Bool(b) => Some(Literal::Bool(*b)),
        Value::Number(n) => Some(Literal::Number(n.to_string().into())),
        Value::String(s) => {
            if let Some(cidr) = CidrRange::parse(s) {
                Some(Literal::Cidr(cidr))
            } else if let Some(day) = DateKey::parse(s) {
                Some(Literal::Date(day))
            } else {
                Some(Literal::String(s.clone().into()))
            }
        }
        Value::Array(items) => items
            .iter()
            .map(param_literal)
            .collect::<Option<Vec<_>>>()
            .map(Literal::Array),
        Value::Object(map) => map
            .iter()
            .map(|(k, v)| param_literal(v).map(|lit| (k.clone(), lit)))
            .collect::<Option<BTreeMap<_, _>>>()
            .map(Literal::Object),
    }
}

fn parse_extended_query(case: &ExtendedCase) -> Result<Query<'static>, Error> {
    let mut query = match (&case.filter, &case.params) {
        (Some(raw), Some(params)) => {
            Query::parse_with(raw, |name| params.get(name).and_then(param_literal))?
        }
        (Some(raw), None) => Query::parse(raw)?,
        (None, _) => Query::default(),
    };
    query.offset = case.offset;
    query.limit = Some(case.limit);
    if let Some(now) = &case.now_utc {
        let dt = DatetimeKey::parse(now)
            .ok_or_else(|| Error::Reader(format!("invalid now_utc {now}")))?;
        query.now_utc_ns = Some(dt.0);
    }
    Ok(query)
}

fn delivery_mode(mode: &str) -> Result<FileDelivery, Error> {
    match mode {
        "locator" => Ok(FileDelivery::Locator),
        "bytes" => Ok(FileDelivery::Bytes),
        "record" => Ok(FileDelivery::Record),
        "bytes_and_record" => Ok(FileDelivery::BytesAndRecord),
        other => Err(Error::Reader(format!("unknown return_mode {other}"))),
    }
}

async fn run_facet_case(
    index: &JsonIndex,
    case: &ExtendedCase,
    facet: &FacetCase,
    cancel: &CancelToken,
) -> Result<(u64, u64, u64, u64, bool), Box<dyn std::error::Error>> {
    let filter = case
        .filter
        .as_ref()
        .map(|_| parse_extended_query(case))
        .transpose()?;
    let mut req = FacetRequest::new(facet.path.parse()?);
    req.prefix = facet.prefix.clone();
    req.prefix_case = match facet.prefix_case.as_deref() {
        Some("insensitive") => CaseSensitivity::Insensitive,
        _ => CaseSensitivity::Sensitive,
    };
    req.limit = facet.limit;
    req.order = match facet.order.as_str() {
        "value_asc" | "key_asc" => FacetOrder::KeyAsc,
        _ => FacetOrder::CountDesc,
    };
    req.query = filter.as_ref();
    let page = index
        .facets_cancellable(&case.collection, &req, cancel)
        .await?;
    let total: u64 = page.buckets.iter().map(|b| b.count).sum();
    Ok((
        total,
        page.buckets.len() as u64,
        page.scanned_candidates,
        0,
        true,
    ))
}

async fn run_single_case(
    index: &JsonIndex,
    case: &ExtendedCase,
    cancel: &CancelToken,
) -> Result<(u64, u64, u64, u64, bool), Box<dyn std::error::Error>> {
    if let Some(facet) = &case.facet {
        return run_facet_case(index, case, facet, cancel).await;
    }
    let query = Arc::new(parse_extended_query(case)?);
    let delivery = delivery_mode(&case.return_mode)?;
    let collections: Vec<&str> = if case.collection == "*" {
        MUSENALM_COLLECTIONS.to_vec()
    } else {
        vec![case.collection.as_str()]
    };
    let (mut total, mut emitted, mut scanned, mut opened) = (0u64, 0u64, 0u64, 0u64);
    let mut evidence_ok = true;
    for name in collections {
        let mut q = query.clone();
        if case.collection == "*" {
            Arc::make_mut(&mut q).limit = Some(case.limit.saturating_sub(total));
        }
        let summary = if case.evidence {
            index
                .execute_with_evidence_cancellable(
                    name,
                    q,
                    delivery,
                    EvidenceOptions::default(),
                    cancel,
                    |r| {
                        evidence_ok &= r.evidence.is_some_and(|e| !e.matches.is_empty());
                        black_box(r.hit.ordinal);
                        Ok::<_, Error>(())
                    },
                )
                .await?
        } else {
            index
                .execute_cancellable(name, q, delivery, cancel, |r| {
                    black_box((
                        r.hit.ordinal,
                        r.payload.map(<[u8]>::len),
                        r.record.is_some(),
                    ));
                    Ok::<_, Error>(())
                })
                .await?
        };
        total += summary.total;
        emitted += summary.emitted;
        scanned += summary.candidates_scanned;
        opened += summary.scan_files_opened;
    }
    Ok((total, emitted, scanned, opened, evidence_ok))
}

fn summarize_categories(samples: &[Value]) -> Value {
    let mut groups: BTreeMap<String, Vec<(f64, bool)>> = BTreeMap::new();
    for s in samples {
        let cat = s["category"].as_str().unwrap_or("unknown").to_owned();
        let elapsed = s["ms"].as_f64().unwrap_or(0.0);
        let zero =
            s["scan_candidates"].as_u64() == Some(0) && s["scan_files_opened"].as_u64() == Some(0);
        groups.entry(cat).or_default().push((elapsed, zero));
    }
    let mut out = serde_json::Map::new();
    for (cat, mut vals) in groups {
        vals.sort_by(|a, b| a.0.total_cmp(&b.0));
        let count = vals.len();
        let total_ms: f64 = vals.iter().map(|(t, _)| *t).sum();
        let median_ms = vals[count / 2].0;
        let max_ms = vals.last().map_or(0.0, |(t, _)| *t);
        let zero_scan_count = vals.iter().filter(|(_, z)| *z).count();
        out.insert(
            cat,
            json!({
                "count": count,
                "total_ms": total_ms,
                "median_ms": median_ms,
                "max_ms": max_ms,
                "zero_scan_count": zero_scan_count,
            }),
        );
    }
    Value::Object(out)
}

pub(super) async fn run_extended(
    build: BuildOptions,
    expected: Option<&BTreeMap<String, u64>>,
) -> Result<ExtendedOutput, Box<dyn std::error::Error>> {
    let cases = load_extended_cases()?;
    assert!(!cases.is_empty());
    let unique_ids: BTreeSet<&str> = cases.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(unique_ids.len(), cases.len(), "duplicate extended case ID");
    let (index, _events_dir, build_ms) = build_extended_index(build).await?;
    let cancel = CancelToken::none();
    let pass_started = Instant::now();
    let mut samples = Vec::with_capacity(cases.len());
    let mut invalid = Vec::new();
    for case in &cases {
        let started = Instant::now();
        let (total, emitted, scanned, opened, evidence_ok) = run_single_case(&index, case, &cancel)
            .await
            .map_err(|e| std::io::Error::other(format!("{}: {e}", case.id)))?;
        let elapsed_ms = ms(started.elapsed());
        let zero_scan_ok = !case.expect_zero_scan || (scanned == 0 && opened == 0);
        let page_ok =
            case.facet.is_some() || emitted == total.saturating_sub(case.offset).min(case.limit);
        let exp = expected.and_then(|m| m.get(&case.id).copied());
        let count_ok = exp.is_none_or(|want| want == total);
        if !zero_scan_ok || !page_ok || !count_ok || !evidence_ok {
            invalid.push(format!(
                "{}(count={count_ok},page={page_ok},zero={zero_scan_ok},\
                 ev={evidence_ok},total={total},exp={exp:?},scanned={scanned})",
                case.id
            ));
        }
        samples.push(json!({
            "id": case.id,
            "category": case.category,
            "collection": case.collection,
            "total": total,
            "expected": exp,
            "emitted": emitted,
            "ms": elapsed_ms,
            "scan_candidates": scanned,
            "scan_files_opened": opened,
            "count_ok": count_ok,
            "page_size_ok": page_ok,
            "zero_scan_ok": zero_scan_ok,
            "evidence_ok": evidence_ok,
        }));
    }
    let pass_ms = ms(pass_started.elapsed());
    let by_category = summarize_categories(&samples);
    Ok(ExtendedOutput {
        build_ms,
        pass_ms,
        queries: samples,
        by_category,
        invalid,
    })
}
