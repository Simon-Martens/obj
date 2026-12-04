use super::*;

#[test]
fn record_and_file_rollback_restore_directory_and_postings() {
    let mut builder = TagIndexBuilder::default();
    assert!(builder.finish().is_none());
    let mut ids = Vec::new();
    builder
        .add_record(0, &["rare", "items", "rare"], &mut ids)
        .unwrap();
    assert_eq!(ids, [0, 1]);
    let checkpoint = builder.checkpoint();
    builder
        .add_record(1, &["items", "private"], &mut ids)
        .unwrap();
    builder.rollback(checkpoint);
    builder.add_record(1, &["items"], &mut ids).unwrap();
    let index = builder.finish().unwrap();
    assert!(index.slots("private").is_none());
    assert_eq!(index.slots("rare").unwrap().len(), 1);
    assert_eq!(index.any_tagged().len(), 2);
    assert_eq!(
        index
            .all_matching(|tag| tag == "items")
            .iter()
            .collect::<Vec<_>>(),
        [1]
    );
    assert_eq!(
        index
            .matching(|tag| tag == "rare")
            .iter()
            .collect::<Vec<_>>(),
        [0]
    );
}

#[test]
fn overflowing_last_name_in_a_record_rolls_back_first_name() {
    let mut builder = TagIndexBuilder::default();
    // Construct the boundary directly so the test avoids billions of name comparisons.
    for n in 0..crate::TAGS_PER_SEGMENT_MAX - 1 {
        builder.directory.names.push(format!("tag{n}").into());
        builder.postings.push(vec![0]);
    }
    let mut ids = Vec::new();
    assert!(matches!(
        builder.add_record(1, &["tag0", "last", "overflow"], &mut ids),
        Err(Error::TooManyTags)
    ));
    assert!(ids.is_empty());
    assert_eq!(builder.postings[0], [0]);
    assert!(builder.directory.lookup("last").is_none());
    for name in ["", "a\nb", &"x".repeat(crate::TAG_BYTES_MAX + 1)] {
        assert!(matches!(
            crate::validate_tags(&[name]),
            Err(Error::InvalidTag(_))
        ));
    }
    assert!(matches!(
        crate::validate_tags(&["x"; crate::TAGS_PER_RECORD_MAX + 1]),
        Err(Error::TooManyTags)
    ));
}

#[test]
fn sliced_directory_rebases_membership_and_drops_unused_names() {
    let settings = crate::Settings::default();
    let mut builder = crate::storage::SegmentBuilder::new(&settings);
    let mut source = builder.start();
    let mut seen = Default::default();
    for tags in [&["dropped"][..], &["items", "rare"], &["items"]] {
        builder
            .add_file_record(&mut source, &true, &mut seen, tags, &mut Vec::new())
            .unwrap();
    }
    let source = builder.finish(source, false);
    let (tags, remaps) =
        TagIndex::repack_slices(&[(&source, &(2..3), 0), (&source, &(1..2), 1)]).unwrap();
    let tags = tags.unwrap();
    assert_eq!(remaps, [vec![u32::MAX, 0, u32::MAX], vec![u32::MAX, 0, 1]]);
    assert_eq!(
        tags.slots("items").unwrap().iter().collect::<Vec<_>>(),
        [0, 1]
    );
    assert_eq!(tags.slots("rare").unwrap().iter().collect::<Vec<_>>(), [1]);
}
