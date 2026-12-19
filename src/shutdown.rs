//! Console power-off/restart (#140, SMP sm_shellcore_flags.c + main.c teardown) and the UI's Stop:
//! our /system_ex/app/<TID> stacks, then the PS4 fake-install mounts (/user/app/<TID>), then our image
//! mounts, are released. Rest mode: mounts pause and what reads from an ejectable drive is released
//! (fake installs too, by their package's drive); after wake the scan remounts it.

use crate::web::State;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::ffi::c_char;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

extern "C" {
    fn sceKernelOpenEventFlag(ef: *mut isize, name: *const c_char) -> i32;
    fn sceKernelPollEventFlag(ef: isize, pattern: u64, mode: u32, result: *mut u64) -> i32;
}

/// Set by release_all: the scan loop starts no pass and stops a running one before its next title.
pub static STOPPING: AtomicBool = AtomicBool::new(false);

/// Rest mode, from the edge into SUSPEND_ON_GOING/MAIN_ON_STANDBY to RESUME_GRACE after WORKING.
static SLEEPING: AtomicBool = AtomicBool::new(false);

/// Stop, shutdown or rest mode: no scan pass, no new mount (register, image).
pub fn stopping() -> bool {
    STOPPING.load(Ordering::SeqCst) || sleeping()
}

pub fn sleeping() -> bool {
    SLEEPING.load(Ordering::SeqCst)
}

/// SceSystemStateMgrInfo state (low 16 bits) SYSTEM_STATE_MGR_STATE_SHUTDOWN_ON_GOING.
const SHUTDOWN_ON_GOING: u64 = 100;
const SUSPEND_ON_GOING: u64 = 300;
const MAIN_ON_STANDBY: u64 = 500;
const WORKING: u64 = 1000;
/// SMP GAME_SLEEP_EXIT_TIMEOUT_US, RUNTIME_RESUME_GRACE_US.
const SLEEP_EXIT_TIMEOUT: Duration = Duration::from_secs(5);
const RESUME_GRACE: Duration = Duration::from_secs(10);
const WAIT_OR: u32 = 2;

pub fn spawn(state: Arc<State>) {
    std::thread::spawn(move || watch(&state));
}

#[derive(Debug, PartialEq)]
enum Edge {
    Shutdown,
    Sleep,
    Resume,
}

/// SMP poll_shellcore_flag: what the change of state `prev` -> `cur` (low 16 bits) means.
fn edge(prev: u64, cur: u64, sleeping: bool) -> Option<Edge> {
    match cur {
        _ if cur == prev => None,
        SHUTDOWN_ON_GOING => Some(Edge::Shutdown),
        SUSPEND_ON_GOING | MAIN_ON_STANDBY => Some(Edge::Sleep),
        WORKING if sleeping => Some(Edge::Resume),
        _ => None,
    }
}

/// Polls SceSystemStateMgrInfo every 100 ms and acts on the edge into a state. The process stays
/// at shutdown: the launch watcher still unmounts a game's sandbox mounts at its exit.
fn watch(state: &State) {
    let mut ef: isize = 0;
    let rc = unsafe { sceKernelOpenEventFlag(&mut ef, b"SceSystemStateMgrInfo\0".as_ptr() as *const c_char) };
    if rc < 0 {
        return log!("shutdown: open event flag SceSystemStateMgrInfo: rc={rc:#x}; no shutdown handling");
    }
    let (mut prev, mut failed, mut resume_at) = (0, false, None::<Instant>);
    loop {
        std::thread::sleep(Duration::from_millis(100));
        if resume_at.is_some_and(|t| t.elapsed() >= RESUME_GRACE) {
            resume_at = None;
            SLEEPING.store(false, Ordering::SeqCst);
            crate::launch::log_rest_mode(false);
            log!("rest mode: left; the next scan pass mounts again");
            state.wake();
        }
        let mut pattern = 0u64;
        let rc = unsafe { sceKernelPollEventFlag(ef, u64::MAX, WAIT_OR, &mut pattern) };
        if rc < 0 {
            // ponytail: logged once; a poll that keeps failing means no shutdown handling.
            if !std::mem::replace(&mut failed, true) {
                log!("shutdown: poll SceSystemStateMgrInfo: rc={rc:#x}");
            }
            continue;
        }
        let cur = pattern & 0xFFFF;
        match edge(prev, cur, sleeping()) {
            Some(Edge::Shutdown) => {
                log!("shutdown: console shutting down (SceSystemStateMgrInfo={pattern:#x}); releasing mounts");
                release_all(state);
                return;
            }
            // Asleep again within the grace: already released, nothing remounted since.
            Some(Edge::Sleep) if sleeping() => resume_at = None,
            Some(Edge::Sleep) => {
                log!("rest mode: entering (SceSystemStateMgrInfo={pattern:#x})");
                sleep(state);
            }
            Some(Edge::Resume) => resume_at = Some(Instant::now()),
            None => {}
        }
        prev = cur;
    }
}

/// SMP request_runtime_sleep_mode: no new mount, USB-backed games killed (launch::prepare_sleep),
/// the Files job cancelled, then our stacks and image mounts on an ejectable drive released.
fn sleep(state: &State) {
    SLEEPING.store(true, Ordering::SeqCst);
    crate::launch::log_rest_mode(true);
    let left = crate::launch::prepare_sleep(SLEEP_EXIT_TIMEOUT);
    if !left.is_empty() {
        log!("rest mode: still on a drive after {} s: {}", SLEEP_EXIT_TIMEOUT.as_secs(), left.join(", "));
    }
    if crate::files::cancel() {
        // The job sees the flag between chunks; wait for it to close its files before the unmounts.
        let end = Instant::now() + SLEEP_EXIT_TIMEOUT;
        while crate::files::active() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(100));
        }
        if crate::files::active() {
            log!("rest mode: the Files job is still running after {} s", SLEEP_EXIT_TIMEOUT.as_secs());
        }
    }
    release(state, true);
}

