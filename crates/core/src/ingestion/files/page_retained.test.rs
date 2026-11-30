use super::*;

#[test]
fn page_entries_keep_only_the_arenas_they_reference() {
    let mut workers = [WorkerRetained::default(), WorkerRetained::default()];
    for (i, worker) in workers.iter_mut().enumerate() {
        worker.arena.extend_from_slice(b"firstsecond");
        worker.insert(2 * i, RetainedEntry::Arena(0..5));
        worker.insert(2 * i + 1, RetainedEntry::Arena(5..11));
    }
    let page = extract_page_retained(&[3, 4, 2], &mut workers);
    assert!(workers.iter().all(WorkerRetained::is_empty));
    assert_eq!(workers[0].arena.capacity(), 0);
    assert_eq!(workers[1].heap_bytes(), 11);
    assert_eq!(page[0].as_ref().unwrap().slice(&workers), b"second");
    assert!(page[1].is_none());
    assert_eq!(page[2].as_ref().unwrap().slice(&workers), b"first");
}
