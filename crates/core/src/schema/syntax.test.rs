use super::*;

#[test]
fn url_authority_and_scheme_rules() {
    for s in [
        "https://[::1]:65535/p%20x",
        "urn:a:b",
        "mailto:a@b.de",
        "FTP://a.b.",
    ] {
        assert_eq!(validate_url(s), Ok(()), "{s}");
    }
    for s in [
        "",
        "http:x",
        "http://",
        "ftp://[bad]",
        "x:%",
        "x:%zz",
        "x://a:65536",
        "x://.a",
        "x://a..b",
        "0a:x",
        "https://a\nb",
    ] {
        assert!(validate_url(s).is_err(), "{s}");
    }
}

#[test]
fn email_requires_local_and_domain_syntax() {
    assert_eq!(validate_email("x+y.a@example.co.uk"), Ok(()));
    for s in [
        "a..b@x.de",
        ".a@x.de",
        "a@localhost",
        "a@x.123",
        "a@a-.de",
        "a@@b.de",
    ] {
        assert!(validate_email(s).is_err(), "{s}");
    }
}

#[test]
fn file_and_directory_checks_share_metadata() {
    let mut fs = FsStatCache::new(Some(PathBuf::from(env!("CARGO_MANIFEST_DIR"))));
    assert!(validate_path_syntax(".", false).is_err());
    assert!(validate_path_syntax(" ", true).is_err());
    assert!(validate_path_syntax("a\0b", false).is_err());
    assert!(validate_path_syntax("a/", true).is_ok());
    assert!(fs.check("Cargo.toml", false).is_none());
    assert!(matches!(
        fs.check("Cargo.toml", true),
        Some(ViolationKind::PathWrongKind { .. })
    ));
    assert!(fs.check("src", true).is_none());
    assert_eq!(
        fs.check("missing-schema-fixture", false),
        Some(ViolationKind::PathNotFound)
    );
    assert_eq!(fs.stats_performed, 3);
}

#[test]
fn syntax_limits_and_repeated_metadata_probes() {
    assert!(validate_url(&format!("urn:{}", "a".repeat(4093))).is_err());
    assert!(validate_url("https://example.org:443/p?q=1#fragment").is_ok());
    assert!(validate_email(&format!("{}@example.org", "x".repeat(65))).is_err());
    assert!(validate_email(&format!("x@{}.org", "x".repeat(250))).is_err());
    assert!(validate_path_syntax("a\nb", true).is_err());
    assert!(validate_path_syntax("..", false).is_err());
    let mut fs = FsStatCache::new(Some(PathBuf::from(env!("CARGO_MANIFEST_DIR"))));
    for _ in 0..100 {
        assert_eq!(fs.check("src", true), None);
    }
    assert_eq!(fs.stats_performed, 1);
    assert!(matches!(
        fs.check("src", false),
        Some(ViolationKind::PathWrongKind { .. })
    ));
    assert_eq!(fs.stats_performed, 1);
}
