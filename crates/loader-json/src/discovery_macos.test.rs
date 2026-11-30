//! Cross-platform binary ABI tests for `discovery_macos_parse`, portable `walk_metadata` tests,
//! and macOS live `getattrlistbulk(2)` exact parity tests.
use super::discovery_macos_parse::{
    ATTR_CMN_CRTIME, ATTR_CMN_ERROR, ATTR_CMN_MODTIME, ATTR_CMN_NAME, ATTR_CMN_OBJTYPE,
    ATTR_CMN_RETURNED_ATTRS, ATTR_FILE_DATALENGTH, ENOENT_MACOS, ParsedEntry, VDIR, VLNK, VREG,
    parse_bulk_buffer, parse_single_entry, timespec_to_system_time,
};
use super::walk_metadata;
use obj_core::Error;
use std::{
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, UNIX_EPOCH},
};

/// Private temporary directory removed on drop, even when an assertion fails.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "obj-discovery-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();
        assert!(dir.is_dir());
        assert!(!dir.as_os_str().is_empty());
        Self(dir)
    }

    fn write(&self, rel: &str, bytes: &[u8]) -> PathBuf {
        let path = self.0.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, bytes).unwrap();
        assert!(path.is_file());
        assert_eq!(fs::metadata(&path).unwrap().len(), bytes.len() as u64);
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Specification for synthesizing one packed `getattrlistbulk(2)` entry in native endianness.
#[derive(Default)]
struct SyntheticEntry<'a> {
    error_field: Option<u32>,
    name: Option<&'a [u8]>,
    obj_type: Option<u32>,
    crtime: Option<(i64, i64)>,
    modtime: Option<(i64, i64)>,
    data_len: Option<i64>,
}

/// Build the `commonattr` and `fileattr` bitmasks for a `SyntheticEntry`.
fn entry_bitmasks(spec: &SyntheticEntry<'_>) -> (u32, u32) {
    let mut common = ATTR_CMN_RETURNED_ATTRS;
    if spec.error_field.is_some() {
        common |= ATTR_CMN_ERROR;
    }
    if spec.name.is_some() {
        common |= ATTR_CMN_NAME;
    }
    if spec.obj_type.is_some() {
        common |= ATTR_CMN_OBJTYPE;
    }
    if spec.crtime.is_some() {
        common |= ATTR_CMN_CRTIME;
    }
    if spec.modtime.is_some() {
        common |= ATTR_CMN_MODTIME;
    }
    let file = if spec.data_len.is_some() {
        ATTR_FILE_DATALENGTH
    } else {
        0
    };
    assert_ne!(common & ATTR_CMN_RETURNED_ATTRS, 0);
    assert!(file == 0 || file == ATTR_FILE_DATALENGTH);
    (common, file)
}

/// Encode one entry using Apple's 4-byte-aligned `getattrlistbulk(2)` ABI layout.
fn encode_entry(spec: &SyntheticEntry<'_>) -> Vec<u8> {
    let (common, file) = entry_bitmasks(spec);
    let mut buf = Vec::with_capacity(96);
    for word in [0u32, common, 0, 0, file, 0] {
        buf.extend_from_slice(&word.to_ne_bytes());
    }
    assert_eq!(buf.len(), 24);
    if let Some(err) = spec.error_field {
        buf.extend_from_slice(&err.to_ne_bytes());
    }
    let name_ref_pos = spec.name.map(|_| {
        let pos = buf.len();
        buf.extend_from_slice(&[0u8; 8]);
        pos
    });
    if let Some(obj_type) = spec.obj_type {
        buf.extend_from_slice(&obj_type.to_ne_bytes());
    }
    for ts in [spec.crtime, spec.modtime].into_iter().flatten() {
        buf.extend_from_slice(&ts.0.to_ne_bytes());
        buf.extend_from_slice(&ts.1.to_ne_bytes());
    }
    if let Some(len) = spec.data_len {
        buf.extend_from_slice(&len.to_ne_bytes());
    }
    if let (Some(ref_pos), Some(name)) = (name_ref_pos, spec.name) {
        let offset = (buf.len() - ref_pos) as i32;
        let raw_len = (name.len() + 1) as u32;
        buf[ref_pos..ref_pos + 4].copy_from_slice(&offset.to_ne_bytes());
        buf[ref_pos + 4..ref_pos + 8].copy_from_slice(&raw_len.to_ne_bytes());
        buf.extend_from_slice(name);
        buf.push(0);
    }
    while !buf.len().is_multiple_of(4) {
        buf.push(0);
    }
    let total_len = buf.len() as u32;
    buf[0..4].copy_from_slice(&total_len.to_ne_bytes());
    assert!(buf.len() >= 24 && buf.len().is_multiple_of(4));
    buf
}

