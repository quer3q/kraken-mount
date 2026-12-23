//! The soft pass: the background drain of access walks and cache sizes (DESIGN.md Flow).

use crate::cache;
use crate::launch;
use crate::scan::Source;
use crate::shutdown;
use crate::web::State;
use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// A title waiting for the soft drain: `Some(src)` gets its access walk and its cache size, `None` (a cache with no
/// known size, a game that ran from it) only the size. DESIGN.md Flow: the soft pass.
pub type Job = (String, Option<Source>);
static SOFT: std::sync::Mutex<Vec<Job>> = std::sync::Mutex::new(Vec::new());
/// One drain thread at a time; flipped under the SOFT lock.
static DRAINING: AtomicBool = AtomicBool::new(false);
/// Walks at once in a batch of the drain.
const SOFT_BATCH: usize = 4;

/// `cache::fix_access` now, or queued when `soft`: a fresh cache whose files an earlier run already walked.
/// ponytail: a game launched before its soft walk runs with the modes the last run left; files added while the
/// payload was off (FTP) may be unreadable for it until the walk after it exits.
pub fn access(src: &Source, soft: bool) {
    let mut q = SOFT.lock().unwrap();
    q.retain(|j| j.0 != src.title_id);
    if soft {
        return q.push((src.title_id.clone(), Some(src.clone())));
    }
    drop(q);
    cache::fix_access(src);
}

/// The next batch: up to `max` queued titles that do not run. A walk whose source left the library or moved is dropped.
fn soft_batch(q: &mut Vec<Job>, games: &[Source], running: &HashSet<String>, max: usize) -> Vec<Job> {
    let known: HashSet<(&Path, &str)> = games.iter().map(|s| (s.path.as_path(), s.title_id.as_str())).collect();
    q.retain(|(_, g)| g.as_ref().is_none_or(|g| known.contains(&(g.path.as_path(), g.title_id.as_str()))));
    let mut out = Vec::new();
    q.retain(|j| out.len() == max || running.contains(&j.0) || {
        out.push(j.clone());
        false
    });
    out
}

/// Before a drain: sizes of caches that are gone leave the total; a cache with no known size, and one a game runs
/// from (it writes into /app0), is queued for a size walk. Lists names only.
pub fn queue_sizes(state: &State) {
    let names: HashSet<String> = std::fs::read_dir(cache::CACHES).into_iter().flatten().flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    let running = state.running.lock().unwrap().clone();
    let mut sizes = state.cache_sizes.lock().unwrap();
    sizes.retain(|t, _| names.contains(t));
    for t in std::mem::take(&mut *launch::EXITED.lock().unwrap()) {
        sizes.remove(&t);
    }
    let mut q = SOFT.lock().unwrap();
    for t in names {
        if (running.contains(&t) || !sizes.contains_key(&t)) && !q.iter().any(|j| j.0 == t) {
            q.push((t, None));
        }
    }
}

/// The soft pass: a background thread walks the queue in batches of `SOFT_BATCH` parallel walks until it is empty.
/// `state.work` is held per batch only, so UI actions and the next pass wait one batch at most. Waits while a game
/// runs or a self-update is on its way, ends on a stop; a running homebrew's title stays queued for a later drain.
/// ponytail: a batch is not interrupted, so a game launched during it shares the disk until the batch ends.
pub fn drain(state: &std::sync::Arc<State>) {
    queue_sizes(state);
    if SOFT.lock().unwrap().is_empty() || DRAINING.swap(true, Ordering::SeqCst) {
        return;
    }
    let state = state.clone();
    std::thread::spawn(move || {
        let (mut n, mut ms) = (0usize, 0u128);
        loop {
            if shutdown::stopping() {
                DRAINING.store(false, Ordering::SeqCst);
                break;
            }
            // A self-update: the new copy's quit is refused while a batch holds `work`.
            if state.game_running() || state.scan_off.load(Ordering::SeqCst) || crate::update::holding() {
                *state.check.lock().unwrap() = None;
                std::thread::sleep(Duration::from_secs(2));
                continue;
            }
            let _work = state.work.lock().unwrap();
            if state.game_running() || state.scan_off.load(Ordering::SeqCst) || crate::update::holding() || shutdown::stopping() {
                continue;
            }
            let games: Vec<Source> = state.games.lock().unwrap().iter().filter(|g| g.status != "duplicate").map(|g| g.src.clone()).collect();
            let running = state.running.lock().unwrap().clone();
            let batch = {
                let mut q = SOFT.lock().unwrap();
                let batch = soft_batch(&mut q, &games, &running, SOFT_BATCH);
                if batch.is_empty() {
                    DRAINING.store(false, Ordering::SeqCst);
                    break;
                }
                *state.check.lock().unwrap() = Some((n, n + batch.len() + q.len()));
                batch
            };
            let at = Instant::now();
            let sizes: Vec<u64> = std::thread::scope(|sc| {
                let walks: Vec<_> = batch.iter().map(|(tid, src)| sc.spawn(move || {
                    if let Some(src) = src {
                        cache::fix_access(src);
                    }
                    cache::size(tid)
                })).collect();
                walks.into_iter().map(|w| w.join().unwrap_or(0)).collect()
            });
            for ((tid, _), size) in batch.iter().zip(sizes) {
                state.set_size(tid, size);
            }
            n += batch.len();
            ms += at.elapsed().as_millis();
        }
        *state.check.lock().unwrap() = None;
        if n > 0 {
            log!("soft pass: {n} titles in {ms} ms");
        }
    });
}

/// Whether a walk of `tid` is queued; drops a size-only job of it (the caller walks the size itself).
pub fn queued(tid: &str) -> bool {
    let mut q = SOFT.lock().unwrap();
    q.retain(|j| j.0 != tid || j.1.is_some());
    q.iter().any(|j| j.0 == tid)
}
