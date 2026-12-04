use super::*;
#[test]
fn filter_cursor_ranges_and_quoting() {
    for op in [
        "=", "!=", "?=", "?!=", "~", "~i", "!~", "!~i", "?~", "?~i", "?!~", "?!~i", "<", "<=",
        "?<", "?<=", ">", ">=", "?>", "?>=",
    ] {
        let mut input = Input::with_text(format!("(ä {op} 'Müxxx' || title = 3)"));
        input.cursor = input.text.split("xxx").next().unwrap().chars().count();
        let ctx = parse_completion_context(&input).unwrap();
        assert_eq!(ctx.kind, CompletionKind::Value("ä".parse().unwrap()));
        assert_eq!(ctx.prefix, "Mü");
        assert_eq!(ctx.pattern, op.contains('~'));
        input.replace(ctx.range.start, ctx.range.end, "\"München\"");
        assert_eq!(input.text, format!("(ä {op} \"München\" || title = 3)"));
    }
    let ctx = parse_completion_context(&Input::with_text(r#"name = "a && b" || (pref"#)).unwrap();
    assert_eq!(ctx.kind, CompletionKind::Field);
    assert_eq!(ctx.prefix, "pref");
    assert!(!ctx.quoted);
    assert!(ctx.after_connector);

    // `SORT BY` clauses and comma-separated sort keys trigger field completion.
    let sort_empty = parse_completion_context(&Input::with_text("rating = 5 SORT BY ")).unwrap();
    assert_eq!(sort_empty.kind, CompletionKind::Field);
    assert_eq!(sort_empty.prefix, "");
    assert!(sort_empty.after_connector);

    let sort_prefix =
        parse_completion_context(&Input::with_text("SORT BY rating DESC, h")).unwrap();
    assert_eq!(sort_prefix.kind, CompletionKind::Field);
    assert_eq!(sort_prefix.prefix, "h");
    assert!(sort_prefix.after_connector);

    // A field literally named `sort` is not mistaken for a `SORT BY` clause.
    let sort_field = parse_completion_context(&Input::with_text("sort = 1")).unwrap();
    assert_eq!(
        sort_field.kind,
        CompletionKind::Value("sort".parse().unwrap())
    );
    assert_eq!(sort_field.prefix, "1");
    assert!(!sort_field.quoted);

    assert!(could_be_non_string(""));
    assert!(could_be_non_string("5"));
    assert!(could_be_non_string("-12"));
    assert!(could_be_non_string("tr"));
    assert!(could_be_non_string("F"));
    assert!(could_be_non_string("nu"));
    assert!(!could_be_non_string("ca"));
    assert!(!could_be_non_string("berlin"));
}
