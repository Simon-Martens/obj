use super::*;

#[test]
fn page_bounds_handles_empty_overflow_and_edges() {
    assert_eq!(page_bounds(0, 0, None), PageBounds { start: 0, count: 0 });
    assert_eq!(
        page_bounds(10, 0, Some(0)),
        PageBounds { start: 0, count: 0 }
    );
    assert_eq!(
        page_bounds(10, 15, Some(5)),
        PageBounds {
            start: 10,
            count: 0
        }
    );
    assert_eq!(
        page_bounds(10, 3, Some(4)),
        PageBounds { start: 3, count: 4 }
    );
    assert_eq!(
        page_bounds(10, 8, Some(u64::MAX)),
        PageBounds { start: 8, count: 2 }
    );
    assert_eq!(page_bounds(10, 2, None), PageBounds { start: 2, count: 8 });
}

#[test]
fn topk_heap_and_select_page_match_across_threshold() {
    let input: Vec<usize> = (0..(TOPK_HEAP_MAX + 500))
        .map(|i| (i * 2654435761) % 100_003)
        .collect();
    let mut oracle = input.clone();
    oracle.sort_unstable();

    for (start, count) in [
        (0, 0),
        (0, 1),
        (5, 10),
        (TOPK_HEAP_MAX - 2, 2),
        (TOPK_HEAP_MAX - 1, 5),
        (TOPK_HEAP_MAX + 10, 25),
    ] {
        let bounds = page_bounds(input.len() as u64, start as u64, Some(count as u64));
        let expected = &oracle[bounds.start..bounds.end()];

        let mut heap = TopKHeap::with_total_hint(bounds, Some(input.len()));
        for &v in &input {
            heap.push(v);
        }
        assert_eq!(heap.finish(), expected);

        let mut copy = input.clone();
        assert_eq!(select_page_by(&mut copy, bounds, Ord::cmp), expected);
    }
}

#[test]
fn select_top_try_matches_sorted_prefix_and_propagates_errors() {
    let cancel = CancelToken::none();
    let values = [9usize, 2, 7, 1, 5, 3, 8, 4, 6, 0];
    let top = select_top_try(&cancel, values.into_iter().map(Ok), 4, |a, b| Ok(a.cmp(b))).unwrap();
    assert_eq!(top, vec![0, 1, 2, 3]);

    let err = select_top_try(
        &cancel,
        [Ok(3usize), Ok(1), Err(Error::Cancelled)].into_iter(),
        2,
        |a, b| Ok(a.cmp(b)),
    );
    assert!(matches!(err, Err(Error::Cancelled)));

    let cmp_err = select_top_try(&cancel, [3usize, 1, 2].into_iter().map(Ok), 2, |_, _| {
        Err(Error::Cancelled)
    });
    assert!(matches!(cmp_err, Err(Error::Cancelled)));
}
