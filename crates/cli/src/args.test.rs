use clap::Parser;
use obj_core::{Path as FieldPath, PathStep, Sort, SortDirection};

use super::*;

#[test]
fn parse_sort_flag_handles_directions_and_quoted_colons() {
    assert_eq!(
        parse_sort_flag("year").unwrap(),
        Sort {
            collation: None,
            path: FieldPath(vec![PathStep::Key("year".into())]).into(),
            direction: SortDirection::Ascending,
        }
    );
    assert_eq!(
        parse_sort_flag("helpful_vote:desc").unwrap(),
        Sort {
            collation: None,
            path: FieldPath(vec![PathStep::Key("helpful_vote".into())]).into(),
            direction: SortDirection::Descending,
        }
    );
    assert_eq!(
        parse_sort_flag(r#"["a:b"]:ASC"#).unwrap(),
        Sort {
            collation: None,
            path: FieldPath(vec![PathStep::Key("a:b".into())]).into(),
            direction: SortDirection::Ascending,
        }
    );
    assert!(parse_sort_flag("").is_err());
    assert!(parse_sort_flag("year:sideways").is_err());
}

#[test]
fn arguments_validate_conflicts_and_modes() {
    let missing = Arguments::try_parse_from(["obj"]).unwrap();
    assert!(missing.validate().is_err());

    let tui = Arguments::try_parse_from(["obj", "--tui"]).unwrap();
    assert!(tui.validate().is_ok());

    let refresh_only = Arguments::try_parse_from(["obj", "--refresh"]).unwrap();
    assert!(refresh_only.validate().is_ok());

    let rebuild_only = Arguments::try_parse_from(["obj", "--rebuild"]).unwrap();
    assert!(rebuild_only.validate().is_ok());

    assert!(Arguments::try_parse_from(["obj", "--refresh", "--rebuild"]).is_err());

    let both = Arguments::try_parse_from(["obj", "-c", "obj.json", "-p", "data"]).unwrap();
    assert!(both.validate().is_err());

    let query_file_with_query =
        Arguments::try_parse_from(["obj", "--query-file", "q.txt", "n = 1"]).unwrap();
    assert!(query_file_with_query.validate().is_err());

    let zero_workers = Arguments::try_parse_from(["obj", "--workers", "0", "--tui"]).unwrap();
    assert!(zero_workers.validate().is_err());

    let regex =
        Arguments::try_parse_from(["obj", "--regex", "Goethe|Schiller", "-s", "year > 1800"])
            .unwrap();
    assert!(regex.validate().is_ok());
    assert!(Arguments::try_parse_from(["obj", "--regex", "foo", "--fts", "bar"]).is_err());
    let combined_fts = Arguments::try_parse_from([
        "obj",
        "--fts",
        "headphones",
        "rating = 5 SORT BY helpful_vote DESC",
    ])
    .unwrap();
    assert!(combined_fts.validate().is_ok());
    assert!(!combined_fts.case_sensitive);
}

#[test]
fn compound_sort_flag_preserves_quoted_delimiters() {
    let sorts = parse_sort_flags(r#"year:desc,["a,b:c"]:asc"#).unwrap();
    assert_eq!(sorts.len(), 2);
    assert_eq!(sorts[0], parse_sort_flag("year:desc").unwrap());
    assert_eq!(sorts[1], parse_sort_flag(r#"["a,b:c"]:asc"#).unwrap());
    assert!(parse_sort_flags("year,").is_err());
}

#[test]
fn parses_json_format_pretty_envelope_relations_as_id_and_output() {
    let a = Arguments::try_parse_from([
        "obj",
        "--format",
        "json",
        "--pretty",
        "--envelope",
        "--relations-as-id",
        "-o",
        "out.json",
        "--fts",
        "foo",
    ])
    .unwrap();
    a.validate().unwrap();
    assert!(a.pretty && a.envelope && a.relations_as_id);
    assert_eq!(a.output.unwrap(), std::path::Path::new("out.json"));
}

#[test]
fn rejects_pretty_without_json_format() {
    assert!(
        Arguments::try_parse_from(["obj", "--pretty", "--fts", "x"])
            .unwrap()
            .validate()
            .is_err()
    );
}

#[test]
fn rejects_envelope_and_relations_as_id_for_table_ids_and_ndjson() {
    for format in ["table", "ids", "ndjson"] {
        for flag in ["--relations-as-id", "--envelope"] {
            assert!(
                Arguments::try_parse_from(["obj", "--format", format, flag, "--fts", "x"])
                    .unwrap()
                    .validate()
                    .is_err()
            );
        }
    }
}

#[test]
fn rejects_json_format_with_query_file() {
    assert!(
        Arguments::try_parse_from(["obj", "--format", "json", "--query-file", "q"])
            .unwrap()
            .validate()
            .is_err()
    );
}

#[test]
fn rejects_output_with_tui() {
    assert!(
        Arguments::try_parse_from(["obj", "--tui", "-o", "-"])
            .unwrap()
            .validate()
            .is_err()
    );
}

#[test]
fn validates_tag_flags_and_allows_tag_only_queries() {
    let ok = Arguments::try_parse_from(["obj", "--tag", "items", "--tag", "rare"]).unwrap();
    ok.validate().unwrap();
    assert_eq!(ok.tags, ["items", "rare"]);
    let too_long = "x".repeat(obj_core::TAG_BYTES_MAX + 1);
    for bad in ["", "a\nb", too_long.as_str()] {
        assert!(
            Arguments::try_parse_from(["obj", "--tag", bad])
                .unwrap()
                .validate()
                .is_err(),
            "{bad:?}"
        );
    }
}

#[test]
fn rejects_schema_modifier_flags_without_activation() {
    for argv in [
        vec!["obj", "--check-fs"],
        vec!["obj", "--strict-schema-tags"],
        vec!["obj", "--no-schema-scan"],
        vec!["obj", "--check-fs", "n = 1"],
    ] {
        let err = Arguments::try_parse_from(&argv)
            .unwrap()
            .validate()
            .unwrap_err();
        assert!(err.contains("schema options require"), "{argv:?}: {err}");
    }
    for argv in [
        vec!["obj", "--validate", "--check-fs"],
        vec!["obj", "--schema", "s.json", "--no-schema-scan"],
        vec![
            "obj",
            "--schema-mode",
            "invalid-only",
            "--strict-schema-tags",
        ],
    ] {
        Arguments::try_parse_from(&argv)
            .unwrap()
            .validate()
            .unwrap();
    }
}

#[test]
fn rejects_validate_with_conflicting_modes() {
    for flag in [
        vec!["--tui"],
        vec!["--fields"],
        vec!["--facets", "a"],
        vec!["--query-file", "q.txt"],
        vec!["--output", "out.json"],
    ] {
        let mut argv = vec!["obj", "--validate"];
        argv.extend(flag);
        let rejected = match Arguments::try_parse_from(&argv) {
            Err(_) => true,
            Ok(parsed) => parsed.validate().is_err(),
        };
        assert!(rejected, "{argv:?}");
    }
}
