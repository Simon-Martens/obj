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