fn exts(list: &[&str]) -> Vec<OsString> {
    let out: Vec<OsString> = list.iter().map(OsString::from).collect();
    assert_eq!(out.len(), list.len());
    assert!(!out.is_empty());
    out
}

fn collect_bulk<'a>(buf: &'a [u8], count: usize) -> Vec<ParsedEntry<'a>> {
    let mut parsed = Vec::with_capacity(count);
    parse_bulk_buffer(buf, count, |entry| {
        parsed.push(entry);
        Ok(())
    })
    .unwrap();
    assert_eq!(parsed.len(), count);
    assert!(!buf.is_empty());
    parsed
}

fn error_entry(code: u32) -> ParsedEntry<'static> {
    assert_ne!(code, 0);
    assert!(code < 1024);
    ParsedEntry {
        entry_error: code,
        name: &[],
        obj_type: 0,
        created: None,
        modified: None,
        data_len: None,
    }
}

#[test]
fn parse_bulk_buffer_decodes_vreg_vdir_and_vlnk_entries() {
    let vreg = encode_entry(&SyntheticEntry {
        name: Some(b"record.json"),
        obj_type: Some(VREG),
        crtime: Some((1_700_000_000, 123_456_789)),
        modtime: Some((1_700_000_500, 987_654_321)),
        data_len: Some(4096),
        ..Default::default()
    });
    // Header (24) + name ref (8) + objtype (4) = 36 (4-byte aligned, NOT 8-byte aligned).
    // Two timespecs (32) + off_t (8) = 40 -> name data starts at byte 76 -> dataoffset = 52.
    assert_eq!(i32::from_ne_bytes(vreg[24..28].try_into().unwrap()), 52);

    let vdir = encode_entry(&SyntheticEntry {
        name: Some(b"nested"),
        obj_type: Some(VDIR),
        crtime: Some((1_690_000_000, 0)),
        modtime: Some((1_695_000_000, 500_000_000)),
        ..Default::default()
    });
    let vlnk = encode_entry(&SyntheticEntry {
        name: Some(b"alias.json"),
        obj_type: Some(VLNK),
        crtime: Some((1_680_000_000, 1)),
        modtime: Some((1_680_000_002, 2)),
        ..Default::default()
    });

    let packed: Vec<u8> = [vreg, vdir, vlnk].concat();
    let parsed = collect_bulk(&packed, 3);
    assert_eq!(
        parsed,
        vec![
            ParsedEntry {
                entry_error: 0,
                name: b"record.json",
                obj_type: VREG,
                created: Some(UNIX_EPOCH + Duration::new(1_700_000_000, 123_456_789)),
                modified: Some(UNIX_EPOCH + Duration::new(1_700_000_500, 987_654_321)),
                data_len: Some(4096),
            },
            ParsedEntry {
                entry_error: 0,
                name: b"nested",
                obj_type: VDIR,
                created: Some(UNIX_EPOCH + Duration::new(1_690_000_000, 0)),
                modified: Some(UNIX_EPOCH + Duration::new(1_695_000_000, 500_000_000)),
                data_len: None,
            },
            ParsedEntry {
                entry_error: 0,
                name: b"alias.json",
                obj_type: VLNK,
                created: Some(UNIX_EPOCH + Duration::new(1_680_000_000, 1)),
                modified: Some(UNIX_EPOCH + Duration::new(1_680_000_002, 2)),
                data_len: None,
            },
        ]
    );
}

