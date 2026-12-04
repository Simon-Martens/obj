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

#[test]
fn custom_text_finders_short_circuit_formatted_and_borrowed_spans() {
    /// A later extractor error makes an ignored break observable.
    struct Spans;
    impl crate::Record for Spans {
        fn read(&self, _: &mut crate::Visitor<'_>) -> Result<(), Error> {
            unreachable!()
        }
        fn read_fts(&self, name: &str, sink: &mut crate::FtsSink<'_>) -> Result<(), Error> {
            if name == "empty" {
                return Ok(());
            }
            if sink.emit("Straße")?.is_break() {
                return Ok(());
            }
            sink.buffer().push_str("derived");
            if sink.emit_buffer()?.is_break() {
                return Ok(());
            }
            Err(Error::Reader("exhausted".into()))
        }
    }
    let finders = [
        TextFinder::new("Straße", CaseSensitivity::Sensitive).unwrap(),
        TextFinder::new("STRASSE", CaseSensitivity::Insensitive).unwrap(),
        TextFinder::regex(std::sync::Arc::new(
            crate::query::regex::CompiledRegex::new("^der.ved$", Default::default()).unwrap(),
        )),
    ];
    let (mut fold, mut format) = (String::new(), String::new());
    for finder in &finders {
        assert!(scan_fts(&Spans, "spans", finder, &mut fold, &mut format).unwrap());
        assert!(!scan_fts(&Spans, "empty", finder, &mut fold, &mut format).unwrap());
    }
}
