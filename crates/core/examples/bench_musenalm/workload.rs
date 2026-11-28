mod quick;

use obj_core::{CaseSensitivity, Comparison, Path, PathStep, Query, Sort, SortDirection, Term};
use serde_json::{Value, json};

/// A named typed query against one collection or each collection in order.
pub(crate) struct Case {
    pub(crate) name: &'static str,
    collection: Option<&'static str>,
    pub(crate) query: Query<'static>,
}

impl Case {
    pub(crate) fn expected_full(&self) -> Option<u64> {
        match self.name {
            "fictional_false" => Some(203),
            "year_1808" => Some(60),
            "year_range" => Some(3308),
            "german_entries" => Some(4922),
            "numbering_fraction" => Some(66),
            "public_items" => Some(0),
            "goethe_all" => Some(541),
            _ => None,
        }
    }

    pub(crate) fn includes(&self, collection: &str) -> bool {
        self.collection.is_none_or(|scope| collection == scope)
    }
}

pub(crate) fn fields(collection: &str) -> Vec<Path> {
    match collection {
        "agents" => vec![path("edit_state")],
        "contents" => vec![path("numbering"), path("entry")],
        "entries" => vec![
            path("year"),
            Path(vec![PathStep::Key("language".into()), PathStep::Each]),
        ],
        "items" => vec![path("public")],
        "places" => vec![path("fictional")],
        "series" => vec![path("frequency")],
        _ => vec![],
    }
}

pub(crate) fn cases() -> Vec<Case> {
    let mut cases = anchors();
    cases.extend(route_cases());
    cases
}

pub(crate) fn quick_cases() -> Vec<Case> {
    let mut cases = cases();
    cases.extend(quick::cases());
    assert_eq!(cases.len(), 100);
    cases
}

fn anchors() -> Vec<Case> {
    use Comparison::{Eq, Ge, Gt, Lt};

    vec![
        filter(
            "fictional_false",
            "places",
            vec![compare("fictional", Eq, json!(false))],
        ),
        filter(
            "year_1808",
            "entries",
            vec![compare("year", Eq, json!(1808))],
        ),
        filter(
            "year_range",
            "entries",
            vec![
                compare("year", Ge, json!(1800)),
                compare("year", Lt, json!(1850)),
            ],
        ),
        filter(
            "german_entries",
            "entries",
            vec![Term::Compare {
                path: Path(vec![PathStep::Key("language".into()), PathStep::Each]),
                comparison: Eq,
                literal: "ger".into(),
            }],
        ),
        filter(
            "numbering_fraction",
            "contents",
            vec![
                compare("numbering", Gt, json!(1)),
                compare("numbering", Lt, json!(2)),
            ],
        ),
        filter(
            "public_items",
            "items",
            vec![compare("public", Eq, json!(true))],
        ),
        Case {
            name: "goethe_all",
            collection: None,
            query: Query {
                terms: vec![fts("Goethe", CaseSensitivity::Insensitive)],
                ..Query::default()
            },
        },
    ]
}

fn route_cases() -> Vec<Case> {
    use CaseSensitivity::{Insensitive, Sensitive};
    use Comparison::Eq;

    let year = compare("year", Eq, json!(1808));
    let goethe = fts("Goethe", Insensitive);
    vec![
        filter(
            "unindexed_name",
            "places",
            vec![compare("name", Eq, json!("Heilbronn"))],
        ),
        filter(
            "year_then_fts",
            "entries",
            vec![year.clone(), goethe.clone()],
        ),
        filter("fts_then_year", "entries", vec![goethe, year]),
        filter("unicode_short", "agents", vec![fts("ü", Insensitive)]),
        filter("numeric_text", "contents", vec![fts("1808", Sensitive)]),
        ordered(
            "numbering_page",
            "contents",
            "numbering",
            SortDirection::Descending,
        ),
        ordered("name_page", "places", "name", SortDirection::Ascending),
        Case {
            name: "input_page",
            collection: Some("contents"),
            query: Query {
                limit: Some(50),
                ..Query::default()
            },
        },
        filter("input_all", "contents", vec![]),
    ]
}

fn filter(name: &'static str, collection: &'static str, terms: Vec<Term<'static>>) -> Case {
    Case {
        name,
        collection: Some(collection),
        query: Query {
            terms,
            ..Query::default()
        },
    }
}

fn ordered(
    name: &'static str,
    collection: &'static str,
    key: &str,
    direction: SortDirection,
) -> Case {
    Case {
        name,
        collection: Some(collection),
        query: Query {
            sort: Some(Sort {
                path: path(key),
                direction,
            }),
            offset: 10,
            limit: Some(50),
            ..Query::default()
        },
    }
}

fn path(key: &str) -> Path {
    Path(vec![PathStep::Key(key.into())])
}

fn compare(key: &str, comparison: Comparison, literal: Value) -> Term<'static> {
    Term::Compare {
        path: path(key),
        comparison,
        literal: obj_core::Literal::from_record(&literal).unwrap(),
    }
}

fn fts(needle: &str, case: CaseSensitivity) -> Term<'static> {
    Term::Fts {
        needle: needle.into(),
        case,
    }
}

#[cfg(test)]
#[path = "workload/workload.test.rs"]
mod tests;
