//! Compare index execution to a decoded snapshot. The oracle follows actual relation values
//! and enumerates live target rows without consulting any posting, planner or relation table.
use super::*;
use crate::{
    BuildOptions, FieldBackend, FileLoader, Settings, Value,
    ingestion::{Discovery, FileHit, FileInput},
};
use serde_json::{Value as Json, json};
use std::{
    collections::BTreeMap,
    convert::Infallible,
    ops::Range,
    path::{Path as FsPath, PathBuf},
};

/// Inline fixture format. A string starting with @collection/id denotes a typed relation.
struct Loader(PathBuf);

fn decode(v: Json) -> Value {
    match v {
        Json::String(s) if s.starts_with('@') => {
            let (c, id) = s[1..].split_once('/').unwrap();
            Value::Relation {
                collection: c.to_owned().into(),
                id: id.to_owned().into(),
            }
        }
        Json::Array(a) => Value::Array(a.into_iter().map(decode).collect()),
        Json::Object(o) => Value::Object(o.into_iter().map(|(k, v)| (k, decode(v))).collect()),
        other => Value::from_record(&other).unwrap(),
    }
}

impl FileLoader for Loader {
    type Scratch = ();
    async fn discover(&self, out: Discovery) -> Result<(), Error> {
        out.ordered(std::iter::empty()).await
    }
    async fn records(
        &self,
        input: FileInput<'_>,
        _: &mut (),
        mut emit: impl FnMut(Range<u64>, &str, &dyn Record) -> Result<(), Error> + Send,
    ) -> Result<(), Error> {
        let row: Json = serde_json::from_slice(input.bytes).unwrap();
        emit(
            0..input.bytes.len() as u64,
            row["id"].as_str().unwrap(),
            &decode(row.clone()),
        )
    }
    fn decode(
        &self,
        _: FileHit<'_>,
        bytes: &[u8],
        _: &mut (),
        emit: &mut dyn FnMut(&dyn Record) -> Result<(), Error>,
    ) -> Result<(), Error> {
        emit(&decode(serde_json::from_slice(bytes).unwrap()))
    }
}
impl IndexLoader for Loader {
    fn source_dir(&self) -> &FsPath {
        &self.0
    }
    fn encode_config(&self, _: &mut Vec<u8>) -> Result<(), Error> {
        Ok(())
    }
    fn decode_config(dir: PathBuf, _: &[u8]) -> Result<Self, Error> {
        Ok(Self(dir))
    }
}

async fn collection(
    index: &mut FileIndex<Loader>,
    name: &str,
    fields: &[&str],
    rows: &[Json],
    backend: FieldBackend,
) {
    let settings = Settings {
        auto_fts: true,
        fields: fields.iter().map(|p| p.parse().unwrap()).collect(),
    };
    let build = BuildOptions {
        field_backend: backend,
        ..Default::default()
    };
    let col = index
        .build_collection(name, Loader(std::env::temp_dir()), settings, build)
        .await
        .unwrap();
    for row in rows {
        col.add_record(
            row["id"].as_str().unwrap(),
            serde_json::to_vec(row).unwrap(),
            &decode(row.clone()),
        )
        .unwrap();
    }
}

async fn fixture(indexed: bool, backend: FieldBackend) -> FileIndex<Loader> {
    let mut index = FileIndex::new();
    collection(
        &mut index,
        "places",
        &["name"],
        &[
            json!({"id":"b","name":"Berlin"}),
            json!({"id":"w","name":"Weimar"}),
            json!({"id":"none"}),
            json!({"id":"dup","name":"Berlin"}),
            json!({"id":"dup","name":"Weimar"}),
        ],
        backend,
    )
    .await;
    collection(&mut index,"entries",&["year","title","places","tags","next"],&[
        json!({"id":"e","year":1805,"title":"Faust","tags":[1,2],"places":["@places/b","@places/w"],"next":"@entries/e"}),
        json!({"id":"x","year":"unknown","title":null,"places":["@places/b","@places/none"]}),
    ],backend).await;
    collection(&mut index,"docs",if indexed{&["entry","places","agents.agent","kind","poly"]}else{&["kind"]},&[
        json!({"id":"d","year":1805,"entry":"@entries/e","other":"@entries/e","kind":"x","places":["@places/b","@places/w"],"poly":"@places/b","agents":[{"agent":"@places/b"}]}),
        json!({"id":"a","year":1800,"entry":"@entries/x","places":["@places/b","@places/none"],"poly":"@entries/e"}),
        json!({"id":"mixed","entry":{"title":"Inline"},"places":["@places/b","@places/b"]}),
        json!({"id":"plain","entry":123,"places":[]}),
        json!({"id":"dangling","entry":"@absent/z","places":["@places/dup"]}),
        json!({"id":"both","entry":["@entries/e","@entries/x"]}),
        json!({"id":"empty","entry":null}),
    ],backend).await;
    index
}

