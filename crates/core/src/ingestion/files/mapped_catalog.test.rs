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
        built.clone().save(&cache.0).unwrap();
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
    let mut col = FileCollection::build(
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

#[test]
fn row_section_builder_untagged_lazy_tags_rollback_append_and_remap() {
    use super::super::row_section::RowSectionBuilder;
    let loc = |file, start, end| Location { file, start, end };

    // 1. Untagged fast path: seal matches strict from_bytes and emits no tag tail.
    let mut builder = RowSectionBuilder::default();
    builder.push("a", loc(0, 0, 10), &[]).unwrap();
    builder.push("é", loc(1, 10, 25), &[]).unwrap();
    let untagged = builder.seal(false).unwrap();
    assert!(!untagged.has_tags());
    assert_eq!(untagged.len(), 2);
    assert_eq!(untagged.get(0), ("a", loc(0, 0, 10)));
    assert_eq!(untagged.get(1), ("é", loc(1, 10, 25)));
    let verified = MappedRows::from_bytes(
        FlatBytes::Owned(untagged.raw_section_bytes().into()),
        2,
        true,
        2,
        None,
    )
    .unwrap();
    assert_eq!(verified.id(1), "é");
    assert_eq!(verified.loc(1), loc(1, 10, 25));

    // 2. Rollback across untagged -> tagged transition restores clean untagged state.
    builder.push("r0", loc(0, 0, 5), &[]).unwrap();
    let cp = builder.checkpoint();
    builder.push("r1", loc(0, 5, 10), &[0, 2]).unwrap();
    builder.push("r2", loc(0, 10, 15), &[]).unwrap();
    builder.rollback(cp);
    assert_eq!(builder.len(), 1);
    let after_rollback = builder.seal(false).unwrap();
    assert!(!after_rollback.has_tags());
    assert_eq!(after_rollback.get(0), ("r0", loc(0, 0, 5)));

    // 3. Lazy tag init when leading rows are untagged and later rows carry tags.
    builder.push("u0", loc(0, 0, 3), &[]).unwrap();
    builder.push("t1", loc(1, 3, 9), &[1, 0]).unwrap();
    builder.push("u2", loc(1, 9, 12), &[]).unwrap();
    let tagged = builder.seal(true).unwrap();
    assert!(tagged.has_tags());
    assert_eq!(tagged.owned_tags(0).as_ref(), &[] as &[u32]);
    assert_eq!(tagged.owned_tags(1).as_ref(), &[1, 0]);
    assert_eq!(tagged.owned_tags(2).as_ref(), &[] as &[u32]);
    let verified = MappedRows::from_bytes(
        FlatBytes::Owned(tagged.raw_section_bytes().into()),
        3,
        true,
        2,
        Some(2),
    )
    .unwrap();
    assert_eq!(verified.owned_tags(1).as_ref(), &[1, 0]);

    // 4. remap_files preserves backing zero-copy on identity, rewrites file IDs otherwise.
    let same = tagged.remap_files(|f| f).unwrap();
    assert_eq!(
        same.raw_section_bytes().as_ptr(),
        tagged.raw_section_bytes().as_ptr()
    );
    let shifted = tagged.remap_files(|f| f + 10).unwrap();
    assert_ne!(
        shifted.raw_section_bytes().as_ptr(),
        tagged.raw_section_bytes().as_ptr()
    );
    assert_eq!(shifted.loc(0), loc(10, 0, 3));
    assert_eq!(shifted.loc(1), loc(11, 3, 9));
    assert_eq!(shifted.owned_tags(1).as_ref(), &[1, 0]);

    // 5. append_from_mapped combines untagged + tagged slices with file remapping.
    builder
        .append_from_mapped(&untagged, 0..2, |f| f + 100)
        .unwrap();
    builder
        .append_from_mapped(&tagged, 1..3, |f| f + 200)
        .unwrap();
    let combined = builder.seal(true).unwrap();
    assert_eq!(combined.len(), 4);
    assert_eq!(combined.get(0), ("a", loc(100, 0, 10)));
    assert_eq!(combined.get(1), ("é", loc(101, 10, 25)));
    assert_eq!(combined.get(2), ("t1", loc(201, 3, 9)));
    assert_eq!(combined.get(3), ("u2", loc(201, 9, 12)));
    assert_eq!(combined.owned_tags(0).as_ref(), &[] as &[u32]);
    assert_eq!(combined.owned_tags(2).as_ref(), &[1, 0]);
    assert_eq!(combined.owned_tags(3).as_ref(), &[] as &[u32]);
    MappedRows::from_bytes(
        FlatBytes::Owned(combined.raw_section_bytes().into()),
        4,
        true,
        300,
        Some(2),
    )
    .unwrap();
}