/// Stops the scan loop, then unmounts every /system_ex/app/<TID> that is ours by main's `ours`
/// (never a foreign top, never MNT_FORCE, running titles skipped), then the unused image mounts.
pub fn release_all(state: &State) {
    STOPPING.store(true, Ordering::SeqCst);
    release(state, false);
}

/// release_all's work; `usb_only` (rest mode): only what is on an ejectable drive.
fn release(state: &State, usb_only: bool) {
    let what = if usb_only { "rest mode" } else { "shutdown" };
    // A Files job on an NTFS volume stops first (bounded), so no writer meets the released volume.
    if crate::files::uses("ntfs://") && crate::files::cancel() {
        let end = Instant::now() + SLEEP_EXIT_TIMEOUT;
        while crate::files::active() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(100));
        }
        if crate::files::active() {
            log!("{what}: the Files job on an NTFS drive is still running after {} s", SLEEP_EXIT_TIMEOUT.as_secs());
        }
    }
    // NTFS USB volumes: synced and unmounted (shutdown and rest mode alike; rescan waits for the wake).
    crate::netfs::ntfs::release_all();
    let t0 = Instant::now();
    let _work = loop {
        match state.work.try_lock() {
            Ok(g) => break Some(g),
            Err(_) if t0.elapsed() >= Duration::from_secs(3) => {
                // Rest mode cannot wait for a pass; v0.5.0 does the same.
                log!("{what}: scan pass still running after 3 s; releasing without it");
                break None;
            }
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    };
    let running: Vec<String> = state.running.lock().unwrap_or_else(|e| e.into_inner()).iter().cloned().collect();
    let roots = {
        let s = state.settings.lock().unwrap_or_else(|e| e.into_inner());
        crate::storage::owned_roots(&s.scan_paths)
    };
    let ours = |tid: &str, fstype: &str, from: &str| crate::ours(fstype, from, tid, &roots);
    // A mount under way finishes first; any later one is refused (register::refuse_stopping).
    drop(crate::register::lock_stacks());
    let all = crate::image::mounts();
    let table = if usb_only { crate::web::mount_table().unwrap_or_default() } else { Vec::new() };
    let titles = crate::register::controlled_titles(ours).unwrap_or_else(|e| {
        log!("{what}: mount table: {e}; no title released");
        Vec::new()
    });
    let (skipped, mut titles): (Vec<String>, Vec<String>) = titles.into_iter()
        .filter(|t| !usb_only || crate::storage::usb_backed(t, &table, &all))
        .partition(|t| running.contains(t));
    let unmount = |tid: &String| {
        // EBUSY = a running game; a foreign top is logged by unmount_title.
        if let Err(e) = crate::register::unmount_title(tid) {
            log!("{tid}: {what}: /system_ex/app/{tid}: {e}; left");
        }
    };
    titles.iter().for_each(unmount);
    // Rest mode: only those whose package is on an ejectable drive, as ps4mount's "Stop (before rest mode)"
    // (#162). The scan mounts them again after wake. prepare_sleep has killed a running one (storage::usb_backed).
    let only = |pkg: &Path| !usb_only || crate::storage::on_ejectable(pkg, &all);
    let (mut fake, mut fake_left) = crate::ps4fake::release_all(&running, &only);
    // Rest mode: a PS4 game prepare_sleep just killed can still be in `running`, and the system keeps its PFS a moment
    // after exit (ps4fake::pfs_free). Retried for SLEEP_EXIT_TIMEOUT; what is still held then stays mounted and logged.
    let t1 = Instant::now();
    while usb_only && fake_left > 0 && t1.elapsed() < SLEEP_EXIT_TIMEOUT {
        std::thread::sleep(Duration::from_secs(1));
        let running: Vec<String> = state.running.lock().unwrap_or_else(|e| e.into_inner()).iter().cloned().collect();
        let (n, l) = crate::ps4fake::release_all(&running, &only);
        (fake, fake_left) = (fake + n, l);
    }
    // A game that was running at the start may have ended during the retry (rest mode kills it): its titles and images go too.
    let running: Vec<String> = state.running.lock().unwrap_or_else(|e| e.into_inner()).iter().cloned().collect();
    for tid in skipped.into_iter().filter(|t| !running.contains(t)) {
        unmount(&tid);
        titles.push(tid);
    }
    let left: HashSet<String> = crate::register::controlled_titles(ours).unwrap_or_default().into_iter().collect();
    // Rest mode keeps the image mounts whose image file stays powered.
    let keep: HashSet<PathBuf> = all.iter().filter(|(_, img)| usb_only && !crate::storage::on_ejectable(img, &all))
        .map(|(mp, _)| mp.clone()).collect();
    // An image with a title layer still on it fails its release_tree (not unmounted); a running title's is skipped.
    crate::image::release_unused(&keep, &running);
    let images_left = crate::image::mounts().len();
    let released = titles.iter().filter(|t| !left.contains(*t)).count();
    log!("{what}: titles released {released}, left {}; PS4 fake installs released {fake}, left {fake_left}; \
        images released {}, left {images_left}", titles.len() - released, all.len().saturating_sub(images_left));
}
