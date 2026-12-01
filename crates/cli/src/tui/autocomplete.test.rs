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
}
