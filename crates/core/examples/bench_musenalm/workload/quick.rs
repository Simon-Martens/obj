use std::ops::Range;

use obj_core::{
    CaseSensitivity::{self, Insensitive, Sensitive},
    Comparison::{self, Eq, Ge, Gt, Lt, Ne},
    Path, PathStep, Sort,
    SortDirection::{self, Ascending, Descending},
    Term,
};
use serde_json::{Value, json};

use super::{Case, compare, filter, fts, path};

pub(super) fn cases() -> impl Iterator<Item = Case> {
    [
        agents(),
        contents(),
        entries(),
        items(),
        pages(),
        places(),
        series(),
    ]
    .into_iter()
    .flatten()
}

fn agents() -> Vec<Case> {
    let scope = "agents";
    let mut cases = comparisons(
        scope,
        [
            ("agent_edited", "edit_state", Eq, json!("Edited")),
            ("agent_review", "edit_state", Eq, json!("Review")),
            ("agent_not_edited", "edit_state", Ne, json!("Edited")),
            ("agent_corporate", "corporate_body", Eq, json!(true)),
            ("agent_empty_refs", "refs", Eq, json!("")),
            ("agent_baumer", "name", Eq, json!("Bäumer")),
        ],
    );
    cases.push(filter(
        "agent_names_m",
        scope,
        vec![
            compare("name", Ge, json!("M")),
            compare("name", Lt, json!("N")),
        ],
    ));
    cases.extend(text_cases(
        scope,
        [
            ("agent_friedrich", "Friedrich", Sensitive),
            ("agent_goethe", "Goethe", Insensitive),
            ("agent_mueller", "Müller", Insensitive),
            ("agent_gnd", "GND", Sensitive),
        ],
    ));
    cases.push(sorted(
        filter(
            "agent_review_page",
            scope,
            vec![compare("edit_state", Eq, json!("Review"))],
        ),
        "name",
        Ascending,
        0..5,
    ));
    cases
}

fn contents() -> Vec<Case> {
    let scope = "contents";
    let mut cases = comparisons(
        scope,
        [
            ("content_numbering_one", "numbering", Eq, json!(1)),
            ("content_numbering_22", "numbering", Eq, json!(22)),
            ("content_numbering_large", "numbering", Gt, json!(100)),
            ("content_numbering_string", "numbering", Eq, json!("1")),
            ("content_entry", "entry", Eq, json!("ji8xqaxd90jx0zj")),
            ("content_empty_language", "language", Eq, json!([])),
            ("content_graphik", "preferred_title", Eq, json!("[Graphik]")),
        ],
    );
    cases.push(filter(
        "content_numbering_band",
        scope,
        vec![
            compare("numbering", Ge, json!(20)),
            compare("numbering", Lt, json!(25)),
        ],
    ));
    cases.extend(text_cases(
        scope,
        [
            ("content_gedichte", "Gedichte", Sensitive),
            ("content_almanach", "almanach", Insensitive),
        ],
    ));
    cases.push(filter(
        "content_numbering_gedicht",
        scope,
        vec![
            compare("numbering", Ge, json!(20)),
            fts("Gedicht", Sensitive),
        ],
    ));
    cases.push(sorted(
        filter("content_numbering_asc_page", scope, vec![]),
        "numbering",
        Ascending,
        20..45,
    ));
    cases
}