/// Physical rows decoded in logical input order, including multiple records with the same ID.
#[derive(Default)]
struct Oracle(BTreeMap<String, Vec<(String, Value)>>);
impl Oracle {
    async fn read(index: &FileIndex<Loader>) -> Self {
        let mut model = Self::default();
        for (name, col) in index.collections() {
            let mut rows = Vec::new();
            for n in 0..col.catalog.physical_len() {
                let h = col.catalog.hit(n);
                if col.catalog.tombstones.is_deleted(h.handle) || h.is_raw_fallback {
                    continue;
                }
                rows.push((
                    h.ordinal,
                    h.id.to_string(),
                    col.load_value(h.handle).await.unwrap(),
                ));
            }
            rows.sort_by_key(|r| r.0);
            model.0.insert(
                name.into(),
                rows.into_iter().map(|(_, id, v)| (id, v)).collect(),
            );
        }
        model
    }

    fn values<'a>(&'a self, v: &'a Value, path: &[PathStep], sort: bool, out: &mut Vec<&'a Value>) {
        let Some((step, rest)) = path.split_first() else {
            out.push(v);
            return;
        };
        match (v, step) {
            (Value::Relation { collection, id }, _) => {
                for (_, v) in self
                    .0
                    .get(collection.as_ref())
                    .into_iter()
                    .flatten()
                    .filter(|(k, _)| k == id)
                {
                    self.values(v, path, sort, out);
                    if sort {
                        break;
                    }
                }
            }
            (Value::Object(o), PathStep::Key(k)) => {
                if let Some(v) = o.get(k) {
                    self.values(v, rest, sort, out)
                }
            }
            (Value::Array(a), PathStep::Index(n)) => {
                if let Some(v) = a.get(*n as usize) {
                    self.values(v, rest, sort, out)
                }
            }
            (Value::Array(a), _) if !sort => {
                for v in a {
                    self.values(
                        v,
                        if *step == PathStep::Each { rest } else { path },
                        sort,
                        out,
                    )
                }
            }
            _ => {}
        }
    }

    fn operand(&self, row: &Value, t: &Target, id: &str) -> Vec<Value> {
        if let Target::Data(p) = t {
            let mut out = Vec::new();
            self.values(row, &p.0, false, &mut out);
            out.into_iter().cloned().collect()
        } else {
            vec![Value::String(id.to_owned().into())]
        }
    }

    fn test(&self, row: &Value, term: &Term, id: &str) -> bool {
        let (p, op, q, r, m) = match term {
            Term::And(ts) => return ts.iter().all(|t| self.test(row, t, id)),
            Term::Or(ts) => return ts.iter().any(|t| self.test(row, t, id)),
            Term::Not(t) => return !self.test(row, t, id),
            Term::Predicate {
                path,
                comparison,
                quantifier,
                operand,
            } => (path, *comparison, *quantifier, operand, None),
            Term::ModifiedPredicate {
                path,
                comparison,
                quantifier,
                operand,
                modifier,
            } => (path, *comparison, *quantifier, operand, Some(*modifier)),
            _ => unreachable!("fixture predicates"),
        };
        let left = self.operand(row, p, id);
        let right = match r {
            Operand::Literal(v) => vec![v.clone()],
            Operand::Field(t) => self.operand(row, t, id),
        };
        if m == Some(Modifier::Exists) || m == Some(Modifier::Null) {
            let found = if m == Some(Modifier::Exists) {
                !left.is_empty()
            } else {
                flat(&left).iter().any(|v| matches!(v, Value::Null))
            };
            return (right[0] == Literal::Bool(found)) == (op == Comparison::Eq);
        }
        let left = if m == Some(Modifier::Length) {
            left.iter()
                .map(|v| {
                    let n = match v {
                        Value::Array(a) => a.len(),
                        Value::String(s) => s.chars().count(),
                        Value::Object(o) => o.len(),
                        _ => 0,
                    };
                    Value::Number(n.to_string().into())
                })
                .collect()
        } else {
            flat(&left).into_iter().cloned().collect::<Vec<_>>()
        };
        if left.is_empty() || right.is_empty() {
            return false;
        }
        let mut pairs = left
            .iter()
            .flat_map(|l| right.iter().map(move |r| compare(l, r, op, m)));
        if q == Quantifier::Any {
            pairs.any(|b| b)
        } else {
            pairs.all(|b| b)
        }
    }

    fn page(&self, name: &str, q: &Query) -> Vec<String> {
        let mut rows = self.0[name]
            .iter()
            .filter(|(id, v)| q.terms.iter().all(|t| self.test(v, t, id)))
            .collect::<Vec<_>>();
        rows.sort_by(|(_, a), (_, b)| {
            for sort in &q.sort {
                let p = sort.path.data().unwrap();
                let (mut va, mut vb) = (Vec::new(), Vec::new());
                self.values(a, &p.0, true, &mut va);
                self.values(b, &p.0, true, &mut vb);
                let ord = match (va.first(), vb.first()) {
                    (Some(a), Some(b)) => {
                        let ord = order(a, b);
                        if sort.direction == crate::SortDirection::Descending {
                            ord.reverse()
                        } else {
                            ord
                        }
                    }
                    _ => vb.len().cmp(&va.len()),
                };
                if !ord.is_eq() {
                    return ord;
                }
            }
            std::cmp::Ordering::Equal
        });
        rows.into_iter()
            .skip(q.offset as usize)
            .take(q.limit.unwrap_or(u64::MAX) as usize)
            .map(|r| r.0.clone())
            .collect()
    }
}

