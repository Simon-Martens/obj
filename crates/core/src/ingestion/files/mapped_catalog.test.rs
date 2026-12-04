use super::super::{
    CacheOptions, FileCollection,
    persist_tests::{PersistJsonLoader, TestDir, base_settings, opts},
};
use super::*;

fn row_section() -> Vec<u8> {
    let ids = ["é", "猫"];
    let mut raw = 5u32.to_le_bytes().to_vec();
    for end in [2u32, 5] {
        raw.extend(end.to_le_bytes());
    }
    for id in ids {
        raw.extend(id.as_bytes());
    }
    for file in 0..2u32 {
        raw.extend(file.to_le_bytes());
        raw.extend(7u64.to_le_bytes());
        raw.extend(13u64.to_le_bytes());
    }
    raw
}

#[test]
fn mapped_rows_zero_copy_roundtrip_and_strict_validation() {
    let bytes: Arc<[u8]> = row_section().into();
    let rows = MappedRows::from_bytes(FlatBytes::Owned(bytes.clone()), 2, true, 2, None).unwrap();
    assert_eq!(rows.raw_section_bytes().as_ptr(), bytes.as_ptr());
    for (slot, id) in ["é", "猫"].into_iter().enumerate() {
        assert_eq!(rows.id(slot as u32), id);
        assert_eq!(
            rows.loc(slot as u32),
            Location {
                file: slot,
                start: 7,
                end: 13
            }
        );
    }
    for (offset, byte) in [(4, 9), (8, 4), (12, 255), (17, 2), (21, 14)] {
        let mut bad = row_section();
        bad[offset] = byte;
        assert!(matches!(
            MappedRows::from_bytes(FlatBytes::Owned(bad.into()), 2, true, 2, None),
            Err(Error::Storage(_))
        ));
    }
    for n in [0, 3, 7, 11, bytes.len() - 1] {
        assert!(
            MappedRows::from_bytes(FlatBytes::Owned(bytes[..n].into()), 2, true, 2, None).is_err()
        );
    }
}

#[tokio::test]
async fn mapped_catalog_monotonic_and_non_monotonic_order() {
    let data = TestDir::new("order-data");
    let cache = TestDir::new("order-cache");
    let first = data.write("a.json", br#"{"id":"a"}"#);
    let mut built = FileCollection::build(
        PersistJsonLoader::new(&data),
        base_settings(),
        opts(1, Some(64)),
    )
    .await
    .unwrap();
    for monotonic in [true, false] {
        if !monotonic {
            let second = data.write("0.json", br#"{"id":"b"}"#);
            built.update_file(second).await.unwrap();
        }
        built.save(&cache.0).unwrap();
        let col = FileCollection::open(
            PersistJsonLoader::new(&data),
            base_settings(),
            opts(1, Some(64)),
            &cache.0,
            CacheOptions::default(),
        )
        .unwrap();
        let catalog = col.catalog();
        let base = catalog.unchanged_base().unwrap();
        assert_eq!(base.is_monotonic(), monotonic);
        let order = built.catalog().order();
        if monotonic {
            assert!(base.order_files_len() == 0 && base.order_bases_len == 0);
        } else {
            for (k, &file) in order.files.iter().enumerate() {
                assert_eq!(base.order_file(k), file);
                assert_eq!(base.order_base(file), order.bases[file]);
            }
        }
        for physical in 0..catalog.physical_len() {
            assert_eq!(catalog.ordinal(physical), built.catalog().ordinal(physical));
        }
        assert_eq!(
            catalog.input_record_handles().collect::<Vec<_>>(),
            built.catalog().input_record_handles().collect::<Vec<_>>()
        );
        assert!(catalog.bases.get().is_none());
        assert!(col.file_entry(&first).is_some());
    }
}

#[tokio::test]
async fn mapped_catalog_binary_search_collisions_and_duplicates() {
    let data = TestDir::new("collision-data");
    let first = data.write(
        "x.jsonl",
        b"{\"id\":\"dup\"}\n{\"id\":\"other\"}\n{\"id\":\"dup\"}",
    );
    let other = data.write("y.json", br#"{"id":"third"}"#);
    let col = FileCollection::build(
        PersistJsonLoader::new(&data),
        base_settings(),
        opts(1, Some(64)),
    )
    .await
    .unwrap();
    let cache = TestDir::new("collision-cache");
    col.save(&cache.0).unwrap();
    let reopened = FileCollection::open(
        PersistJsonLoader::new(&data),
        base_settings(),
        opts(1, Some(64)),
        &cache.0,
        CacheOptions::default(),
    )
    .unwrap();
    let catalog = reopened.catalog();
    let original = catalog.unchanged_base().unwrap();
    let first_id = catalog.lookup_path(&first).unwrap();
    let other_id = catalog.lookup_path(&other).unwrap();
    let hash = fnv1a_64(original.raw_path_bytes(first_id));
    let mut raw = original.bytes.as_slice().to_vec();
    force_hash_bucket(&mut raw[original.path_index()], hash);
    force_hash_bucket(&mut raw[original.id_index()], fnv1a_64(b"dup"));
    let base = MappedCatalog::new(
        FlatBytes::Owned(raw.into()),
        original.base_norm.clone(),
        HashMap::new(),
    )
    .unwrap();
    let mut rows = Vec::new();
    base.lookup_id_rows("dup", &catalog.sources, col.catalog().len(), &mut rows);
    assert_eq!(rows, catalog.rows_for_id("dup"));
    assert_eq!(rows.len(), 2);
    assert!(!base.contains_id("missing", &catalog.sources));
    assert_eq!(
        base.lookup_path(&first, &catalog.tombstones),
        Some(first_id)
    );
    assert_eq!(base.lookup_path(&other, &catalog.tombstones), None);
    assert!(reopened.file_entry(Path::new("")).is_none());
    // Two generations of one disk path can coexist across a post-open replacement.
    let mut updated = reopened;
    updated.update_file(&first).await.unwrap();
    assert!(updated.catalog().tombstones.is_file_removed(first_id));
    assert_ne!(updated.file_entry(&first).unwrap().handle, first_id);
    assert_eq!(updated.file_entry(&other).unwrap().handle, other_id);
}

/// Model a hash collision while retaining distinct ID and path payloads.
fn force_hash_bucket(bytes: &mut [u8], hash: u64) {
    for (i, entry) in bytes
        .as_chunks_mut::<HASH_ENTRY_BYTES>()
        .0
        .iter_mut()
        .enumerate()
    {
        entry[..8].copy_from_slice(&hash.to_le_bytes());
        entry[8..].copy_from_slice(&(i as u32).to_le_bytes());
    }
}

#[test]
fn tagged_row_directory_rejects_bad_extents_offsets_and_ids() {
    let base = row_section();
    let load = |tail: &[u32]| {
        let mut bytes = base.clone();
        for word in tail {
            bytes.extend(word.to_le_bytes());
        }
        MappedRows::from_bytes(FlatBytes::Owned(bytes.into()), 2, true, 2, Some(2))
    };
    let rows = load(&[3, 0, 2, 3, 1, 0, 0]).unwrap();
    assert_eq!(rows.owned_tags(0).as_ref(), [1, 0]);
    assert_eq!(rows.owned_tags(1).as_ref(), [0]);
    for bad in [
        &[3, 0, 2, 3, 1, 0][..],
        &[3, 1, 2, 3, 1, 0, 0],
        &[3, 0, 4, 3, 1, 0, 0],
        &[3, 0, 2, 2, 1, 0, 0],
        &[3, 0, 2, 3, 1, 2, 0],
    ] {
        assert!(load(bad).is_err());
    }
}