fn entries() -> Vec<Case> {
    let scope = "entries";
    let mut cases = comparisons(
        scope,
        [
            ("entry_year_1825", "year", Eq, json!(1825)),
            ("entry_pre_1800", "year", Lt, json!(1800)),
            ("entry_1850_or_later", "year", Ge, json!(1850)),
            ("entry_not_1808", "year", Ne, json!(1808)),
            ("entry_empty_language", "language", Eq, json!([])),
            ("entry_null_edit_data", "edit_fielddata", Eq, json!(null)),
            ("entry_empty_annotation", "annotation", Eq, json!("")),
        ],
    );
    cases.extend([
        filter(
            "entry_language_english",
            scope,
            vec![equal(
                Path(vec![PathStep::Key("language".into()), PathStep::Each]),
                json!("eng"),
            )],
        ),
        filter(
            "entry_place",
            scope,
            vec![equal(
                Path(vec![PathStep::Key("places".into()), PathStep::Each]),
                json!("d7kbujq7399g22j"),
            )],
        ),
        filter(
            "entry_taschenbuch",
            scope,
            vec![fts("Taschenbuch", Insensitive)],
        ),
        filter(
            "entry_year_almanach",
            scope,
            vec![compare("year", Ge, json!(1800)), fts("Almanach", Sensitive)],
        ),
        sorted(
            filter("entry_year_page", scope, vec![]),
            "year",
            Ascending,
            30..55,
        ),
    ]);
    cases
}

fn items() -> Vec<Case> {
    let scope = "items";
    let mut cases = comparisons(
        scope,
        [
            ("item_private", "public", Eq, json!(false)),
            ("item_not_private", "public", Ne, json!(false)),
            ("item_condition_3b", "condition", Eq, json!("3b")),
            ("item_empty_condition", "condition", Eq, json!("")),
            (
                "item_foundation",
                "owner",
                Eq,
                json!("Theodor Springmann Stiftung"),
            ),
            ("item_review", "edit_state", Eq, json!("Review")),
            ("item_location", "location", Eq, json!("105B04")),
            ("item_empty_scans", "scans", Eq, json!([])),
        ],
    );
    cases.extend(text_cases(
        scope,
        [
            ("item_geschichte", "geschichte", Insensitive),
            ("item_wien", "Wien", Insensitive),
        ],
    ));
    cases.push(filter(
        "item_private_4b",
        scope,
        vec![
            compare("public", Eq, json!(false)),
            compare("condition", Eq, json!("4b")),
        ],
    ));
    cases.push(sorted(
        filter("item_location_page", scope, vec![]),
        "location",
        Descending,
        12..32,
    ));
    cases
}

fn pages() -> Vec<Case> {
    let scope = "pages";
    let mut cases = comparisons(
        scope,
        [
            ("page_empty_type", "type", Eq, json!("")),
            ("page_introduction", "title", Eq, json!("Einleitung")),
            (
                "page_title_before_literatur",
                "title",
                Lt,
                json!("Literatur"),
            ),
            ("page_missing_is_null", "missing", Eq, json!(null)),
            ("page_contact", "key", Eq, json!("kontakt")),
        ],
    );
    cases.push(filter("page_contact_data", scope, vec![compare("data", Eq, json!({
        "description": concat!(
            "Musenalm: Verzeichnis deutschsprachiger Almanache des 18. und 19. Jahrhunderts. ",
            "Kontakt zur Redaktion."
        ),
        "keywords": ""
    }))]));
    cases.extend(text_cases(
        scope,
        [
            ("page_literatur", "Literatur", Sensitive),
            ("page_musenalm", "Musenalm", Insensitive),
            ("page_literal_brackets", "[]", Sensitive),
        ],
    ));
    cases.extend([
        sorted(
            filter("page_title_slice", scope, vec![]),
            "title",
            Ascending,
            1..4,
        ),
        sorted(
            filter("page_key_zero_limit", scope, vec![]),
            "key",
            Descending,
            0..0,
        ),
        sorted(
            filter("page_missing_sort", scope, vec![]),
            "missing",
            Ascending,
            2..4,
        ),
    ]);
    cases
}