fn flat(values: &[Value]) -> Vec<&Value> {
    let mut out = Vec::new();
    for v in values {
        if let Value::Array(a) = v {
            out.extend(flat(a));
        } else {
            out.push(v)
        }
    }
    out
}

fn order(a: &Value, b: &Value) -> std::cmp::Ordering {
    match (a, b) {
        (Value::Number(a), Value::Number(b)) => a.parse::<i64>().unwrap().cmp(&b.parse().unwrap()),
        (Value::String(a), Value::String(b)) => a.cmp(b),
        (Value::Null, Value::Null) => std::cmp::Ordering::Equal,
        (Value::Null, _) | (Value::Number(_), Value::String(_)) => std::cmp::Ordering::Less,
        _ => std::cmp::Ordering::Greater,
    }
}
fn compare(a: &Value, b: &Literal<'_>, op: Comparison, m: Option<Modifier>) -> bool {
    if let (Value::String(a), Literal::String(b)) = (a, b) {
        if m == Some(Modifier::Lower) {
            return a.to_lowercase() == b.to_lowercase();
        }
        if op == Comparison::ContainsInsensitive {
            return a
                .to_lowercase()
                .contains(b.trim_matches('%').to_lowercase().as_str());
        }
    }
    match op {
        Comparison::Eq => a == b,
        Comparison::Ne => {
            (std::mem::discriminant(a) == std::mem::discriminant(b) || matches!(b, Literal::Null))
                && a != b
        }
        _ if matches!((a, b), (Value::Number(_), Literal::Number(_))) => {
            let (Value::Number(a), Literal::Number(b)) = (a, b) else {
                unreachable!()
            };
            op.matches_order(a.parse::<i64>().unwrap().cmp(&b.parse().unwrap()))
        }
        _ => false,
    }
}

#[tokio::test]
async fn relation_execution_agrees_with_decoded_oracle() {
    for backend in [FieldBackend::Flat, FieldBackend::BTree] {
        for indexed in [true, false] {
            let index = fixture(indexed, backend).await;
            let model = Oracle::read(&index).await;
            for expr in CASES {
                let query = Query::parse(expr).unwrap();
                let expected = model.page("docs", &query);
                let mut ids = Vec::new();
                let summary = index
                    .query("docs", query)
                    .delivery(FileDelivery::Locator)
                    .for_each(|r| {
                        ids.push(r.hit.id.to_owned());
                    })
                    .await
                    .unwrap();
                assert_eq!(ids, expected, "{expr}, indexed={indexed}");
                assert_eq!(summary.total, expected.len() as u64);
            }
        }
    }
}

