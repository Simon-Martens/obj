use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use clap::Parser;

use super::*;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let id = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("obj_cli_cfg_{tag}_{}_{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn auto_discovers_obj_json_and_respects_no_config_and_overrides() {
    let tmp = TempDir::new("autodiscover");
    fs::create_dir_all(tmp.0.join("data/docs")).unwrap();
    fs::write(
        tmp.0.join("obj.json"),
        r#"{
            "cache": ".obj-cache",
            "build": { "workers": 2, "segment_records": 128, "use_mmap": true },
            "collections": {
                "docs": {
                    "path": "data/docs",
                    "fields": ["year"],
                    "columns": ["year", "title"]
                }
            }
        }"#,
    )
    .unwrap();

    let args = Arguments::try_parse_from([
        "obj",
        "-p",
        tmp.0.to_str().unwrap(),
        "--no-mmap",
        "year >= 1800",
    ])
    .unwrap();
    let ws = WorkspaceConfig::resolve(&args, &tmp.0).unwrap();
    assert_eq!(ws.config_file, Some(tmp.0.join("obj.json")));
    assert_eq!(ws.cache_dir, Some(tmp.0.join(".obj-cache")));
    assert!(!ws.cache_options.use_mmap);
    assert_eq!(ws.build_options.segment_records, Some(128));
    assert_eq!(ws.collections.len(), 1);
    assert_eq!(ws.collections[0].name, "docs");

    let bypassed = Arguments::try_parse_from([
        "obj",
        "-p",
        tmp.0.to_str().unwrap(),
        "--no-config",
        "--no-cache",
        "year >= 1800",
    ])
    .unwrap();
    let ws_raw = WorkspaceConfig::resolve(&bypassed, &tmp.0).unwrap();
    assert!(ws_raw.config_file.is_none());
    assert!(ws_raw.cache_dir.is_none());
}

#[test]
fn example_obj_json_files_all_parse_and_validate() {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    for rel in [
        "examples/project/obj.json",
        "examples/musenalm/obj.json",
        "examples/leipzig-multilingual/obj.json",
    ] {
        let cfg_path = repo_root.join(rel);
        assert!(cfg_path.is_file(), "missing {}", cfg_path.display());
        let args =
            Arguments::try_parse_from(["obj", "-c", cfg_path.to_str().unwrap(), "--tui"]).unwrap();
        let ws =
            WorkspaceConfig::resolve(&args, &repo_root).unwrap_or_else(|e| panic!("{rel}: {e}"));
        assert!(!ws.collections.is_empty(), "{rel}");
        for col in &ws.collections {
            assert!(col.make_loader().is_ok(), "{rel} / {}", col.name);
        }
    }
}

#[test]
fn cli_numeric_and_strength_defaults_use_und_and_preserve_configured_locale() {
    let args = Arguments::try_parse_from([
        "obj",
        "--numeric-sort",
        "--collation-strength",
        "primary",
        "--tui",
    ])
    .unwrap();
    let unconfigured = default_collation(&args, None).unwrap().unwrap();
    assert_eq!(unconfigured.locale, "und");
    let spec = default_collation(&args, Some("sv-SE")).unwrap().unwrap();
    assert_eq!(spec.locale, "sv-SE");
    assert!(spec.numeric);
    let cmp = obj_core::CompiledCollation::compile(&spec).unwrap();
    assert!(cmp.compare("Café 2", "cafe 10").is_lt());
    assert!(cmp.compare("Café 2", "cafe 2").is_eq());
    assert!(cmp.compare("Zürich", "Ähren").is_lt());

    let no_flags = Arguments::try_parse_from(["obj", "--tui"]).unwrap();
    let parsed_spec = default_collation(&no_flags, Some("de-DE:primary:numeric"))
        .unwrap()
        .unwrap();
    assert_eq!(parsed_spec.locale, "de-DE");
    assert!(parsed_spec.numeric);
    assert_eq!(parsed_spec.strength, obj_core::CollationStrength::Primary);

    let args = Arguments::try_parse_from([
        "obj",
        "--locale",
        "de-u-ks-level1",
        "--collation-strength",
        "tertiary",
        "--tui",
    ])
    .unwrap();
    let spec = default_collation(&args, Some("sv-SE")).unwrap().unwrap();
    assert_eq!(spec.locale, "de");
    let cmp = obj_core::CompiledCollation::compile(&spec).unwrap();
    assert!(cmp.compare("cafe", "Café").is_lt());
}