fn places() -> Vec<Case> {
    let scope = "places";
    let mut cases = comparisons(
        scope,
        [
            ("place_fictional", "fictional", Eq, json!(true)),
            ("place_not_real", "fictional", Ne, json!(false)),
            ("place_edited", "edit_state", Eq, json!("Edited")),
            ("place_aachen", "name", Eq, json!("Aachen")),
            ("place_empty_pseudonyms", "pseudonyms", Eq, json!("")),
            ("place_empty_annotation", "annotation", Eq, json!("")),
        ],
    );
    cases.push(filter(
        "place_names_b",
        scope,
        vec![
            compare("name", Ge, json!("B")),
            compare("name", Lt, json!("C")),
        ],
    ));
    cases.extend(text_cases(
        scope,
        [
            ("place_frankfurt", "Frankfurt", Sensitive),
            ("place_muenchen", "München", Insensitive),
        ],
    ));
    cases.extend([
        filter(
            "place_real_berlin",
            scope,
            vec![
                compare("fictional", Eq, json!(false)),
                fts("Berlin", Sensitive),
            ],
        ),
        sorted(
            filter("place_fictional_page", scope, vec![]),
            "fictional",
            Ascending,
            197..210,
        ),
        sorted(
            filter("place_name_desc_page", scope, vec![]),
            "name",
            Descending,
            0..10,
        ),
    ]);
    cases
}

fn series() -> Vec<Case> {
    let scope = "series";
    let mut cases = comparisons(
        scope,
        [
            ("series_annual", "frequency", Eq, json!("jährlich")),
            ("series_empty_frequency", "frequency", Eq, json!("")),
            ("series_not_annual", "frequency", Ne, json!("jährlich")),
            ("series_review", "edit_state", Eq, json!("Review")),
            ("series_empty_annotation", "annotation", Eq, json!("")),
            ("series_empty_entries", "entries", Eq, json!([])),
        ],
    );
    cases.extend([
        filter(
            "series_frequency_j",
            scope,
            vec![
                compare("frequency", Ge, json!("j")),
                compare("frequency", Lt, json!("k")),
            ],
        ),
        filter(
            "series_related_entry",
            scope,
            vec![equal(
                Path(vec![
                    PathStep::Key("related_entries".into()),
                    PathStep::Each,
                    PathStep::Key("entry".into()),
                ]),
                json!("1usizmdfoe2i1z2"),
            )],
        ),
    ]);
    cases.extend(text_cases(
        scope,
        [
            ("series_taschenbuch", "Taschenbuch", Sensitive),
            ("series_kalender", "Kalender", Insensitive),
        ],
    ));
    cases.extend([
        filter(
            "series_annual_almanach",
            scope,
            vec![
                compare("frequency", Eq, json!("jährlich")),
                fts("Almanach", Sensitive),
            ],
        ),
        sorted(
            filter("series_frequency_page", scope, vec![]),
            "frequency",
            Descending,
            5..25,
        ),
    ]);
    cases
}

fn comparisons<const COUNT: usize>(
    collection: &'static str,
    cases: [(&'static str, &str, Comparison, Value); COUNT],
) -> Vec<Case> {
    cases
        .into_iter()
        .map(|(name, field, comparison, literal)| {
            filter(name, collection, vec![compare(field, comparison, literal)])
        })
        .collect()
}

fn text_cases<const COUNT: usize>(
    collection: &'static str,
    cases: [(&'static str, &str, CaseSensitivity); COUNT],
) -> impl Iterator<Item = Case> {
    cases
        .into_iter()
        .map(move |(name, needle, mode)| filter(name, collection, vec![fts(needle, mode)]))
}

fn equal(path: Path, literal: Value) -> Term<'static> {
    Term::Compare {
        path,
        comparison: Eq,
        literal: obj_core::Literal::from_record(&literal).unwrap(),
    }
}

fn sorted(mut case: Case, key: &str, direction: SortDirection, page: Range<u64>) -> Case {
    case.query.sort = Some(Sort {
        path: path(key),
        direction,
    });
    case.query.offset = page.start;
    case.query.limit = Some(page.end - page.start);
    case
}