const CASES: &[&str] = &[
    r#"entry.title = "Faust""#,
    r#"entry.title = "Inline""#,
    r#"entry.title != "Other""#,
    r#"entry.title ~i "%faus%""#,
    "entry.year >= 1800 && entry.year <= 1810",
    r#"places.name ?= "Berlin" && places.name ?= "Weimar""#,
    r#"places.name = "Berlin""#,
    r#"places[0].name = "Berlin""#,
    r#"places[1].name = "Weimar""#,
    r#"agents.agent.name ?= "Berlin""#,
    r#"agents[*].agent.name ?= "Berlin""#,
    r#"entry.places.name ?= "Berlin""#,
    r#"entry.next.places.name ?= "Berlin""#,
    "entry.title:exists = false",
    "entry.title:exists = true",
    "entry.title:null = false",
    "entry.title:null = true",
    "entry.tags:length >= 2",
    r#"entry.title:lower = "faust""#,
    r#"!(entry.year >= 1800) || places.name ?= "Berlin""#,
    "entry.year = year",
    "year = entry.year",
    "entry.year = other.year",
    "entry.title = @record.id",
    "!(entry.year = year)",
    r#"kind = "x" && entry.year = year"#,
    r#"poly.name = "Berlin" || poly.year:exists = false"#,
    "SORT BY entry.year DESC",
    "SORT BY places[0].name",
    "SORT BY places.name",
    "SORT BY entry.year DESC, entry.title ASC",
    "SORT BY entry.next.title",
];

async fn ids(
    index: &FileIndex<Loader>,
    name: &str,
    query: Query<'static>,
) -> Result<(Vec<String>, FileQuerySummary), Error> {
    let mut ids = Vec::new();
    let result = index
        .query(name, query)
        .delivery(FileDelivery::Locator)
        .try_for_each(|r| {
            ids.push(r.hit.id.to_owned());
            Ok::<_, Infallible>(())
        })
        .await;
    match result {
        Ok(summary) => Ok((ids, summary)),
        Err(ExecuteError::Query(e)) => Err(e),
        Err(ExecuteError::Callback(impossible)) => match impossible {},
    }
}

