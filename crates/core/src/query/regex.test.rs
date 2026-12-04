use super::*;
use crate::query::tests::{run, scan};
use crate::{
    Collection, Query, Settings, Term,
    diagnostics::{AccessRoute, ScanReason},
};
use serde_json::{Value, json};

fn reference(regex: &Regex, row: &Value) -> bool {
    match row {
        Value::Array(values) => values.iter().any(|v| reference(regex, v)),
        Value::Object(fields) => fields.values().any(|v| reference(regex, v)),
        Value::String(s) => regex.is_match(s),
        Value::Number(n) => regex.is_match(&n.to_string()),
        _ => false,
    }
}

#[test]
fn indexed_candidates_match_independent_scalar_search() {
    let rows = [
        json!({"Goethe":true,"title":"Schiller","year":1808}),
        json!(["Goethe", "Schiller", "a中b"]),
        json!("Straße"),
        json!("STRASSE"),
        json!("ſ ß ẞ İ ı"),
        json!("öl und süß"),
        json!("ab acb aab"),
        json!("b"),
        json!("Liebes Lieblingsbuch"),
        json!("1804"),
        json!("prefix\nfoo\na\nb"),
        json!(["a", "b", "Liebling"]),
        json!("foobar"),
        json!("aéb 18🎉8"),
        json!(""),
        json!([false, null]),
        json!("https://example/gnd"),
        json!("\\d abc abd"),
        json!("Wien"),
        json!("Almanach"),
    ];
    let indexed = Collection::build(&rows, Settings::default()).unwrap();
    let scanned = scan(&rows);
    for pattern in [
        "/^Goethe$/",
        "/^180[0-9]/",
        "/buch$/",
        "/Goethe|Schiller/",
        "/Goethe|.*/",
        "/18[0-4][0-9]/",
        "/[äöü]/",
        "/[^x]+/",
        "/Straße/i",
        "/(?i)ß|İ|ſ/",
        "/a+b/",
        "/a*b/",
        "/a{2,4}b/",
        "/(foo)?bar/",
        "/Lieb(e|es|ling)/",
        "/18.8/",
        "/a.b/",
        "/a[ -~]b/",
        "/ab(c|d)/",
        "/(?i)goethe/",
        "/goethe/i",
        "/^foo/m",
        "/a.b/s",
        r"/https:\/\/.*gnd/",
        r"/\\d/",
        r"/\d+/",
        r"/\b/",
        r"/\A\z/",
    ] {
        let q = Query::parse(pattern).unwrap();
        let Term::FtsRegex {
            index: None,
            pattern: body,
            flags,
            ..
        } = &q.terms[0]
        else {
            panic!()
        };
        let regex = RegexBuilder::new(body)
            .case_insensitive(flags.case_insensitive)
            .multi_line(flags.multi_line)
            .dot_matches_new_line(flags.dot_matches_new_line)
            .build()
            .unwrap();
        let expected = rows
            .iter()
            .enumerate()
            .filter(|(_, r)| reference(&regex, r))
            .map(|(i, _)| i as u64)
            .collect::<Vec<_>>();
        assert_eq!(run(&indexed, &q).1, expected, "{pattern}");
        assert_eq!(run(&scanned, &q).1, expected, "{pattern}");
    }
    for (q, want) in [
        ("/Goethe/ && /Schiller/", vec![1]),
        ("/Goethe/ || /Wien/", vec![1, 18]),
        ("!( /Lied/ ) && /Almanach/", vec![19]),
        ("/Schiller/ && year >= 1800 SORT BY year", vec![0]),
    ] {
        assert_eq!(run(&indexed, &Query::parse(q).unwrap()).1, want);
    }
    for pattern in ["/Goethe|.*/", r"/\d+/", "/^.+$/"] {
        assert_eq!(
            indexed
                .explain(&Query::parse(pattern).unwrap())
                .unwrap()
                .terms[0]
                .route,
            AccessRoute::Scan(ScanReason::UnsupportedComparison)
        );
    }
}

#[test]
fn lowering_keeps_scalar_alternatives_and_only_guaranteed_skip_bytes() {
    let compile = |s| {
        CompiledRegex::new(s, RegexFlags::default())
            .unwrap()
            .condition
            .unwrap()
    };
    let RegexCondition::Any(parts) = compile("(?i)ſ") else {
        panic!()
    };
    assert!(
        parts
            .iter()
            .all(|p| matches!(p,RegexCondition::Literal{scalars,..} if scalars.len()==1))
    );
    let RegexCondition::Any(parts) = compile("ab(c|d)") else {
        panic!()
    };
    assert!(
        parts
            .iter()
            .all(|p| matches!(p,RegexCondition::Literal{grams,..} if grams.len()==3))
    );
    for (s, skip) in [("a[ -~]b", true), ("a.b", false)] {
        let RegexCondition::All(parts) = compile(s) else {
            panic!()
        };
        assert_eq!(
            parts
                .iter()
                .any(|p| matches!(p, RegexCondition::SkipGram(_))),
            skip
        );
    }
    // Case-insensitive words longer than 4 letters must still emit folded bigrams.
    let ci = CompiledRegex::new(
        "goethe|schiller",
        RegexFlags {
            case_insensitive: true,
            ..Default::default()
        },
    )
    .unwrap()
    .condition
    .unwrap();
    let RegexCondition::Any(branches) = ci else {
        panic!("expected Any for case-insensitive alternation");
    };
    assert_eq!(branches.len(), 2);
    for branch in branches {
        let RegexCondition::All(parts) = branch else {
            panic!("expected All for case-insensitive word");
        };
        assert!(
            parts.iter().any(|p| matches!(
                p,
                RegexCondition::Literal { grams, scalars } if !grams.is_empty() && scalars.is_empty()
            )),
            "missing folded bigrams in case-insensitive branch"
        );
    }
}

#[test]
fn parser_preserves_escapes_comments_and_compilation_bounds() {
    let q = Query::parse(
        r"// ignore
        /a\/b\d\\/ims",
    )
    .unwrap();
    assert!(
        matches!(&q.terms[0],Term::FtsRegex{pattern,flags,..} if pattern==r"a/b\d\\" && flags.case_insensitive && flags.multi_line && flags.dot_matches_new_line)
    );
    for q in ["/missing", "/abc/x", "//", "/a/ :i"] {
        assert!(Query::parse(q).is_err());
    }
    assert!(Query::parse(&format!("/{}/", "a".repeat(MAX_PATTERN_BYTES + 1))).is_err());
    let nested = format!("{}a{}", "(".repeat(150), ")".repeat(150));
    for s in ["", "[", &nested, "a{900000000}"] {
        assert!(CompiledRegex::new(s, RegexFlags::default()).is_err());
    }
}
