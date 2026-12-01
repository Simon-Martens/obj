use super::*;

#[test]
fn rejects_invalid_modifiers() {
    for spec in ["", "de:unknown", "de:secondary:primary"] {
        assert!(SortCollation::parse(spec).is_err());
    }
}

#[cfg(feature = "locale-sort")]
#[test]
fn locale_strength_and_numeric_preferences() {
    let c = |s| CompiledCollation::compile(&SortCollation::parse(s).unwrap()).unwrap();
    assert!(c("de-DE").compare("Ähren", "Zürich").is_lt());
    assert!(c("sv-SE").compare("Ähren", "Zürich").is_gt());
    for spec in ["de:primary", "de-u-ks-level1"] {
        assert_eq!(c(spec).compare("Café", "CAFE"), Ordering::Equal);
    }
    assert!(c("de:secondary").compare("CAFE", "Café").is_lt());
    assert!(c("de:secondary").compare("CAFE", "cafe").is_eq());
    assert!(c("de:tertiary").compare("cafe", "CAFE").is_lt());
    for spec in ["de:numeric", "de-u-kn-true"] {
        assert!(c(spec).compare("vol 2", "vol 10").is_lt());
    }
    assert!(c("de").compare("vol 2", "vol 10").is_gt());
    assert!(CompiledCollation::compile(&SortCollation::new("not_a_real_locale_!!!")).is_err());
}

#[cfg(not(feature = "locale-sort"))]
#[test]
fn planning_reports_disabled_feature() {
    let rows = [serde_json::json!({})];
    let col = crate::Collection::build(&rows, Default::default()).unwrap();
    let q = crate::Query::parse(r#"SORT BY title COLLATE "de""#).unwrap();
    assert!(matches!(
        col.explain(&q),
        Err(Error::InvalidPredicate(
            "locale-aware sorting requires the locale-sort feature"
        ))
    ));
}
