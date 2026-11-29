
// Logical depths of nonterminal work, measured only in diagnostic executables.
static DEPTH: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<usize, usize>>> =
    std::sync::LazyLock::new(Default::default);
pub static CROSS: AtomicUsize = AtomicUsize::new(0);
pub static BATCHES: AtomicUsize = AtomicUsize::new(0);
pub static EMPTY: AtomicUsize = AtomicUsize::new(0);
pub static ELSEWHERE: AtomicUsize = AtomicUsize::new(0);
pub fn queue_publish(queue: usize) { *DEPTH.lock().unwrap().entry(queue).or_default() += 1; }
pub fn other_ready(queue: usize) -> bool {
    let depths = DEPTH.lock().unwrap();
    depths.iter().any(|(&id, &n)| id != queue && n > 0)
}
pub fn queue_claim(queue: usize, empty: bool, elsewhere: bool) {
    *DEPTH.lock().unwrap().get_mut(&queue).unwrap() -= 1;
    BATCHES.fetch_add(1, Relaxed);
    EMPTY.fetch_add(usize::from(empty), Relaxed);
    ELSEWHERE.fetch_add(usize::from(elsewhere), Relaxed);
}
