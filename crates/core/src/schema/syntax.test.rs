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

#[test]
fn url_email_and_path_edge_cases() {
    for valid_url in [
        "https://user:pass@example.org:8080/a/b?k=v#frag",
        "http://127.0.0.1:0/",
        "custom+scheme-1.0:opaque/value",
        "file:///tmp/example.json",
    ] {
        assert_eq!(validate_url(valid_url), Ok(()), "{valid_url}");
    }
    for invalid_url in [
        " https://example.org",
        "https://example.org ",
        "https://example.org/a b",
        "https://user@host:abc/",
        "https://-bad.example.org",
        "file://",
        "https://[::1]/bad\tpath",
    ] {
        assert!(validate_url(invalid_url).is_err(), "{invalid_url}");
    }
    for valid_email in [
        "a@b.co",
        "first.last+tag_1@sub-domain.example.org",
        &format!("{}@example.org", "a".repeat(64)),
    ] {
        assert_eq!(validate_email(valid_email), Ok(()), "{valid_email}");
    }
    for invalid_email in [
        "",
        "@example.org",
        "a@",
        "a.@example.org",
        "a b@example.org",
        "a@-example.org",
        "a@example.c",
        "a@ex_ample.org",
        "ü@example.org",
    ] {
        assert!(validate_email(invalid_email).is_err(), "{invalid_email}");
    }
    assert!(validate_path_syntax(".", true).is_ok());
    assert!(validate_path_syntax("..", true).is_ok());
    assert!(validate_path_syntax("dir/file.txt", false).is_ok());
    assert!(validate_path_syntax("dir/file.txt/", false).is_err());
    assert!(validate_path_syntax("", false).is_err());
    assert!(validate_path_syntax("a\rb", false).is_err());
}

#[test]
#[cfg(feature = "file-ingestion")]
fn workers_share_cached_paths_and_count_each_overflow_probe() {
    use std::sync::{Arc, Mutex};
    let mut fs = FsStatCache::default();
    for i in 0..FS_STAT_CACHE_MAX - 1 {
        fs.entries.insert(i.to_string().into(), FsStatus::NotFound);
    }
    let shared = Arc::new(Mutex::new(fs));
    let mut first = FsStatCache::worker(shared.clone());
    let mut second = FsStatCache::worker(shared.clone());
    for w in [&mut first, &mut second] {
        w.check("last-cacheable", false);
        w.check("overflow", false);
    }
    let guard = shared.lock().unwrap();
    assert_eq!(guard.entries.len(), FS_STAT_CACHE_MAX);
    assert_eq!(guard.stats_performed, 3);
    assert!(!first.entries.contains_key("overflow") && !second.entries.contains_key("overflow"));
}
