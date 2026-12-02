use super::*;

#[test]
fn ascii_anchors_never_occur_in_non_ascii_folds() {
    for c in (128..=char::MAX as u32).filter_map(char::from_u32) {
        crate::query::text::fold_scalar(c, |f| {
            assert!(
                !f.is_ascii() || !ascii_anchor(f as u8),
                "{c:?} folds to {f:?}"
            )
        });
    }
}

#[test]
fn anchored_literals_match_full_folding() {
    for q in [
        "gross", "goethe", "gss", "gs", "gfi", "k", "ß", "gxyz", "e", "go",
    ] {
        let term = TextFinder::new(q, CaseSensitivity::Insensitive).unwrap();
        let mut needle = String::new();
        fold_into(q, &mut needle);
        for text in [
            "Groß",
            "Gß!",
            "Gaß",
            "Gﬁ",
            "goËthe",
            "🙂Goethe",
            "Go",
            "G",
            "gſ",
            "gK",
            "gﬃß",
            "ﬁ",
            "",
        ] {
            let mut reference = String::new();
            fold_into(text, &mut reference);
            assert_eq!(
                scan_str(&term, text, &mut String::new()),
                reference.contains(&needle),
                "{q} in {text}"
            );
        }
    }
}