#[test]
fn parse_bulk_buffer_handles_attr_cmn_error_nonzero_and_zero() {
    let enoent = encode_entry(&SyntheticEntry {
        error_field: Some(ENOENT_MACOS),
        ..Default::default()
    });
    let eacces = encode_entry(&SyntheticEntry {
        error_field: Some(13),
        name: Some(b"unreadable.json"),
        obj_type: Some(VREG),
        data_len: Some(10),
        ..Default::default()
    });
    let ok_zero_err = encode_entry(&SyntheticEntry {
        error_field: Some(0),
        name: Some(b"healthy.json"),
        obj_type: Some(VREG),
        crtime: Some((1_710_000_000, 42)),
        modtime: Some((1_710_000_100, 84)),
        data_len: Some(77),
    });

    let packed: Vec<u8> = [enoent, eacces, ok_zero_err].concat();
    let parsed = collect_bulk(&packed, 3);
    assert_eq!(parsed[0], error_entry(ENOENT_MACOS));
    assert_eq!(parsed[1], error_entry(13));
    assert_eq!(
        parsed[2],
        ParsedEntry {
            entry_error: 0,
            name: b"healthy.json",
            obj_type: VREG,
            created: Some(UNIX_EPOCH + Duration::new(1_710_000_000, 42)),
            modified: Some(UNIX_EPOCH + Duration::new(1_710_000_100, 84)),
            data_len: Some(77),
        }
    );
}

#[test]
fn timespec_to_system_time_handles_epoch_pre_epoch_and_invalid_nanos() {
    assert_eq!(
        timespec_to_system_time(1_700_000_123, 456_789_000),
        Some(UNIX_EPOCH + Duration::new(1_700_000_123, 456_789_000))
    );
    assert_eq!(timespec_to_system_time(0, 0), Some(UNIX_EPOCH));
    assert_eq!(
        timespec_to_system_time(-10, 0),
        Some(UNIX_EPOCH - Duration::from_secs(10))
    );
    assert_eq!(
        timespec_to_system_time(-1, 250_000_000),
        Some(UNIX_EPOCH - Duration::from_millis(750))
    );
    assert_eq!(
        timespec_to_system_time(-10, 400_000_000),
        Some(UNIX_EPOCH - Duration::new(9, 600_000_000))
    );
    assert_eq!(timespec_to_system_time(100, -1), None);
    assert_eq!(timespec_to_system_time(100, 1_000_000_000), None);
    assert_eq!(timespec_to_system_time(-1, -1), None);
    assert_eq!(timespec_to_system_time(0, i64::MAX), None);
}