#[test]
fn malformed_file_policy_defaults_on_and_flags_override_build_config() {
    let args = Arguments::try_parse_from(["obj"]).unwrap();
    assert!(
        resolve_build_options(&BuildConfigFile::default(), &args)
            .unwrap()
            .index_failed_as_raw_text
    );
    let cfg: BuildConfigFile = serde_json::from_str(r#"{"fallback_raw_text":false}"#).unwrap();
    assert!(
        !resolve_build_options(&cfg, &args)
            .unwrap()
            .index_failed_as_raw_text
    );
    let on = Arguments::try_parse_from(["obj", "--fallback-raw-text"]).unwrap();
    assert!(
        resolve_build_options(&cfg, &on)
            .unwrap()
            .index_failed_as_raw_text
    );
    let off = Arguments::try_parse_from(["obj", "--no-fallback-raw-text"]).unwrap();
    assert!(
        !resolve_build_options(&BuildConfigFile::default(), &off)
            .unwrap()
            .index_failed_as_raw_text
    );
    assert!(
        Arguments::try_parse_from(["obj", "--no-fallback-raw-text", "--fallback-raw-text"])
            .is_err()
    );
}

#[test]
fn config_rejects_conflicting_types_and_ignores_absent_relation_names() {
    let tmp = TempDir::new("relation-rules");
    let args = Arguments::try_parse_from(["obj", "--fields"]).unwrap();
    let config = tmp.0.join("obj.json");
    for target in ["null", r#""""#] {
        fs::write(
            &config,
            format!(
                r#"{{"collections":{{"docs":{{"path":".","relations":{{"ref":{target}}}}}}}}}"#
            ),
        )
        .unwrap();
        let config = WorkspaceConfig::resolve(&args, &tmp.0).unwrap();
        assert!(config.collections[0].relations.is_empty());
    }
    fs::write(
        config,
        concat!(
            r#"{"collections":{"docs":{"path":".","#,
            r#""field_types":{"ref":"id"},"relations":{"ref":"places"}}}}"#,
        ),
    )
    .unwrap();
    let error = WorkspaceConfig::resolve(&args, &tmp.0).err().unwrap();
    assert!(error.contains("ref"));
    assert!(error.contains("relation"));
}

#[test]
fn musenalm_configures_six_tagged_collections_with_relations() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/musenalm");
    let args = Arguments::try_parse_from(["obj", "--tui"]).unwrap();
    let cfg = WorkspaceConfig::resolve(&args, &root).unwrap();
    assert_eq!(cfg.collections.len(), 6);
    assert!(cfg.collections.iter().all(|c| c.name != "items"));
    for col in &cfg.collections {
        assert_eq!(col.record_id_mode, obj_loader_json::RecordIdMode::Filename);
        col.make_loader().unwrap();
    }
    let entries = cfg
        .collections
        .iter()
        .find(|c| c.name == "entries")
        .unwrap();
    assert_eq!(entries.tags, ["entry"]);
    assert_eq!(entries.sub_records.len(), 1);
    assert_eq!(entries.sub_records[0].field, "items");
    assert_eq!(entries.sub_records[0].tags, ["item"]);
    assert_eq!(entries.relations.len(), 2);
    let contents = cfg
        .collections
        .iter()
        .find(|c| c.name == "contents")
        .unwrap();
    assert_eq!(contents.relations.len(), 2);
    let series = cfg.collections.iter().find(|c| c.name == "series").unwrap();
    assert_eq!(series.relations.len(), 2);
}

#[test]
fn obj_json_parses_url_email_file_and_directory_field_types() {
    let tmp = TempDir::new("typed-strings");
    fs::create_dir_all(tmp.0.join("data")).unwrap();
    fs::write(
        tmp.0.join("obj.json"),
        r#"{
            "collections": {
                "docs": {
                    "path": "data",
                    "field_types": {
                        "homepage": "url",
                        "contact": "email",
                        "attachment": "file",
                        "folder": "directory"
                    }
                }
            }
        }"#,
    )
    .unwrap();
    let args = Arguments::try_parse_from(["obj", "-p", tmp.0.to_str().unwrap(), "--tui"]).unwrap();
    let ws = WorkspaceConfig::resolve(&args, &tmp.0).unwrap();
    let types = &ws.collections[0].field_types;
    assert_eq!(
        types.get(&"homepage".parse().unwrap()),
        Some(&obj_core::FieldType::Url)
    );
    assert_eq!(
        types.get(&"contact".parse().unwrap()),
        Some(&obj_core::FieldType::Email)
    );
    assert_eq!(
        types.get(&"attachment".parse().unwrap()),
        Some(&obj_core::FieldType::File)
    );
    assert_eq!(
        types.get(&"folder".parse().unwrap()),
        Some(&obj_core::FieldType::Directory)
    );
    assert!(ws.collections[0].make_loader().is_ok());
}

#[test]
fn validation_schemas_resolve_relative_to_obj_json() {
    let tmp = TempDir::new("schema");
    fs::create_dir_all(tmp.0.join("data")).unwrap();
    fs::write(tmp.0.join("schema.json"), r#"{"type":"integer"}"#).unwrap();
    let config = tmp.0.join("obj.json");
    let args =
        Arguments::try_parse_from(["obj", "-p", tmp.0.to_str().unwrap(), "year > 0"]).unwrap();
    let resolve = |settings| {
        let collection = format!(r#"{{"path":"data",{settings}}}"#);
        fs::write(
            &config,
            format!(r#"{{"collections":{{"books":{collection}}}}}"#),
        )
        .unwrap();
        WorkspaceConfig::resolve(&args, &tmp.0)
    };
    for setting in [
        r#""schema_file":"schema.json""#,
        r#""schema":{"type":"integer"}"#,
    ] {
        assert!(resolve(setting).unwrap().collections[0].schema.is_some());
    }
    assert!(resolve(r#""schema_file":"schema.json","schema":{}"#).is_err());
    assert!(resolve(r#""schema":{"type":"integer","items":{}}"#).is_err());
}