#[tokio::test]
async fn relation_guards_evidence_and_scoped_facets() {
    let index = fixture(true, FieldBackend::Flat).await;
    let q = Query::parse(r#""x" && places.name ?= "Berlin""#).unwrap();
    let mut matches = Vec::new();
    index
        .query("docs", q)
        .delivery(FileDelivery::Locator)
        .evidence(Default::default())
        .cancel(&CancelToken::none())
        .for_each(|r| {
            matches.extend(r.evidence.unwrap().matches);
        })
        .await
        .unwrap();
    assert!(
        matches
            .iter()
            .any(|m| m.kind == crate::MatchKind::Fts && !m.spans.is_empty())
    );
    assert!(
        matches
            .iter()
            .any(|m| m.target == Target::Data("places".parse().unwrap())
                && m.spans.is_empty()
                && m.value.is_none())
    );
    let q = Query::parse(r#"places.name ?= "Berlin""#).unwrap();
    let req = crate::FacetRequest {
        query: Some(&q),
        ..crate::FacetRequest::new("kind".parse().unwrap())
    };
    let facets = index
        .facets_cancellable("docs", &req, &CancelToken::none())
        .await
        .unwrap();
    assert_eq!(facets.buckets[0].count, 1);
    assert_eq!(facets.scanned_candidates, 0);
    for links in [8, 9] {
        let q = Query::parse(&format!("{}year = 1805", "next.".repeat(links))).unwrap();
        assert_eq!(index.explain("entries", &q).is_ok(), links == 8);
        let result = ids(&index, "entries", q).await;
        if links == 8 {
            assert_eq!(result.unwrap().0, ["e"]);
        } else {
            assert!(matches!(result, Err(Error::InvalidPredicate(_))));
        }
    }
    for (sort, wild) in [("places[*].name", true), ("entry.tags", false)] {
        let q = Query::parse(&format!("SORT BY {sort}")).unwrap();
        let err = ids(&index, "docs", q).await.unwrap_err();
        assert!(if wild {
            matches!(err, Error::WildcardSort)
        } else {
            matches!(err, Error::ContainerSortKey { .. })
        });
    }
    let source = crate::CancelSource::new();
    source.cancel();
    assert_eq!(
        index
            .facets_cancellable("docs", &req, &source.token())
            .await
            .unwrap_err(),
        Error::Cancelled
    );
}

#[tokio::test]
async fn universal_relation_prunes_then_verifies_when_exclusions_exceed_cap() {
    let mut index = FileIndex::new();
    let mut targets = vec![json!({"id":"yes","v":1})];
    targets.extend((0..=REVERSE_DISQUALIFY_CAP).map(|i| json!({"id":i.to_string(),"v":"unknown"})));
    collection(&mut index, "targets", &["v"], &targets, FieldBackend::Flat).await;
    collection(
        &mut index,
        "docs",
        &["r"],
        &[
            json!({"id":"one","r":["@targets/yes"]}),
            json!({"id":"both","r":["@targets/yes","@targets/0"]}),
            json!({"id":"no","r":["@targets/1"]}),
        ],
        FieldBackend::Flat,
    )
    .await;
    let q = Query::parse("r.v >= 1").unwrap();
    assert!(matches!(
        index.explain("docs", &q).unwrap().terms[0].route,
        AccessRoute::RelationCandidates { .. }
    ));
    let (hits, s) = ids(&index, "docs", q).await.unwrap();
    assert_eq!(hits, ["one"]);
    assert_eq!(s.candidates_scanned, 2);
}

#[tokio::test]
async fn duplicate_and_polymorphic_identities_are_qualified_and_live() {
    let mut index = FileIndex::new();
    for (name, rows) in [
        (
            "people",
            vec![json!({"id":"42","v":1}), json!({"id":"42","v":2})],
        ),
        ("orgs", vec![json!({"id":"42","v":3})]),
        (
            "docs",
            vec![
                json!({"id":"a","ref":"@people/42"}),
                json!({"id":"b","ref":"@orgs/42"}),
            ],
        ),
    ] {
        collection(&mut index, name, &["v", "ref"], &rows, FieldBackend::BTree).await;
    }
    for (q, want) in [
        ("ref.v ?= 1", vec!["a"]),
        ("ref.v = 1", vec![]),
        ("ref.v = 3", vec!["b"]),
        ("ref.v ?= 1 && ref.v ?= 2", vec!["a"]),
        ("SORT BY ref.v DESC", vec!["b", "a"]),
    ] {
        assert_eq!(
            ids(&index, "docs", Query::parse(q).unwrap())
                .await
                .unwrap()
                .0,
            want
        );
    }
    let q = Query::parse("ref.v:exists = false").unwrap();
    index.remove_collection("orgs");
    assert_eq!(ids(&index, "docs", q.clone()).await.unwrap().0, ["b"]);
    assert_eq!(
        index.collection_mut("people").unwrap().delete_by_id("42"),
        2
    );
    assert_eq!(ids(&index, "docs", q).await.unwrap().0, ["a", "b"]);
}

#[tokio::test]
async fn indexed_presence_and_duplicate_sort_resolve_without_source_verification() {
    let mut index = FileIndex::new();
    collection(
        &mut index,
        "target",
        &["title"],
        &[
            json!({"id":"dup","title":"Z"}),
            json!({"id":"dup","title":"A"}),
            json!({"id":"mid","title":"M"}),
            json!({"id":"nil","title":null}),
        ],
        FieldBackend::Flat,
    )
    .await;
    collection(
        &mut index,
        "docs",
        &["r"],
        &[
            json!({"id":"d","r":"@target/dup"}),
            json!({"id":"m","r":"@target/mid"}),
            json!({"id":"n","r":"@target/nil"}),
            json!({"id":"z","r":"@absent/z"}),
        ],
        FieldBackend::Flat,
    )
    .await;
    for (filter, want) in [
        ("r.title:exists = false", vec!["z"]),
        ("r.title:exists = true", vec!["d", "m", "n"]),
        ("r.title:null = false", vec!["d", "m", "z"]),
        ("r.title:null = true", vec!["n"]),
    ] {
        let (found, s) = ids(&index, "docs", Query::parse(filter).unwrap())
            .await
            .unwrap();
        assert_eq!(found, want);
        assert_eq!(s.candidates_scanned, 0);
    }
    let (sorted, _) = ids(&index, "docs", Query::parse("SORT BY r.title ASC").unwrap())
        .await
        .unwrap();
    assert_eq!(sorted, ["n", "m", "d", "z"]);
}

#[tokio::test]
async fn certain_or_winners_verify_field_comparisons_only_for_delivered_evidence() {
    let index = fixture(true, FieldBackend::Flat).await;
    let mut q = Query::parse(r#"@record.collection = "docs" || year = entry.year"#).unwrap();
    q.limit = Some(1);
    let mut matches = Vec::new();
    let summary = index
        .query("docs", q.clone())
        .delivery(FileDelivery::Locator)
        .evidence(Default::default())
        .cancel(&CancelToken::none())
        .for_each(|r| {
            matches.extend(r.evidence.unwrap().matches);
        })
        .await
        .unwrap();
    assert_eq!(summary.total, 7);
    // Only the delivered source row is decoded. Its target year is indexed.
    assert_eq!(summary.candidates_scanned, 1);
    assert!(
        matches
            .iter()
            .any(|m| m.target == Target::Data("entry".parse().unwrap()))
    );
    q.limit = Some(0);
    let summary = index
        .query("docs", q)
        .delivery(FileDelivery::Locator)
        .evidence(Default::default())
        .cancel(&CancelToken::none())
        .for_each(|_| {})
        .await
        .unwrap();
    assert_eq!(summary.candidates_scanned, 0);
}

#[cfg(feature = "locale-sort")]
#[tokio::test]
async fn relation_order_uses_compiled_collation_before_pagination() {
    let mut index = FileIndex::new();
    collection(
        &mut index,
        "targets",
        &["name"],
        &[
            json!({"id":"a","name":"Äpfel"}),
            json!({"id":"z","name":"Zug"}),
        ],
        FieldBackend::Flat,
    )
    .await;
    collection(
        &mut index,
        "docs",
        &["r"],
        &[
            json!({"id":"z","r":"@targets/z"}),
            json!({"id":"a","r":"@targets/a"}),
        ],
        FieldBackend::Flat,
    )
    .await;
    let mut q = Query::parse(r#"SORT BY r.name COLLATE "de""#).unwrap();
    q.limit = Some(1);
    let (page, summary) = ids(&index, "docs", q).await.unwrap();
    assert_eq!(page, ["a"]);
    assert_eq!(summary.total, 2);
}

#[tokio::test]
async fn target_scan_and_relation_sort_report_honest_io() {
    let mut index = FileIndex::new();
    collection(
        &mut index,
        "entries",
        &["year"],
        &[
            json!({"id":"e1","year":1810,"score":10}),
            json!({"id":"e2","year":1790,"score":42}),
            json!({"id":"e3","year":1800,"score":10}),
        ],
        FieldBackend::Flat,
    )
    .await;
    let docs: Vec<_> = (0..10)
        .map(|i| {
            let target = match i % 3 {
                0 => "@entries/e1",
                1 => "@entries/e2",
                _ => "@entries/e3",
            };
            json!({"id": format!("d{i}"), "entry": target, "kind": "poem"})
        })
        .collect();
    collection(
        &mut index,
        "docs",
        &["entry", "kind"],
        &docs,
        FieldBackend::Flat,
    )
    .await;

    let q = Query::parse("entry.score = 42").unwrap();
    let (hits, summary) = ids(&index, "docs", q.clone()).await.unwrap();
    assert_eq!(hits, ["d1", "d4", "d7"]);
    assert_eq!(summary.candidates_scanned, 3);

    let mut req = crate::FacetRequest::new("kind".parse().unwrap());
    req.query = Some(&q);
    let facets = index
        .facets_cancellable("docs", &req, &CancelToken::none())
        .await
        .unwrap();
    assert_eq!(facets.buckets.len(), 1);
    assert_eq!(facets.buckets[0].count, 3);
    assert_eq!(facets.scanned_candidates, 3);

    let mut sort_q = Query::parse("SORT BY entry.year ASC").unwrap();
    sort_q.offset = 2;
    sort_q.limit = Some(3);
    let (page, summary) = ids(&index, "docs", sort_q).await.unwrap();
    assert_eq!(summary.total, 10);
    assert_eq!(page, ["d7", "d2", "d5"]);
    assert_eq!(
        (summary.candidates_scanned, summary.scan_files_opened),
        (0, 0)
    );
}

#[tokio::test]
async fn cross_relation_field_cmp_handles_nested_arrays_and_shared_wildcard_scoping() {
    let mut index = FileIndex::new();
    collection(
        &mut index,
        "targets",
        &[],
        &[json!({"id":"t1","years":[[1800, 1805]]})],
        FieldBackend::Flat,
    )
    .await;
    collection(
        &mut index,
        "agents",
        &[],
        &[
            json!({"id":"a1","default_role":"editor"}),
            json!({"id":"a2","default_role":"author"}),
        ],
        FieldBackend::Flat,
    )
    .await;
    collection(
        &mut index,
        "docs",
        &["r"],
        &[
            json!({"id":"d1","r":"@targets/t1","y":1805}),
            json!({"id":"d2","r":"@targets/t1","y":1900}),
            json!({"id":"d_all","agents":[
                {"agent":"@agents/a1","role":"editor"},
                {"agent":"@agents/a2","role":"author"}
            ]}),
            json!({"id":"d_one","agents":[
                {"agent":"@agents/a1","role":"editor"},
                {"agent":"@agents/a2","role":"printer"}
            ]}),
            json!({"id":"d_cross","agents":[
                {"agent":"@agents/a1","role":"author"},
                {"agent":"@agents/a2","role":"editor"}
            ]}),
        ],
        FieldBackend::Flat,
    )
    .await;

    let (nested, _) = ids(&index, "docs", Query::parse("r.years ?= y").unwrap())
        .await
        .unwrap();
    assert_eq!(nested, ["d1"]);

    let (scoped_any, _) = ids(
        &index,
        "docs",
        Query::parse("agents[*].agent.default_role ?= agents[*].role").unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(scoped_any, ["d_all", "d_one"]);

    let (scoped_all, _) = ids(
        &index,
        "docs",
        Query::parse("agents[*].agent.default_role = agents[*].role").unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(scoped_all, ["d_all"]);
}

#[tokio::test]
async fn compare_columns_skips_targets_when_local_predicate_rejects_source() {
    let mut index = FileIndex::new();
    let targets: Vec<_> = (0..5)
        .map(|i| json!({"id": format!("t{i}"), "v": i}))
        .collect();
    collection(&mut index, "targets", &[], &targets, FieldBackend::Flat).await;
    let docs: Vec<_> = (0..5)
        .map(|i| {
            json!({
                "id": format!("d{i}"),
                "flag": if i == 2 { 1 } else { 0 },
                "y": i,
                "r": format!("@targets/t{i}"),
            })
        })
        .collect();
    collection(&mut index, "docs", &["r"], &docs, FieldBackend::Flat).await;

    let (hits, summary) = ids(&index, "docs", Query::parse("flag = 1 && y = r.v").unwrap())
        .await
        .unwrap();
    assert_eq!(hits, ["d2"]);
    // 5 source docs pre-filtered for unindexed `flag = 1`, then only 1 target loaded (no source re-read).
    assert_eq!(summary.candidates_scanned, 6);
}

#[tokio::test]
async fn indexed_universal_relation_with_terminal_arrays_skips_empty_arrays_without_target_scans() {
    let mut index = FileIndex::new();
    collection(
        &mut index,
        "targets",
        &["tags", "v"],
        &[
            json!({"id":"ok","tags":[1, 1],"v":2}),
            json!({"id":"empty","tags":[],"v":3}),
            json!({"id":"nested_empty","tags":[[]],"v":4}),
            json!({"id":"bad","tags":[1, 9],"v":9}),
        ],
        FieldBackend::Flat,
    )
    .await;
    collection(
        &mut index,
        "docs",
        &["r"],
        &[
            json!({"id":"d1","r":["@targets/ok","@targets/empty","@targets/nested_empty"]}),
            json!({"id":"d2","r":["@targets/ok","@targets/bad"]}),
        ],
        FieldBackend::Flat,
    )
    .await;

    // Single-valued indexed target field: universal relation resolves with zero target or source scans.
    let (single_hits, single_summary) = ids(&index, "docs", Query::parse("r.v <= 5").unwrap())
        .await
        .unwrap();
    assert_eq!(single_hits, ["d1"]);
    assert_eq!(single_summary.candidates_scanned, 0);

    // Multivalued terminal-array field: `leaf_slots` skips `[]` and `[[]]` with zero scans;
    // only the 2 candidates matching `tags ?= 1` (`ok` and `bad`) verify `tags = 1`.
    let (arr_hits, arr_summary) = ids(&index, "docs", Query::parse("r.tags = 1").unwrap())
        .await
        .unwrap();
    assert_eq!(arr_hits, ["d1"]);
    assert_eq!(arr_summary.candidates_scanned, 2);
}

#[tokio::test]
async fn forward_relation_sort_matches_decoded_one_and_two_hop_pages() {
    let mut index = FileIndex::new();
    let backend = FieldBackend::Flat;
    collection(
        &mut index,
        "series",
        &["title"],
        &[json!({"id":"s","title":"B"}), json!({"id":"t","title":"A"})],
        backend,
    )
    .await;
    collection(
        &mut index,
        "entries",
        &["series", "year"],
        &[
            json!({"id":"a","year":1900,"series":"@series/t"}),
            json!({"id":"b","year":1800,"series":"@series/s"}),
            json!({"id":"m"}),
        ],
        backend,
    )
    .await;
    let docs: Vec<_> = (0..64)
        .map(|i| {
            json!({"id":format!("s{i}"),"entry":
        (["@entries/a","@entries/b","@entries/m","@entries/absent"][i%4])})
        })
        .collect();
    collection(&mut index, "docs", &["entry", "entry.year"], &docs, backend).await;
    let oracle = Oracle::read(&index).await;
    for field in ["entry.year", "entry.series.title"] {
        for dir in ["ASC", "DESC"] {
            let mut q = Query::parse(&format!("SORT BY {field} {dir}")).unwrap();
            q.offset = 5;
            q.limit = Some(20);
            let want = oracle.page("docs", &q);
            let (page, s) = ids(&index, "docs", q).await.unwrap();
            assert_eq!(page, want);
            assert_eq!((s.candidates_scanned, s.scan_files_opened), (0, 0));
        }
    }
    let mut extractor = index.field_extractor();
    let q = "entry.year".parse().unwrap();
    let got = extractor
        .extract("docs", &decode(docs[0].clone()), &q, &CancelToken::none())
        .await
        .unwrap();
    assert_eq!(got, Some(Value::Number("1900".into())));
    assert_eq!(
        (extractor.files_opened(), extractor.candidates_scanned()),
        (0, 0)
    );
}

#[tokio::test]
async fn forward_relation_mixed_inline_objects_use_decoded_fallback() {
    let mut index = FileIndex::new();
    collection(
        &mut index,
        "target",
        &["year"],
        &[json!({"id":"a","year":3})],
        FieldBackend::Flat,
    )
    .await;
    collection(
        &mut index,
        "docs",
        &["r", "r.year"],
        &[
            json!({"id":"b","r":"@target/a"}),
            json!({"id":"a","r":{"year":4}}),
        ],
        FieldBackend::Flat,
    )
    .await;
    let q = Query::parse("SORT BY r.year").unwrap();
    let want = Oracle::read(&index).await.page("docs", &q);
    let (page, s) = ids(&index, "docs", q).await.unwrap();
    assert_eq!(page, want);
    assert!(s.candidates_scanned >= 2);
}

#[tokio::test]
async fn index_query_builder_collect_count_and_relations() {
    let mut index = fixture(true, FieldBackend::Flat).await;
    collection(
        &mut index,
        "contents",
        &["entry"],
        &[json!({"id":"source","entry":"@entries/e"})],
        FieldBackend::Flat,
    )
    .await;
    let query = || index.parse_query("contents", "entry.year >= 1800").unwrap();
    let page = query()
        .limit(5)
        .delivery(FileDelivery::Record)
        .collect()
        .await
        .unwrap();
    assert_eq!(page.hits.len(), 1);
    assert_eq!(page.hits[0].hit.id, "source");
    assert!(page.hits[0].record.is_some());
    assert_eq!(
        query().evidence(Default::default()).count().await.unwrap(),
        1
    );
    // Verify yielded FileHit borrows the index lifetime independently of the collection name str.
    let mut borrowed_hits = Vec::new();
    {
        let local_name = String::from("contents");
        index
            .parse_query(&local_name, "entry.year >= 1800")
            .unwrap()
            .for_each(|res| borrowed_hits.push(res.hit))
            .await
            .unwrap();
    }
    assert_eq!(borrowed_hits.len(), 1);
    assert_eq!(borrowed_hits[0].id, "source");
}

#[tokio::test]
async fn reopened_target_with_delta_duplicate_preserves_universal_relation_semantics() {
    struct TempDir(std::path::PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let mut original = FileIndex::new();
    collection(
        &mut original,
        "target",
        &["v"],
        &[json!({"id":"t","v":1})],
        FieldBackend::Flat,
    )
    .await;
    collection(
        &mut original,
        "docs",
        &["r"],
        &[json!({"id":"d","r":"@target/t"})],
        FieldBackend::Flat,
    )
    .await;
    let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = TempDir(
        std::env::temp_dir().join(format!("obj-mapped-relation-{}-{id}", std::process::id())),
    );
    std::fs::create_dir(&dir.0).unwrap();
    original.save(&dir.0).unwrap();
    let mut opened =
        FileIndex::<Loader>::open(&dir.0, BuildOptions::default(), Default::default()).unwrap();
    for added in [false, true] {
        if added {
            for index in [&mut original, &mut opened] {
                index
                    .collection_mut("target")
                    .unwrap()
                    .add(br#"{"id":"t","v":2}"#, "t")
                    .await
                    .unwrap();
            }
        }
        assert_eq!(
            opened
                .collection("target")
                .unwrap()
                .catalog
                .has_duplicate_ids(),
            added
        );
        for (expr, want) in [("r.v = 1", !added), ("r.v ?= 1", true), ("r.v ?= 2", added)] {
            let q = Query::parse(expr).unwrap();
            let (expected, _) = ids(&original, "docs", q.clone()).await.unwrap();
            assert_eq!(expected.len(), usize::from(want));
            assert_eq!(ids(&opened, "docs", q).await.unwrap().0, expected);
        }
    }
}