#[test]
fn parse_rejects_malformed_and_truncated_buffers() {
    // 1. Entry shorter than the 24-byte header.
    assert!(matches!(
        parse_single_entry(&[0u8; 23]),
        Err(Error::Reader(_))
    ));

    // 2. Entry length exceeding the backing buffer length.
    let mut past_end = vec![0u8; 32];
    past_end[0..4].copy_from_slice(&128u32.to_ne_bytes());
    assert!(matches!(
        parse_bulk_buffer(&past_end, 1, |_| Ok(())),
        Err(Error::Reader(_))
    ));

    // 3. Entry length smaller than the 24-byte header.
    let mut too_small = vec![0u8; 32];
    too_small[0..4].copy_from_slice(&12u32.to_ne_bytes());
    assert!(matches!(
        parse_bulk_buffer(&too_small, 1, |_| Ok(())),
        Err(Error::Reader(_))
    ));

    // 4. Negative ATTR_CMN_NAME offset pointing before byte 0.
    let mut neg_offset = encode_entry(&SyntheticEntry {
        error_field: None,
        name: Some(b"a.json"),
        obj_type: None,
        crtime: None,
        modtime: None,
        data_len: None,
    });
    neg_offset[24..28].copy_from_slice(&(-100i32).to_ne_bytes());
    assert!(matches!(
        parse_single_entry(&neg_offset),
        Err(Error::Reader(_))
    ));

    // 5. Out-of-bounds ATTR_CMN_NAME slice pointing past entry end.
    let mut oob_name = encode_entry(&SyntheticEntry {
        error_field: None,
        name: Some(b"a.json"),
        obj_type: None,
        crtime: None,
        modtime: None,
        data_len: None,
    });
    oob_name[24..28].copy_from_slice(&500i32.to_ne_bytes());
    assert!(matches!(
        parse_single_entry(&oob_name),
        Err(Error::Reader(_))
    ));

    // 6. Header advertises ATTR_FILE_DATALENGTH, but payload bytes are truncated.
    let mut trunc_field = vec![0u8; 28];
    trunc_field[0..4].copy_from_slice(&28u32.to_ne_bytes());
    trunc_field[4..8].copy_from_slice(&ATTR_CMN_RETURNED_ATTRS.to_ne_bytes());
    trunc_field[16..20].copy_from_slice(&ATTR_FILE_DATALENGTH.to_ne_bytes());
    assert!(matches!(
        parse_single_entry(&trunc_field),
        Err(Error::Reader(_))
    ));
}

#[test]
fn parse_single_entry_handles_missing_optional_attributes() {
    let minimal = encode_entry(&SyntheticEntry {
        error_field: None,
        name: None,
        obj_type: None,
        crtime: None,
        modtime: None,
        data_len: None,
    });
    assert_eq!(
        parse_single_entry(&minimal).unwrap(),
        ParsedEntry {
            entry_error: 0,
            name: &[],
            obj_type: 0,
            created: None,
            modified: None,
            data_len: None,
        }
    );

    let negative_len = encode_entry(&SyntheticEntry {
        error_field: None,
        name: Some(b"weird.json"),
        obj_type: Some(VREG),
        crtime: None,
        modtime: None,
        data_len: Some(-5),
    });
    let parsed = parse_single_entry(&negative_len).unwrap();
    assert_eq!(parsed.name, b"weird.json");
    assert_eq!(parsed.data_len, None);
    assert_eq!(parsed.created, None);
    assert_eq!(parsed.modified, None);
}

fn assert_discovered_matches_fs(
    entries: &[obj_core::ingestion::DiscoveredFile],
    expected: &[&Path],
) {
    let mut paths: Vec<&Path> = entries.iter().map(|e| e.path.as_path()).collect();
    paths.sort();
    let mut exp = expected.to_vec();
    exp.sort();
    assert_eq!(paths, exp);
    for entry in entries {
        let meta = fs::metadata(&entry.path).unwrap();
        assert_eq!(entry.version.len, meta.len());
        assert_eq!(entry.version.modified, meta.modified().unwrap());
        assert_eq!(entry.version.created, meta.created().ok());
    }
}

#[test]
fn portable_walk_metadata_respects_recursion_extensions_and_skips_symlinks() {
    let dir = TempDir::new("portable");
    let root_json = dir.write("root.json", br#"{"ok":true}"#);
    let root_rec = dir.write("root.record", br#"{"rec":123456}"#);
    let _ignore_txt = dir.write("ignore.txt", b"not json");
    let child_json = dir.write("sub/child.json", b"");
    let deep_rec = dir.write("sub/deep/leaf.record", b"[1,2,3]");
    let _deep_log = dir.write("sub/deep/skip.log", b"log");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&root_json, dir.0.join("link_file.json")).unwrap();
        std::os::unix::fs::symlink(&dir.0, dir.0.join("sub/cycle_dir")).unwrap();
    }

    let wanted = exts(&["json", "record"]);
    let flat = walk_metadata(dir.0.clone(), &wanted, false).unwrap();
    assert_eq!(flat.len(), 2);
    assert_discovered_matches_fs(&flat, &[root_json.as_path(), root_rec.as_path()]);

    let deep = walk_metadata(dir.0.clone(), &wanted, true).unwrap();
    assert_eq!(deep.len(), 4);
    assert_discovered_matches_fs(
        &deep,
        &[
            root_json.as_path(),
            root_rec.as_path(),
            child_json.as_path(),
            deep_rec.as_path(),
        ],
    );
}

#[test]
fn portable_walk_metadata_parallel_stat_above_threshold() {
    let dir = TempDir::new("parallel");
    let count = 300usize;
    for i in 0..count {
        dir.write(&format!("f{i:04}.json"), format!("{i}").as_bytes());
    }
    let found = walk_metadata(dir.0.clone(), &exts(&["json"]), false).unwrap();
    assert_eq!(found.len(), count);
    for entry in &found {
        let meta = fs::metadata(&entry.path).unwrap();
        assert_eq!(entry.version.len, meta.len());
        assert_eq!(entry.version.modified, meta.modified().unwrap());
    }
}

#[cfg(target_os = "macos")]
fn build_macos_parity_fixture(dir: &TempDir) {
    dir.write("flat_a.json", br#"{"kind":"flat"}"#);
    dir.write("flat_empty.json", b"");
    dir.write("flat_b.record", br#"{"kind":"record"}"#);
    dir.write("flat_ignore.txt", b"ignored");
    dir.write("sub/nested.json", br#"{"nested":1}"#);
    dir.write("sub/empty.record", b"");
    dir.write("sub/deep/leaf.json", br#"{"leaf":true}"#);
    dir.write("sub/deep/ignored.txt", b"ignored deep");
    std::os::unix::fs::symlink(dir.0.join("flat_a.json"), dir.0.join("sym_file.json")).unwrap();
    std::os::unix::fs::symlink(dir.0.join("sub"), dir.0.join("sym_dir")).unwrap();
    std::os::unix::fs::symlink(&dir.0, dir.0.join("sub/cycle_parent")).unwrap();

    // > 2,000 files in one directory forces multiple 128 KiB `getattrlistbulk(2)` buffer refills.
    let bulk_dir = dir.0.join("bulk");
    fs::create_dir(&bulk_dir).unwrap();
    for i in 0..2_100usize {
        let ext = if i.is_multiple_of(5) {
            "record"
        } else {
            "json"
        };
        let path = bulk_dir.join(format!("item_{i:04}.{ext}"));
        let payload = if i.is_multiple_of(10) {
            String::new()
        } else {
            format!(r#"{{"i":{i}}}"#)
        };
        fs::write(&path, payload.as_bytes()).unwrap();
    }
    assert!(bulk_dir.is_dir());
    assert!(dir.0.join("sub/cycle_parent").symlink_metadata().is_ok());
}

#[cfg(target_os = "macos")]
#[test]
fn macos_getattrlistbulk_matches_portable_walk_metadata() {
    let dir = TempDir::new("macos-parity");
    build_macos_parity_fixture(&dir);
    let wanted = exts(&["json", "record"]);

    for recursive in [false, true] {
        let mut macos =
            super::discovery_macos::walk_metadata(dir.0.clone(), &wanted, recursive).unwrap();
        let mut portable = walk_metadata(dir.0.clone(), &wanted, recursive).unwrap();
        macos.sort_by(|a, b| a.path.cmp(&b.path));
        portable.sort_by(|a, b| a.path.cmp(&b.path));
        let expected_count = if recursive { 2_106 } else { 3 };
        assert_eq!(macos.len(), expected_count);
        assert_eq!(macos, portable);
    }
}
