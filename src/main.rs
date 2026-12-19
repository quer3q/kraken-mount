//! Kraken Mount: start-up, the scan loop, self copy, bundled ampr-emu-ng (DESIGN.md).

#[macro_use]
mod sys;
mod i18n;
mod image;
mod install;
mod installed;
mod ampr_index;
mod cache;
mod config;
mod crash;
mod fan;
mod files;
mod launch;
mod memo;
mod net;
mod netfs;
mod ps4fake;
mod register;
mod scan;
mod shutdown;
mod soft;
mod start;
mod storage;
mod update;
mod web;

use cache::Fresh;
use config::Settings;
use scan::{Kind, Source};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Failed games: inputs_key and when; retried after RETRY_FAILED or when the key changes.
type Failed = HashMap<PathBuf, (String, Instant)>;
const RETRY_FAILED: Duration = Duration::from_secs(600);
use web::State;

pub const DATA_DIR: &str = "/data/krakenmount";

/// A system toast when `notify=1`; always logged.
fn toast(s: &Settings, msg: &str) {
    if s.notify {
        sys::notify(msg);
    } else {
        log!("{msg}");
    }
}

/// What a failed game's retry waits for: another stamp, a build input's mtime, or a per-title switch.
fn inputs_key(src: &Source, s: &Settings) -> String {
    let mut k = cache::stamp(src, s).to_string();
    k += &format!("|playgo_off={}", s.playgo_off.contains(&src.title_id));
    k += &format!("|overlay_off={}", s.overlay_off.contains(&src.title_id));
    k += &format!("|ng={}", s.ng_installed(&src.title_id));
    k += &format!("|ampr_off={}", s.ampr_off.contains(&src.title_id));
    for p in cache::inputs(src, s) {
        let mtime = std::fs::metadata(&p).and_then(|m| m.modified()).ok();
        k += &format!("|{}={mtime:?}", p.display());
    }
    k
}

/// Low /data space: the UI banner, and a toast once per run.
fn check_space(state: &State, s: &Settings) {
    static WARNED: AtomicBool = AtomicBool::new(false);
    let free = storage::space("/data").map_or(u64::MAX, |(free, _)| free);
    let low = free < s.low_space_gb.saturating_mul(1 << 30);
    state.low_space.store(low, Ordering::SeqCst);
    if low && !WARNED.swap(true, Ordering::SeqCst) {
        toast(s, &i18n::low_space(i18n::lang(), free >> 30));
    }
}

fn backport_of(src: &Source) -> Option<&std::path::Path> {
    match src.kind {
        Kind::Folder(_) => src.backport.as_deref(),
        // A pkg's backport is in its cache; an installed title is never mounted by us.
        Kind::Pkg | Kind::Installed | Kind::Ps4Pkg => None,
    }
}

#[derive(PartialEq)]
enum Reg {
    /// Registered by an earlier run: only mounted.
    Kept,
    New,
    /// Staged; the pass's `install_staged` registers it (FW 12+).
    Staged,
}


/// Builds when stale or forced, then registers. An installed title: build only, then our old stack dropped.
fn build_and_register(state: &State, s: &Settings, src: &Source, fresh: &Fresh, forced: bool) -> std::io::Result<Reg> {
    let tid = &src.title_id;
    if let (false, Fresh::Fakelib(why)) = (forced, fresh) {
        log!("{tid}: {why}; refreshing fakelib only");
        cache::refresh_fakelib(src, s)?;
    }
    let stale = forced || !matches!(fresh, Fresh::Fresh | Fresh::Fakelib(_));
    // Only an untouched cache waits for the soft pass; a fakelib refresh wrote new files.
    let soft = !forced && matches!(fresh, Fresh::Fresh);
    let app0 = cache::app0(src);
    if src.kind == Kind::Installed {
        if stale {
            // Was run through ng: our nullfs over the cache goes before the build empties it.
            if cache::stamp_kind(tid).as_deref() == Some(cache::STAMP_PKG) {
                register::drop_cache_layer(tid)?;
            }
            remember_old_source(tid);
            log_rebuild(tid, fresh);
            state.update(&src.path, |g| g.status = "building");
            check_space(state, s);
            let r = cache::build(src, s);
            check_space(state, s);
            r?;
        }
        soft::access(src, soft);
        drop_old_mount(s, tid);
        return Ok(Reg::Kept);
    }
    if scan::installed_pkg(src) {
        // The console registered it: only our /system_ex/app/<TID> mount.
        if stale {
            log_rebuild(tid, fresh);
            state.update(&src.path, |g| g.status = "building");
            check_space(state, s);
            let r = cache::build(src, s);
            check_space(state, s);
            r?;
        }
        soft::access(src, soft);
        register::mount_over_install(tid, &app0)?;
        return Ok(Reg::Kept);
    }
    if !stale && register::is_registered(tid) {
        // ponytail: registered by an earlier run: only the nullfs is redone (no sce_sys copy, no install call).
        soft::access(src, soft);
        register::mount(tid, &app0, backport_of(src))?;
        return Ok(Reg::Kept);
    }
    if stale {
        log_rebuild(tid, fresh);
        state.update(&src.path, |g| g.status = "building");
        check_space(state, s);
        let r = cache::build(src, s);
        check_space(state, s);
        r?;
    }
    soft::access(src, false);
    let t0 = std::time::Instant::now();
    let new = register::register(tid, &app0, &cache::sce_sys(src), backport_of(src))?;
    log!("{tid}: {} in {} ms", if new { "registered" } else { "staged" }, t0.elapsed().as_millis());
    Ok(if new { Reg::New } else { Reg::Staged })
}

fn log_rebuild(tid: &str, fresh: &Fresh) {
    match fresh {
        Fresh::Stale(why) => log!("{tid}: cache stale ({why}); rebuilding"),
        Fresh::Missing => log!("{tid}: no cache; building"),
        Fresh::Fresh | Fresh::Fakelib(_) | Fresh::Moved(_) => log!("{tid}: rebuild forced"),
    }
}

/// Fresh::Moved: a folder game's stack is remounted on the new folder first (a failure retries next
/// scan), then the cache relinked. A pkg's app0 is its cache: no remount.
fn relink_moved(s: &Settings, src: &Source, from: &std::path::Path) -> std::io::Result<()> {
    if matches!(src.kind, Kind::Folder(_)) {
        register::remount(&src.title_id, &cache::app0(src), backport_of(src))?;
    }
    // The hold dir's app.pkg link and the install files that name the path; no register call.
    if src.kind == Kind::Ps4Pkg {
        ps4fake::place(src)?;
    }
    // ponytail: the relink rewrites links and the stamp only; the cache's known size is kept.
    cache::relink(src, s, from)?;
    // A registered title skips build_and_register, and the moved copy may have other modes.
    cache::fix_access(src);
    // An install run through ng: not a move the user made.
    if !scan::installed_pkg(src) {
        toast(s, &i18n::moved(i18n::lang(), &src.title_name, &src.path.to_string_lossy()));
    }
    Ok(())
}

/// One game of the scan: check, build, register, status. `staged` collects titles for `install_staged`.
fn process(
    state: &State, s: &Settings, src: &Source, registered: &mut HashSet<String>, failed: &mut Failed,
    staged: &mut Vec<Source>,
) {
    let tid = &src.title_id;
    // A running homebrew (the pass goes on for it) is left alone; a queued rebuild waits for its exit.
    if state.running.lock().unwrap().contains(tid) {
        return;
    }
    let forced = state.forced.lock().unwrap().remove(tid);
    if forced {
        // A forced rebuild that fails again is toasted again.
        failed.remove(&src.path);
    }
    if src.kind != Kind::Installed {
        // We may mount it now: a later install of it gets its stack checked again.
        NO_OLD_MOUNT.lock().unwrap().retain(|t| t != tid);
    }
    // Uninstalled outside Kraken Mount since this run registered it: it registers in full again.
    // ponytail: a deleted app.db row with the staged files left is not seen. installed_pkg has no staged files.
    if src.kind != Kind::Installed && src.kind != Kind::Ps4Pkg && !scan::installed_pkg(src) && registered.contains(tid) && !register::staged(tid) {
        log!("{tid}: no longer on the home screen; registering again");
        registered.remove(tid);
    }
    // A PS4 package with a real install in progress (marker or job): its fake-install files are not touched.
    // Only a running job: a failed install keeps its marker, which must not block the title for good.
    if src.kind == Kind::Ps4Pkg && install::busy_tid().as_deref() == Some(tid.as_str()) {
        return;
    }
    // Our fake install goes first whenever a folder or image of the title is the source now (as process_ps4 does the
    // other way round), or the folder would register through its nullfs into the hold dir. Only a readable target or a
    // confirmed missing one: a USB hiccup's other errors must not remove a working fake install.
    if src.kind != Kind::Ps4Pkg && src.kind != Kind::Installed && ps4fake::owned(tid) {
        let hold = format!("{}/{tid}/app.pkg", ps4fake::HOLD);
        if let Err(e) = std::fs::metadata(&hold) {
            if !matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)) {
                // The folder must not register into our hold dir while the link is unreadable.
                log!("{tid}: {hold}: {e}; {} skipped this pass", src.path.display());
                return;
            }
        }
        let running = state.running.lock().unwrap().clone();
        match ps4fake::remove(tid, &running) {
            Ok(()) => {
                registered.remove(tid);
                log!("{tid}: fake install removed; {} is the source now", src.path.display());
                state.update(&src.path, |g| g.status = "pending");
            }
            Err(e) => {
                finish(state, s, src, registered, failed, Err(e), true);
            }
        }
        return;
    }
    let mut fresh = cache::check(src, s);
    if let (false, Fresh::Moved(from)) = (forced, &fresh) {
        fresh = match relink_moved(s, src, from) {
            Ok(()) => cache::check(src, s),
            // Refused by Stop or rest mode: no rebuild of the cache, the pass after wake relinks.
            Err(e) if shutdown::stopping() => return log!("{tid} ({}): relink: {e}", src.path.display()),
            // A PS4 package: Stale would uninstall the fake install; retried next pass.
            Err(e) if src.kind == Kind::Ps4Pkg => return log!("{tid} ({}): relink: {e}; retried next pass", src.path.display()),
            // The rebuild path below logs and reports what still fails.
            Err(e) => Fresh::Stale(format!("relink failed: {e}")),
        };
    }
    let r = if src.kind == Kind::Ps4Pkg {
        return process_ps4(state, s, src, registered, failed, staged, forced, &fresh);
    } else if !forced && failed.get(&src.path).is_some_and(|(k, at)| at.elapsed() < RETRY_FAILED && *k == inputs_key(src, s)) {
        state.update(&src.path, |g| g.status = "error");
        return;
    } else if !forced && matches!(fresh, Fresh::Fresh) && registered.contains(tid) && src.kind == Kind::Installed {
        // The system mounts an installed title: only a leftover stack of ours is dropped.
        drop_old_mount(s, tid);
        mark_ready(state, src);
        return;
    } else if !forced && matches!(fresh, Fresh::Fresh) && registered.contains(tid) {
        // Redo /system_ex/app/<TID> when gone or stale (USB replug, rest mode); a no-op when mounted.
        let r = if scan::installed_pkg(src) {
            register::mount_over_install(tid, &cache::app0(src))
        } else {
            register::mount(tid, &cache::app0(src), backport_of(src))
        };
        match r {
            Ok(()) => {
                mark_ready(state, src);
                return;
            }
            Err(e) => Err(e),
        }
    } else {
        state.update(&src.path, |g| g.status = "checking");
        build_and_register(state, s, src, &fresh, forced)
    };
    match r {
        Ok(Reg::Staged) => {
            state.update(&src.path, |g| g.status = "checking");
            staged.push(src.clone());
        }
        r => {
            finish(state, s, src, registered, failed, r.map(|reg| reg == Reg::New), true);
        }
    }
}

/// Titles of a pass that get new PS4 fake-install files and an InstallAll (ps4mount batches 5).
const PS4_BATCH: usize = 5;

/// A fake-installed PS4 package (DESIGN.md PS4 fake install; console-tested on FW 13.60 with one game). `process` has already
/// returned for a running title, so nothing of a running one is placed, mounted, unmounted or removed.
#[allow(clippy::too_many_arguments)]
fn process_ps4(
    state: &State, s: &Settings, src: &Source, registered: &mut HashSet<String>, failed: &mut Failed,
    staged: &mut Vec<Source>, forced: bool, fresh: &Fresh,
) {
    let tid = &src.title_id;
    if !forced && failed.get(&src.path).is_some_and(|(k, at)| at.elapsed() < RETRY_FAILED && *k == inputs_key(src, s)) {
        state.update(&src.path, |g| g.status = "error");
        return;
    }
    let reg = ps4fake::registered(tid);
    if !forced && matches!(fresh, Fresh::Fresh) && reg {
        match ps4fake::mount(tid) {
            Ok(()) => {
                registered.insert(tid.clone());
                mark_ready(state, src);
            }
            Err(e) => {
                finish(state, s, src, registered, failed, Err(e), true);
            }
        }
        return;
    }
    // Registered by Kraken from another source of the title (a PS4 folder or image): that stack and registration go
    // first, as auto-remove does; the next pass fake-installs the package.
    // Only with our stamp: is_ours alone also passes another tool's registration. Without one, place refuses (in app.db, not ours).
    if cache::stamp_kind(tid).is_some_and(|k| k != cache::STAMP_PS4PKG && k != cache::STAMP_INSTALLED) && register::is_ours(tid).is_ok() && register::in_app_db(tid) {
        match register::unmount_title(tid).and_then(|()| register::uninstall(tid)) {
            Ok(()) => {
                register::forget(tid);
                registered.remove(tid);
                log!("{tid}: registered from another source; removed before the PS4 fake install");
                state.update(&src.path, |g| g.status = "pending");
            }
            Err(e) => {
                finish(state, s, src, registered, failed, Err(e), true);
            }
        }
        return;
    }
    // A changed package: removed (unmount, uninstall, hold dir), placed again by the next pass. Ours by the hold link,
    // not by `registered`, which reads the new package's content id.
    if matches!(fresh, Fresh::Stale(_)) && ps4fake::owned(tid) && cache::stamp_kind(tid).as_deref() == Some(cache::STAMP_PS4PKG) {
        log_rebuild(tid, fresh);
        let running = state.running.lock().unwrap().clone();
        match ps4fake::remove(tid, &running) {
            Ok(()) => {
                registered.remove(tid);
                state.update(&src.path, |g| g.status = "pending");
            }
            // No failure memo or toast: retried next pass, as the relink arm does.
            Err(e) => log!("{tid} ({}): {e}; retried next pass", src.path.display()),
        }
        return;
    }
    // InstallAll waits for any install (install_staged): nothing new is placed meanwhile.
    if !reg && (install::busy_tid().is_some() || staged.iter().filter(|g| g.kind == Kind::Ps4Pkg).count() >= PS4_BATCH) {
        return;
    }
    log_rebuild(tid, fresh);
    state.update(&src.path, |g| g.status = "building");
    let r = ps4fake::place(src).and_then(|()| cache::build(src, s)).and_then(|()| {
        cache::fix_access(src);
        ps4fake::mount(tid)
    });
    match r {
        Ok(()) if !reg => {
            state.update(&src.path, |g| g.status = "checking");
            staged.push(src.clone());
        }
        r => {
            finish(state, s, src, registered, failed, r.map(|()| false), true);
        }
    }
}

/// Installed titles whose /system_ex/app/<TID> holds no stack of ours any more (checked once per run).
static NO_OLD_MOUNT: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// (title id, folder or backport dir) of a stamp the installed rebuild replaced: ours for drop_old_mount.
/// ponytail: per run only; after a restart only the root rules apply.
static OLD_SOURCES: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());

fn remember_old_source(tid: &str) {
    if matches!(cache::stamp_kind(tid).as_deref(), None | Some(cache::STAMP_INSTALLED)) {
        return;
    }
    let mut old = OLD_SOURCES.lock().unwrap();
    for dir in [cache::stamp_source(tid), cache::stamp_backport(tid)].into_iter().flatten() {
        old.push((tid.to_string(), dir));
    }
}

/// The top mount at `dst` as (fstype, source); None when nothing is mounted on that exact path.
fn top_at(dst: &str) -> std::io::Result<Option<(String, String)>> {
    Ok(register::mount_source(dst)?.map(|m| (m.fstype, m.from)))
}

/// Whether a mount is one Kraken Mount made for `tid`: a nullfs/unionfs of its cache, a path under a
/// scan root or a backport dir; never the system's (`register::controlled`), so root "/" claims nothing.
/// ponytail: path rules, not a record of what register mounted.
fn ours(fstype: &str, from: &str, tid: &str, roots: &[String]) -> bool {
    if !register::controlled(fstype, from) {
        return false;
    }
    let from = std::path::Path::new(from);
    from.starts_with(cache::dir(tid)) || from.starts_with("/data/homebrew/backports")
        || roots.iter().any(|r| r != "/" && from.starts_with(r))
}

/// A title we registered that is now installed: our layers at /system_ex/app/<TID> go, top first, while
/// the top is ours (never MNT_FORCE; not unmount_title, which would take the system's layer too).
fn drop_old_mount(s: &Settings, tid: &str) {
    if NO_OLD_MOUNT.lock().unwrap().iter().any(|t| t == tid) {
        return;
    }
    let dst = format!("/system_ex/app/{tid}");
    let mut roots = storage::owned_roots(&s.scan_paths);
    roots.extend(OLD_SOURCES.lock().unwrap().iter().filter(|(t, _)| t == tid).map(|(_, d)| d.clone()));
    let _stack = register::lock_stacks();
    for _ in 0..4 {
        match top_at(&dst) {
            Ok(Some((fstype, from))) if ours(&fstype, &from, tid, &roots) => {
                log!("{tid}: installed: unmounting Kraken Mount's {dst} ({fstype} of {from})");
                if let Err(e) = sys::unmount(&dst, 0) {
                    log!("{tid}: installed: unmount {dst} ({from}): {e}; retried next pass");
                    return;
                }
            }
            Ok(_) => {
                NO_OLD_MOUNT.lock().unwrap().push(tid.to_string());
                return;
            }
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)) => {
                NO_OLD_MOUNT.lock().unwrap().push(tid.to_string());
                return;
            }
            Err(e) => {
                log!("{tid}: installed: statfs {dst}: {e}; retried next pass");
                return;
            }
        }
    }
    log!("{tid}: installed: {dst} still has a mount of ours after 4 unmounts; retried next pass");
}

/// FW 12+ and PS4 fake installs: one sceAppInstUtilAppInstallAll for the titles staged this pass (below FW 6.00 one
/// AppInstallTitleDir each), then `finish` for each.
fn install_staged(
    state: &State, s: &Settings, staged: &mut Vec<Source>, registered: &mut HashSet<String>,
    failed: &mut Failed,
) {
    if staged.is_empty() && !register::tile_staged() {
        return;
    }
    let tids: Vec<String> = staged.iter().map(|g| g.title_id.clone()).collect();
    // InstallAll walks every /user/app folder, also one a base install is writing: deferred. The
    // staged titles are not in `registered`, so the next pass stages them again.
    static DEFERRED_LOGGED: AtomicBool = AtomicBool::new(false);
    if let Some(busy) = install::busy_tid() {
        if !DEFERRED_LOGGED.swap(true, Ordering::SeqCst) {
            log!("register: InstallAll for [{}] waits for the install of {busy}; retried each pass", tids.join(", "));
        }
        staged.clear();
        return;
    }
    DEFERRED_LOGGED.store(false, Ordering::SeqCst);
    // Below FW 6.00 (`register::install_all_unsafe`) no InstallAll: each title through AppInstallTitleDir.
    let one_by_one = register::install_all_unsafe();
    let r = if one_by_one { Ok(()) } else { register::install_all(&tids) };
    let (one, mut report) = (tids.len() == 1, false);
    let mut batch_ok = r.is_ok();
    // ps4mount waits up to 30 s for the databases: a PS4 title not in app.db by then is an error for it.
    let deadline = Instant::now() + Duration::from_secs(30);
    for src in staged.drain(..) {
        let mut r = if one_by_one {
            register::install_title_dir(&src.title_id).map(|()| true)
        } else {
            r.as_ref().map(|_| true).map_err(|e| std::io::Error::new(e.kind(), e.to_string()))
        };
        batch_ok &= r.is_ok();
        if src.kind == Kind::Ps4Pkg && r.is_ok() {
            while !ps4fake::registered(&src.title_id) {
                // Stop or rest mode: finish logs it without a failure memo; staged, the pass after wake retries.
                if shutdown::stopping() {
                    r = Err(std::io::Error::other("stopped before it was registered"));
                    break;
                }
                if Instant::now() >= deadline {
                    r = Err(std::io::Error::other("not registered 30 s after it was handed to the system"));
                    break;
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        }
        report |= finish(state, s, &src, registered, failed, r, one);
    }
    // One toast per batch: queued toasts show one by one and the PS button opens the one on screen.
    if tids.len() > 1 && report {
        let l = i18n::lang();
        toast(s, &if batch_ok { i18n::registered_many(l, tids.len()) } else { i18n::failed_many(l, tids.len()) });
    }
}

/// "ready" for a fresh cache; a new UI entry (a moved game) gets its cache size once here.
fn mark_ready(state: &State, src: &Source) {
    let missing = state.games.lock().unwrap().iter().any(|g| g.src.path == src.path && g.cache_built.is_none());
    let info = missing.then(|| (cache::size(&src.title_id), cache::built_at(&src.title_id)));
    if let Some((size, _)) = info {
        state.set_size(&src.title_id, size);
    }
    state.update(&src.path, |g| {
        g.status = "ready";
        if let Some((_, built)) = info {
            g.cache_built = built;
        }
    });
}

/// Status, toast and failure memo of a processed title (Ok(true): registered now). A failure toasts
/// only first for its inputs_key; false for a repeated or refused one (install_staged's batch toast).
fn finish(
    state: &State, s: &Settings, src: &Source, registered: &mut HashSet<String>, failed: &mut Failed,
    r: std::io::Result<bool>, notify: bool,
) -> bool {
    let tid = &src.title_id;
    // A title queued for its access walk: the drain sets its size (0 in the UI until then on the first pass).
    // Any other: walked here, and a size-only job of it is done with.
    let soft = soft::queued(tid);
    let cur = state.cache_sizes.lock().unwrap().get(tid).copied().unwrap_or(0);
    let (size, built) = (if soft { cur } else { cache::size(tid) }, cache::built_at(tid));
    if !soft {
        state.set_size(tid, size);
    }
    match r {
        Ok(new) => {
            failed.remove(&src.path);
            registered.insert(tid.clone());
            state.titles.lock().unwrap().insert(tid.clone());
            state.update(&src.path, |g| {
                (g.status, g.error, g.cache_size, g.cache_built) = ("ready", None, size, built);
            });
            if new && notify {
                toast(s, &i18n::registered(i18n::lang(), &src.title_name));
            }
            true
        }
        // Refused by Stop or rest mode (a pass that raced it): no failure memo, or the title waits
        // RETRY_FAILED after wake.
        Err(e) if shutdown::stopping() => {
            log!("{tid} ({}): {e}", src.path.display());
            false
        }
        Err(e) => {
            let e = format!("{tid} ({}): {e}", src.path.display());
            log!("{e}");
            let key = inputs_key(src, s);
            let first = failed.get(&src.path).is_none_or(|(k, _)| *k != key);
            failed.insert(src.path.clone(), (key, Instant::now()));
            state.update(&src.path, |g| {
                (g.status, g.error, g.cache_size, g.cache_built) = ("error", Some(e.clone()), size, built);
            });
            if notify && first {
                toast(s, &i18n::failed(i18n::lang(), &src.title_name));
            }
            first
        }
    }
}

/// Replaces the UI's game list with the scan; a listed source keeps its whole entry (every field), a
/// source still being copied keeps its old one.
fn publish(state: &State, r: &scan::ScanResult) {
    *state.packages.lock().unwrap() = r.packages.clone();
    let mut games = state.games.lock().unwrap();
    let old = std::mem::take(&mut *games);
    for src in &r.games {
        let prev = old.iter().find(|g| g.src.path == src.path && g.src.title_id == src.title_id && g.status != "duplicate");
        games.push(match prev {
            Some(g) => web::Game { src: src.clone(), ..g.clone() },
            None => web::Game { src: src.clone(), status: "pending", error: None, cache_size: 0, cache_built: None },
        });
    }
    for src in &r.duplicates {
        games.push(web::Game { src: src.clone(), status: "duplicate", error: None, cache_size: 0, cache_built: None });
    }
    // A game being moved has a new path: its old entry is found by title id and stays listed
    // until the copy is stable.
    for (path, tid) in &r.unstable {
        let same = |g: &&web::Game| &g.src.path == path || tid.as_ref() == Some(&g.src.title_id);
        if let Some(g) = old.iter().find(|g| same(g) && g.status != "duplicate") {
            if !games.iter().any(|n| n.src.title_id == g.src.title_id && n.status != "duplicate") {
                games.push(g.clone());
            }
        }
    }
}

/// Debug: copies /dev/klog to klog.txt. ponytail: restarts the file at 4 MiB; /dev/klog has one reader.
fn klog_capture() {
    use std::io::{Read, Write};
    const OUT: &str = "/data/krakenmount/klog.txt";
    let mut klog = match std::fs::File::open("/dev/klog") {
        Ok(f) => f,
        Err(e) => {
            log!("klog: cannot open /dev/klog: {e}");
            return;
        }
    };
    log!("klog: capturing to {OUT}");
    let mut buf = vec![0u8; 64 * 1024];
    let mut out = std::fs::File::create(OUT).ok();
    let mut written = 0usize;
    loop {
        let n = match klog.read(&mut buf) {
            Ok(0) => {
                std::thread::sleep(std::time::Duration::from_millis(100));
                continue;
            }
            Ok(n) => n,
            Err(e) => {
                log!("klog: read failed: {e}");
                return;
            }
        };
        if written > 4 << 20 {
            out = std::fs::File::create(OUT).ok();
            written = 0;
        }
        if let Some(f) = out.as_mut() {
            let _ = f.write_all(&buf[..n]);
        }
        written += n;
    }
}

/// The ELF the tile's page asks elfldr to start (ui.html `ELF`).
pub const SELF_COPY: &str = "/data/krakenmount/kraken-mount.elf";
/// Stage 1 of ps5/build.sh, embedded only in the pushed (stage 2) ELF.
#[cfg(feature = "self-copy")]
const SELF_ELF: &[u8] = include_bytes!(env!("KRAKEN_SELF_ELF"));
/// The assets of the pushed ELF, written by stage 2; stage 1 embeds none and reads them here.
pub const BUNDLE: &str = "/data/krakenmount/bundle";
#[cfg(feature = "self-copy")]
const ASSETS: [(&str, &[u8]); 9] = [
    (AMPR_ASSET, include_bytes!("../vendor/ampr-emu-ng/libSceAmpr.sprx")),
    ("ampr-emu-ng.VERSION", include_bytes!("../vendor/ampr-emu-ng/VERSION")),
    ("libSceAppContent.sprx", include_bytes!("../vendor/dlc_emu/libSceAppContent.sprx")),
    ("libSceNpEntitlementAccess.sprx", include_bytes!("../vendor/dlc_emu/libSceNpEntitlementAccess.sprx")),
    ("libSceGameUpdate.sprx", include_bytes!("../vendor/dlc_emu/libSceGameUpdate.sprx")),
    ("dlc_emu.VERSION", include_bytes!("../vendor/dlc_emu/VERSION")),
    ("libScePlayGo.sprx", include_bytes!("../vendor/pgo_stub/libScePlayGo.sprx")),
    ("pgo_stub.VERSION", include_bytes!("../vendor/pgo_stub/VERSION")),
    ("icon0.png", include_bytes!("../ps5/icon0.png")),
];

/// A bundled asset: embedded in stage 2, BUNDLE/<name> in stage 1. None = missing, logged once per name.
pub(crate) fn bundled(name: &str) -> Option<std::borrow::Cow<'static, [u8]>> {
    #[cfg(feature = "self-copy")]
    return ASSETS.iter().find(|a| a.0 == name).map(|a| a.1.into());
    #[cfg(not(feature = "self-copy"))]
    match std::fs::read(format!("{BUNDLE}/{name}")) {
        Ok(b) => Some(b.into()),
        Err(e) => {
            static LOGGED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
            let mut l = LOGGED.lock().unwrap();
            if !l.iter().any(|n| n == name) {
                l.push(name.into());
                log!("bundle: read {BUNDLE}/{name}: {e}; push kraken-mount.elf again");
            }
            None
        }
    }
}

/// A bundled VERSION file, trimmed.
pub(crate) fn bundled_version(name: &str) -> Option<String> {
    bundled(name).map(|b| String::from_utf8_lossy(&b).trim().to_string())
}

/// Writes `b` to `path` (0777) unless it is there already: temp file, fsync, rename. Ok(true) = written.
#[cfg(feature = "self-copy")]
fn save(path: &str, b: &[u8]) -> std::io::Result<bool> {
    if std::fs::metadata(path).is_ok_and(|m| m.len() == b.len() as u64) && std::fs::read(path).is_ok_and(|c| c == b) {
        return Ok(false);
    }
    let tmp = format!("{path}.tmp");
    sys::write_atomic(path, &tmp, b, Some(0o777), true).map(|()| true)
}

/// Stage 2: writes the bundle, then stage 1 to SELF_COPY, and starts stage 1 through elfldr.
/// false = something failed (logged): this copy goes on as the full instance with its embedded assets.
/// ponytail: the last pushed ELF wins, no version order (Dump Forge keeps the newer one).
#[cfg(feature = "self-copy")]
fn handover() -> bool {
    let run = || -> Result<(), String> {
        if SELF_ELF.is_empty() {
            return Err("no stage 1 embedded".into());
        }
        std::fs::create_dir_all(BUNDLE).map_err(|e| format!("mkdir {BUNDLE}: {e}"))?;
        // Assets first: a saved stage 1 must find its bundle. ponytail: a push that the running copy then
        // refuses (a game runs) has still replaced the bundle under it; caches refresh at its next start.
        let assets = ASSETS.iter().map(|a| (format!("{BUNDLE}/{}", a.0), a.1));
        for (path, b) in assets.chain([(SELF_COPY.to_string(), SELF_ELF)]) {
            if save(&path, b).map_err(|e| format!("save {path}: {e}"))? {
                log!("saved {path} ({} bytes)", b.len());
            }
        }
        update::send_to_elfldr(SELF_ELF).map_err(|e| e.1)
    };
    match run() {
        Ok(()) => log!("handover: {SELF_COPY} ({} bytes) sent to elfldr; this copy exits", SELF_ELF.len()),
        Err(e) => {
            log!("handover: {e}; this copy stays");
            return false;
        }
    }
    true
}

/// (version, len, crc32) of the bundled ampr-emu-ng release (ps5/build.sh checks its SHA-256), read once:
/// the file itself is not kept in memory. None = no bundle.
fn bundled_ampr() -> Option<&'static (String, usize, u32)> {
    static ID: std::sync::OnceLock<Option<(String, usize, u32)>> = std::sync::OnceLock::new();
    ID.get_or_init(|| {
        let b = bundled(AMPR_ASSET)?;
        Some((bundled_version("ampr-emu-ng.VERSION")?, b.len(), ampr_index::crc32(&[&b])))
    })
    .as_ref()
}
/// `<version> <len> <crc32>` of the copy we last wrote (v0.4.0: `<len> <crc32>`). Outside AMPR_DIR:
/// every file there goes into fakelib/.
const BUNDLED_MARK: &str = "/data/krakenmount/ampr.bundled";
const AMPR_RELEASE_URL: &str = "https://api.github.com/repos/quer3q/ampr-emu-ng/releases/latest";
const AMPR_ASSET: &str = "libSceAmpr.sprx";

fn mark_format(version: &str, len: usize, crc: u32) -> String {
    format!("{} {len} {crc:08x}", version.trim())
}

/// The mark's version when it records exactly (len, crc): Some(None) for the old format.
fn mark_version(mark: &str, len: usize, crc: u32) -> Option<Option<&str>> {
    let f: Vec<&str> = mark.split_whitespace().collect();
    let (v, l, c) = match f[..] {
        [l, c] => (None, l, c),
        [v, l, c] => (Some(v), l, c),
        _ => return None,
    };
    (l.parse::<usize>().ok()? == len && u32::from_str_radix(c, 16).ok()? == crc).then_some(v)
}

/// `vX.Y.Z` (leading v optional); None = unknown.
pub(crate) fn parse_version(v: &str) -> Option<(u32, u32, u32)> {
    let v = v.trim();
    let mut it = v.strip_prefix('v').unwrap_or(v).split('.').map(|p| p.parse::<u32>().ok());
    let r = (it.next()??, it.next()??, it.next()??);
    it.next().is_none().then_some(r)
}

/// `a` newer than `b`; an unknown version is older than any.
pub(crate) fn newer(a: Option<&str>, b: Option<&str>) -> bool {
    a.and_then(parse_version) > b.and_then(parse_version)
}

#[derive(Debug, PartialEq)]
enum Installed<'a> {
    Missing,
    /// Put there by hand: never replaced.
    Hand,
    /// A copy we wrote, with its version (None = unknown).
    Ours(Option<&'a str>),
}

/// `cur`: (len, crc32, equals the bundled copy) of AMPR_DIR/libSceAmpr.sprx, None when missing.
fn installed<'a>(cur: Option<(usize, u32, bool)>, bundled_version: &'a str, mark: Option<&'a str>) -> Installed<'a> {
    match cur {
        None => Installed::Missing,
        Some((_, _, true)) => Installed::Ours(Some(bundled_version)),
        Some((len, crc, false)) => match mark.and_then(|m| mark_version(m, len, crc)) {
            Some(v) => Installed::Ours(v),
            None => Installed::Hand,
        },
    }
}

/// The updater downloads `tag` when the file is missing or ours and older.
fn should_update(inst: &Installed, tag: &str) -> bool {
    match inst {
        Installed::Missing => true,
        Installed::Hand => false,
        Installed::Ours(v) => newer(Some(tag), *v),
    }
}

#[derive(Debug, PartialEq)]
pub(crate) struct Release {
    pub(crate) tag: String,
    pub(crate) url: String,
    pub(crate) size: usize,
}

/// tag_name and the `asset` asset of a GitHub releases/latest answer.
pub(crate) fn parse_release(body: &[u8], asset: &str) -> Result<Release, String> {
    let j: serde_json::Value = serde_json::from_slice(body).map_err(|e| format!("bad JSON: {e}"))?;
    let tag = j["tag_name"].as_str().ok_or("no tag_name")?.to_string();
    let assets = j["assets"].as_array().ok_or("no assets")?;
    let a = assets.iter().find(|a| a["name"].as_str() == Some(asset)).ok_or(format!("{tag}: no {asset} asset"))?;
    let url = a["browser_download_url"].as_str().ok_or("no browser_download_url")?.to_string();
    let size = a["size"].as_u64().and_then(|n| usize::try_from(n).ok()).ok_or("no asset size")?;
    Ok(Release { tag, url, size })
}

/// ELF or SELF (the signed form the PS5 loader also takes).
pub(crate) fn is_module(b: &[u8]) -> bool {
    b.starts_with(&[0x7f, 0x45, 0x4c, 0x46]) || b.starts_with(&[0x4f, 0x15, 0x3d, 0x1d])
}

/// Writes `b` to `path` (0777) and records it in BUNDLED_MARK. The temp file is outside AMPR_DIR,
/// so a scan never copies a half-written one.
fn write_ampr(path: &str, b: &[u8], version: &str) -> std::io::Result<()> {
    let tmp = format!("{DATA_DIR}/libSceAmpr.sprx.tmp");
    sys::write_atomic(path, &tmp, b, Some(0o777), true)?;
    // ponytail: a failed mark leaves the file reading as hand-placed (never replaced until deleted).
    write_mark(version, b)
}

fn write_mark(version: &str, b: &[u8]) -> std::io::Result<()> {
    std::fs::write(BUNDLED_MARK, mark_format(version, b.len(), ampr_index::crc32(&[b])))
        .map_err(|e| std::io::Error::new(e.kind(), format!("write {BUNDLED_MARK}: {e}")))
}

/// What `path` is given BUNDLED_MARK's text, and whether it equals the bundled copy.
fn read_installed<'a>(path: &str, mark: Option<&'a str>) -> std::io::Result<(Installed<'a>, bool)> {
    let cur = match std::fs::read(path) {
        Ok(cur) => {
            let (len, crc) = (cur.len(), ampr_index::crc32(&[&cur]));
            Some((len, crc, bundled_ampr().is_some_and(|b| (b.1, b.2) == (len, crc))))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let bundled = cur.is_some_and(|c| c.2);
    Ok((installed(cur, bundled_ampr().map_or("", |b| &b.0), mark), bundled))
}

/// Puts the bundled libSceAmpr.sprx into AMPR_DIR when missing or an older copy of ours; a hand-placed one is kept.
fn install_bundled_ampr() {
    let path = format!("{}/{AMPR_ASSET}", cache::AMPR_DIR);
    // No bundle (logged): what is installed stays.
    let Some((bv, blen, bcrc)) = bundled_ampr() else { return };
    let mark = std::fs::read_to_string(BUNDLED_MARK).ok();
    match read_installed(&path, mark.as_deref()) {
        Ok((_, true)) => {
            let want = mark_format(bv, *blen, *bcrc);
            if mark.as_deref() != Some(want.as_str()) {
                if let Err(e) = std::fs::write(BUNDLED_MARK, want) {
                    log!("ampr: write {BUNDLED_MARK}: {e}");
                }
            }
            return;
        }
        Ok((Installed::Ours(v), _)) if newer(v, Some(bv.as_str())) => {
            log!("ampr: {path} is ampr-emu-ng {} (newer than the bundled {bv}): kept", v.unwrap_or("?"));
            return;
        }
        Ok((Installed::Ours(_) | Installed::Missing, _)) => {}
        Ok((Installed::Hand, _)) => {
            log!("ampr: {path} is not a bundled ampr-emu-ng: kept (delete it to get {bv})");
            return;
        }
        Err(e) => {
            log!("ampr: read {path}: {e}");
            return;
        }
    }
    let Some(b) = bundled(AMPR_ASSET) else { return };
    match write_ampr(&path, &b, bv) {
        Ok(()) => log!("ampr: installed bundled ampr-emu-ng {bv} ({blen} bytes) to {path}"),
        Err(e) => log!("ampr: install bundled ampr-emu-ng to {path}: {e}"),
    }
}

/// net::https_get with up to `attempts` tries 20 s apart; each failure logged after `prefix`.
pub(crate) fn get_retry(prefix: &str, url: &str, max: usize, attempts: u32) -> Result<Vec<u8>, String> {
    let mut last = String::new();
    for n in 1..=attempts {
        // No network use in rest mode (ng update, self-update check): it waits for the wake.
        while shutdown::sleeping() {
            std::thread::sleep(Duration::from_secs(1));
        }
        match net::https_get(url, max) {
            Ok(b) => return Ok(b),
            Err(e) => {
                log!("{prefix}: GET {url} (attempt {n}/{attempts}): {e}");
                last = e.to_string();
            }
        }
        if n < attempts {
            std::thread::sleep(Duration::from_secs(20));
        }
    }
    Err(last)
}

/// A hand-placed libSceAmpr.sprx moved aside by a forced update. ponytail: one backup, the next replaces it.
const HAND_BACKUP: &str = "/data/krakenmount/libSceAmpr.sprx.hand";
const AMPR_MAX: usize = 16 << 20;
/// One update at a time: the start-up check and the web UI's "Update now" share it.
static AMPR_UPDATING: AtomicBool = AtomicBool::new(false);

fn hand_placed(path: &str) -> Result<bool, String> {
    let mark = std::fs::read_to_string(BUNDLED_MARK).ok();
    let (inst, _) = read_installed(path, mark.as_deref()).map_err(|e| format!("read {path}: {e}"))?;
    Ok(inst == Installed::Hand)
}

/// Installs the latest ampr-emu-ng release: without `force` only over a missing or older copy of
/// ours; with it over anything (a hand-placed file to HAND_BACKUP). One logged line for the UI.
fn ampr_update(state: &State, force: bool, attempts: u32) -> Result<String, String> {
    if AMPR_UPDATING.swap(true, Ordering::SeqCst) {
        return Err("an update is already running".into());
    }
    let r = ampr_update_inner(state, force, attempts);
    AMPR_UPDATING.store(false, Ordering::SeqCst);
    match &r {
        Ok(m) => log!("ampr: update: {m}"),
        Err(e) => log!("ampr: update: {e}"),
    }
    r
}

fn ampr_update_inner(state: &State, force: bool, attempts: u32) -> Result<String, String> {
    let path = format!("{}/{AMPR_ASSET}", cache::AMPR_DIR);
    let body = get_retry("ampr: update", AMPR_RELEASE_URL, 1 << 20, attempts).map_err(|e| format!("GET {AMPR_RELEASE_URL}: {e}"))?;
    let rel = parse_release(&body, AMPR_ASSET).map_err(|e| format!("{AMPR_RELEASE_URL}: {e}"))?;
    let mark = std::fs::read_to_string(BUNDLED_MARK).ok();
    let (inst, _) = read_installed(&path, mark.as_deref()).map_err(|e| format!("read {path}: {e}"))?;
    if !force && !should_update(&inst, &rel.tag) {
        let why = match inst {
            Installed::Hand => "hand-placed, kept".to_string(),
            Installed::Ours(v) => format!("installed {} is not older", v.unwrap_or("?")),
            Installed::Missing => String::new(),
        };
        return Ok(format!("latest {} skipped ({path}: {why})", rel.tag));
    }
    if rel.size > AMPR_MAX {
        return Err(format!("{} asset is {} bytes, over {AMPR_MAX}", rel.tag, rel.size));
    }
    let b = get_retry("ampr: update", &rel.url, AMPR_MAX, attempts).map_err(|e| format!("GET {}: {e}", rel.url))?;
    if b.len() != rel.size || !is_module(&b) {
        let magic = &b[..b.len().min(4)];
        return Err(format!(
            "{} from {}: {} bytes (asset size {}), magic {magic:02x?}: not installed",
            rel.tag, rel.url, b.len(), rel.size
        ));
    }
    // Checked again: a file put there by hand during the download is kept (forced: moved aside).
    if hand_placed(&path)? {
        if !force {
            return Ok(format!("latest {} skipped ({path}: hand-placed meanwhile, kept)", rel.tag));
        }
        std::fs::rename(&path, HAND_BACKUP).map_err(|e| format!("move {path} -> {HAND_BACKUP}: {e}"))?;
        log!("ampr: update: hand-placed {path} moved to {HAND_BACKUP}");
    }
    write_ampr(&path, &b, &rel.tag).map_err(|e| format!("install {} to {path}: {e}", rel.tag))?;
    let s = state.settings.lock().unwrap().clone();
    toast(&s, &i18n::ampr_updated(i18n::lang(), &rel.tag));
    state.wake();
    Ok(format!("installed ampr-emu-ng {} ({} bytes)", rel.tag, b.len()))
}

/// GET /api/ampr: what AMPR_DIR/libSceAmpr.sprx is now, and whether an update runs.
fn ampr_status() -> serde_json::Value {
    let path = format!("{}/{AMPR_ASSET}", cache::AMPR_DIR);
    let mark = std::fs::read_to_string(BUNDLED_MARK).ok();
    let (kind, version) = match read_installed(&path, mark.as_deref()) {
        Ok((_, true)) => ("bundled", bundled_ampr().map(|b| b.0.as_str())),
        Ok((Installed::Ours(Some(v)), _)) => ("downloaded", Some(v)),
        // v0.4.0 builds' mark: an older bundled copy.
        Ok((Installed::Ours(None), _)) => ("bundled", None),
        Ok((Installed::Hand, _)) => ("hand", None),
        Ok((Installed::Missing, _)) => ("missing", None),
        Err(_) => ("error", None),
    };
    serde_json::json!({"kind": kind, "version": version, "updating": AMPR_UPDATING.load(Ordering::SeqCst)})
}

/// ampr files are loaded by every game's sandbox: 0777 like the caches.
fn prepare_ampr() {
    let Ok(rd) = std::fs::read_dir(cache::AMPR_DIR) else { return };
    for e in rd.flatten() {
        let path = e.path();
        if !path.is_file() {
            continue;
        }
        if let Err(e) = std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o777)) {
            log!("ampr: chmod 0777 {}: {e}", path.display());
        }
        if e.file_name().eq_ignore_ascii_case("libkernel.sprx") {
            log!("ampr: WARNING {} overrides the system libkernel in every game; remove it unless intended", path.display());
        }
    }
}

/// A scan pass that takes at least this long is logged with its timing.
const SLOW_PASS_MS: u128 = 1000;

/// SMP main.c PAYLOAD_NAME: it registers and mounts the same titles.
const SMP_PROCESS: &str = "shadowmountplus.elf";

/// Waits (2 s polls, one toast) while ShadowMount+ runs. kstuff is not waited for: some builds do not
/// answer its probe, which is only logged.
fn wait_ready(state: &State) {
    match sys::kstuff_probe() {
        (0, false) => log!("kstuff probe: answered"),
        (rax, carry) => log!("kstuff probe: no answer (rax={rax:#x}, carry={carry})"),
    }
    let s = state.settings.lock().unwrap().clone();
    let mut waiting = false;
    loop {
        let why = launch::find_pid(SMP_PROCESS).is_some().then_some("shadowmount");
        *state.waiting.lock().unwrap() = why;
        match why {
            None => {
                if waiting {
                    log!("shadowmount: ready; continuing start-up");
                }
                return;
            }
            Some(w) if !waiting => {
                log!("waiting before start-up: {w}");
                toast(&s, i18n::smp_running(i18n::lang()));
                waiting = true;
            }
            Some(_) => {}
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// SMP auto_remove_missing_games timers (sm_game_cache.c), in memory: a restart starts over.
#[derive(Default)]
struct MissingTimers {
    /// Title id -> second (since start) its source was first seen missing.
    since: HashMap<String, u64>,
    /// Removed from the home screen in this run while the source stays missing.
    removed: HashSet<String>,
    /// Skipped (a real install, or a console install gone), logged once per run.
    skipped: HashSet<String>,
}

impl MissingTimers {
    /// The titles in `missing` for `delay` s and not yet removed; any other title's timer resets.
    fn due(&mut self, missing: &HashSet<String>, now: u64, delay: u64) -> Vec<String> {
        self.since.retain(|t, _| missing.contains(t));
        self.removed.retain(|t| missing.contains(t));
        let mut due = Vec::new();
        for t in missing {
            let since = *self.since.entry(t.clone()).or_insert(now);
            if !self.removed.contains(t) && now.saturating_sub(since) >= delay {
                due.push(t.clone());
            }
        }
        due.sort();
        due
    }
}

/// ENOENT/ENOTDIR only: any other stat error (a drive that answers badly) is not "gone".
fn gone(path: &std::path::Path) -> bool {
    matches!(std::fs::symlink_metadata(path),
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)))
}

/// Built caches whose stamp source is gone (tid -> source); not a listed, unstable, running or
/// installed title, nor one with DLC in /user/addcont/<TID> (SMP keeps those).
fn missing_sources(r: &scan::ScanResult, running: &HashSet<String>) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for e in std::fs::read_dir(cache::CACHES).into_iter().flatten().flatten() {
        let tid = e.file_name().to_string_lossy().into_owned();
        let Ok(raw) = std::fs::read(e.path().join(cache::DONE)) else { continue };
        let Ok(stamp) = serde_json::from_slice::<serde_json::Value>(&raw) else { continue };
        let Some(source) = stamp["source"].as_str() else { continue };
        if !auto_removable(&stamp)
            || running.contains(&tid)
            || r.games.iter().any(|g| g.title_id == tid)
            || r.unstable.iter().any(|(p, t)| t.as_ref() == Some(&tid) || p.as_os_str() == source)
            || !gone(source.as_ref())
            || !gone(format!("/user/addcont/{tid}").as_ref())
        {
            continue;
        }
        out.insert(tid, source.to_string());
    }
    out
}

/// An installed title's cache is never auto-removed: uninstalling would remove the real install.
fn auto_removable(stamp: &serde_json::Value) -> bool {
    stamp["kind"] != cache::STAMP_INSTALLED
}

/// After a full pass: timers, then the due titles unregistered as /api/delete does; the cache stays.
fn auto_remove(state: &State, s: &Settings, r: &scan::ScanResult, timers: &mut MissingTimers, now: u64) {
    if !s.auto_remove_missing {
        *timers = MissingTimers { skipped: std::mem::take(&mut timers.skipped), ..Default::default() };
        return;
    }
    let running = state.running.lock().unwrap().clone();
    let missing = missing_sources(r, &running);
    let keys: HashSet<String> = missing.keys().cloned().collect();
    for tid in timers.due(&keys, now, s.auto_remove_delay_secs) {
        // A game may have started since `running` was read: stop, the next full pass retries.
        if state.game_running() {
            return;
        }
        let source = &missing[&tid];
        // A fake-installed PS4 package: its own remove (never the /system_ex/app path); a busy mount retries next pass.
        if cache::stamp_kind(&tid).as_deref() == Some(cache::STAMP_PS4PKG) {
            match ps4fake::remove(&tid, &running) {
                Ok(()) => {
                    timers.removed.insert(tid.clone());
                    // Its footprint is gone: a cache dir still there is walked again.
                    state.forget_size(&tid);
                    log!("{tid}: source {source} missing for {} s, fake install removed", now.saturating_sub(timers.since[&tid]));
                    state.titles.lock().unwrap().remove(&tid);
                }
                Err(e) => log!("{tid}: auto-remove: fake install ({source}): {e}"),
            }
            continue;
        }
        // A console install run through ng: a pkg stamp whose source is under /user/app.
        let console = std::path::Path::new(source.as_str()).starts_with("/user/app");
        if console {
            // Uninstalled from the console's menu: only our layer can be left.
            if let Err(e) = register::drop_cache_layer(&tid) {
                log!("{tid}: console install {source} gone: unmount our layer: {e}; retried next pass");
            } else if timers.skipped.insert(tid.clone()) {
                log!("{tid}: console install {source} gone; nothing of ours left mounted");
            }
            continue;
        }
        // Never uninstall a real installed game that shares the title id.
        if let Err(p) = register::is_ours(&tid) {
            if timers.skipped.insert(tid.clone()) {
                log!("{tid}: auto-remove skipped: an installed copy exists ({})", p.display());
            }
            continue;
        }
        if let Err(e) = register::unmount_title(&tid) {
            // A busy mount means the title is in use: retried next pass.
            log!("{tid}: auto-remove: unmount ({source}): {e}");
            continue;
        }
        // ponytail: a failed uninstall is not retried until the source returns or a restart.
        timers.removed.insert(tid.clone());
        match register::uninstall(&tid) {
            Ok(()) => {
                register::forget(&tid);
                let n = now.saturating_sub(timers.since[&tid]);
                log!("{tid}: source {source} missing for {n} s, removed from the home screen");
                state.titles.lock().unwrap().remove(&tid);
            }
            Err(e) => log!("{tid}: auto-remove: uninstall ({source}): {e}"),
        }
    }
}

fn main() {
    // ponytail: umask 0 for the whole payload (as SMP): games and system services read our files
    // with another uid. Code that wants a narrower mode sets it explicitly.
    unsafe { libc::umask(0) };
    // panic=abort: record the panic in kraken.log before the payload dies.
    std::panic::set_hook(Box::new(|info| sys::log_line(&format!("PANIC: {info}"))));
    for dir in [DATA_DIR, cache::CACHES, cache::AMPR_DIR] {
        if let Err(e) = std::fs::create_dir_all(dir) {
            sys::notify(&i18n::cannot_create(i18n::lang(), dir, &e.to_string()));
            return;
        }
    }
    let s = config::load();
    sys::LOG_FILE.store(s.log, Ordering::Relaxed);
    // Stage 2 only: stage 1 takes the port, toasts and runs everything below.
    #[cfg(feature = "self-copy")]
    if handover() {
        return;
    }
    let Some(listener) = web::take_port(&s.web_ui) else {
        toast(&s, &i18n::port_busy(i18n::lang(), web::PORT));
        return;
    };
    toast(&s, i18n::started(i18n::lang()));
    install_bundled_ampr();
    prepare_ampr();
    update::spawn_check();
    // ponytail: debug turned on later takes effect at the next start.
    if s.debug {
        std::thread::spawn(klog_capture);
    }
    let state = Arc::new(State::new(s));
    install::init(state.clone());
    let st = state.settings.lock().unwrap().clone();
    // Not gated on inject_ampr: pkg games get the ampr dir regardless.
    if st.ampr_auto_update {
        let state = state.clone();
        std::thread::spawn(move || ampr_update(&state, false, 3));
    }
    let web_state = state.clone();
    std::thread::spawn(move || web::serve(web_state, listener));
    // After the web server is up; it spawns its own thread and never blocks.
    netfs::store::start();
    // The web UI is up; nothing mounts until ShadowMount+ is gone.
    wait_ready(&state);
    // After wait_ready: ShadowMount+ writes the same fan byte.
    fan::ready(&state);
    // Before the watcher and the first pass: doubled layers of ours left by an earlier copy.
    {
        let s = state.settings.lock().unwrap().clone();
        let roots = storage::owned_roots(&s.scan_paths);
        register::reset_duplicate_layers(|tid, fstype, from| ours(fstype, from, tid, &roots));
    }
    let (titles, running) = (state.titles.clone(), state.running.clone());
    // Built caches are launchable before the first scan ends: watch them from the start.
    for e in std::fs::read_dir(cache::CACHES).into_iter().flatten().flatten() {
        if e.path().join(cache::DONE).is_file() {
            titles.lock().unwrap().insert(e.file_name().to_string_lossy().into_owned());
        }
    }
    std::thread::spawn(move || {
        let mut wait = 1;
        loop {
            let t0 = std::time::Instant::now();
            launch::watch(titles.clone(), running.clone());
            // A watcher that fails at once backs off up to a minute.
            wait = if t0.elapsed().as_secs() < 5 { (wait * 2).min(60) } else { 2 };
            std::thread::sleep(std::time::Duration::from_secs(wait));
        }
    });
    let (mut registered, mut failed) = (HashSet::new(), HashMap::new());
    // Auto-remove timers start after the first full pass: a drive not mounted yet looks missing.
    let (mut timers, mut full_pass, t0) = (MissingTimers::default(), false, std::time::Instant::now());
    shutdown::spawn(state.clone());
    start::fast_start(&state);
    loop {
        if shutdown::stopping() {
            // Rest mode: missing timers restart at wake, so a drive slow to come back keeps its tiles.
            if shutdown::sleeping() {
                timers.since.clear();
            }
            state.busy.store(false, Ordering::SeqCst);
            std::thread::sleep(Duration::from_secs(1));
            continue;
        }
        // A game runs: nothing touches its app0 or /system_ex mount; requests stay queued. A running
        // homebrew does not pause the loop. ponytail: polls every 2 s instead of a wake from the watcher.
        if state.game_running() {
            // It may write into its cache (/app0): its size is walked again after it exits.
            soft::queue_sizes(&state);
            state.busy.store(false, Ordering::SeqCst);
            std::thread::sleep(Duration::from_secs(2));
            continue;
        }
        // Scanning off (until restart): mounts stay, requests stay queued; /api/scanning wakes the loop.
        // ponytail: the soft drain and size recounts wait too, as the cache total did before.
        if state.scan_off.load(Ordering::SeqCst) {
            state.busy.store(false, Ordering::SeqCst);
            state.wait(Duration::from_secs(60));
            continue;
        }
        // Held to the end of the pass (dropped at `continue` and before the wait): /api/delete waits on it.
        let work = state.work.lock().unwrap();
        // A self-update: the new copy quits this one soon. Stopping: release_all may have waited for this lock.
        if update::holding() || shutdown::stopping() {
            drop(work);
            state.busy.store(false, Ordering::SeqCst);
            std::thread::sleep(Duration::from_secs(1));
            continue;
        }
        let pass = std::time::Instant::now();
        // Loaded under the settings lock, as web.rs change_settings saves: never an older copy over a newer one.
        let s = {
            let mut cur = state.settings.lock().unwrap();
            // A failed read keeps the last settings (the defaults would drop scan paths and hides).
            static LAST_ERR: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
            match config::try_load() {
                Ok(new) => {
                    *cur = new;
                    LAST_ERR.lock().unwrap().clear();
                }
                Err(e) => {
                    let e = e.to_string();
                    let mut last = LAST_ERR.lock().unwrap();
                    if *last != e {
                        log!("config {}: cannot read: {e}; keeping the last settings", config::CONFIG_PATH);
                        *last = e;
                    }
                }
            }
            cur.clone()
        };
        sys::LOG_FILE.store(s.log, Ordering::Relaxed);
        // A hand edit of fan_on in config.toml: start the fan thread (it stops by itself).
        fan::sync(&state);
        state.busy.store(true, Ordering::SeqCst);
        *state.scan.lock().unwrap() = ("scan", 0, 0);
        let roots = storage::scan_roots(&s.scan_paths);
        let r = scan::scan(&roots, &s.exclude, &s.include, s.backports, s.stability_wait_secs, s.scan_depth, install::busy_tid().as_deref(), &|t| s.ng_installed(t));
        let scan_ms = pass.elapsed().as_millis();
        if state.game_running() || shutdown::stopping() {
            continue;
        }
        // Purge after the scan, so `keep` is this library and rebuilds below. It empties kept caches
        // too, and an unstable source is not rebuilt this pass: it waits until none is in flight.
        static PURGE_WAIT_LOGGED: AtomicBool = AtomicBool::new(false);
        if !r.unstable.is_empty() && state.purge.load(Ordering::SeqCst) {
            if !PURGE_WAIT_LOGGED.swap(true, Ordering::SeqCst) {
                log!("purge waits: {} source(s) still being copied", r.unstable.len());
            }
        } else if !state.paused() && state.purge.swap(false, Ordering::SeqCst) {
            // paused, not game_running: purge() would empty a running homebrew's mounted cache too.
            PURGE_WAIT_LOGGED.store(false, Ordering::SeqCst);
            // Every size is unknown now: a rebuild or the drain sets it again.
            state.cache_sizes.lock().unwrap().clear();
            let keep: Vec<String> = r.games.iter().map(|g| g.title_id.clone()).collect();
            let done = match cache::purge(&keep, &|| state.paused() || shutdown::stopping()) {
                Ok(true) => {
                    log!("caches purged; {} kept for rebuild", keep.len());
                    true
                }
                Ok(false) => {
                    // A game started or a stop began: the rest (and the rebuilds) go in a later pass.
                    log!("purge stopped early; it finishes after the game or the stop");
                    state.purge.store(true, Ordering::SeqCst);
                    false
                }
                Err(e) => {
                    log!("purge {}: {e}", cache::CACHES);
                    true
                }
            };
            if done {
                state.forced.lock().unwrap().extend(keep);
            }
        }
        publish(&state, &r);
        // Image mounts no source uses are released before processing, so a moved image's title sees
        // its old folder gone (Moved). Kept: a .ffpfsc's container and inner mount, a mount holding a
        // scan error's path, an unstable image's. A duplicate image keeps none.
        let keep: HashSet<PathBuf> = r.games.iter().chain(r.duplicates.iter().filter(|d| d.image.is_none()))
            .flat_map(|g| [g.image.as_deref().map(image::mount_point), image::mount_of(&g.path)])
            .flatten()
            .chain(r.unstable.iter().map(|(p, _)| p.as_path()).filter(|p| image::is_image(p)).map(image::mount_point))
            .chain(r.errors.iter().filter_map(|(p, _)| image::mount_of(p)))
            .collect();
        // A running homebrew may run from an image: release_unused leaves its mounts.
        let running: Vec<String> = state.running.lock().unwrap().iter().cloned().collect();
        image::release_unused(&keep, &running);
        // A source that left the scan is mounted again when back; an unstable one stays registered.
        registered.retain(|t| r.games.iter().any(|g| &g.title_id == t)
            || r.unstable.iter().any(|(_, u)| u.as_ref() == Some(t)));
        failed.retain(|p, _| r.games.iter().any(|g| &g.path == p));
        // Built caches are overlaid at launch before the scan reaches them.
        state.titles.lock().unwrap().extend(
            r.games.iter().filter(|g| cache::built_at(&g.title_id).is_some()).map(|g| g.title_id.clone()),
        );
        check_space(&state, &s);
        let (mut full, mut staged, process_at) = (true, Vec::new(), Instant::now());
        for (i, src) in r.games.iter().enumerate() {
            *state.scan.lock().unwrap() = ("scan", i, r.games.len());
            if state.game_running() {
                log!("a game started; scan paused until it exits");
                full = false;
                break;
            }
            // A build already under way cannot mount after release_all: register refuses.
            if shutdown::stopping() {
                break;
            }
            // Excluded since this pass loaded the settings. ponytail: one already staged is still installed.
            let out = {
                let cur = state.settings.lock().unwrap();
                scan::excluded(src.origin(), &cur.exclude, &cur.include)
            };
            if out {
                continue;
            }
            process(&state, &s, src, &mut registered, &mut failed, &mut staged);
        }
        if shutdown::stopping() {
            continue;
        }
        // Not once a game has started: the staged titles, not in `registered`, are staged again after it.
        // ponytail: a rebuilt title already on the home screen keeps its app.db version and name.
        if !state.game_running() {
            install_staged(&state, &s, &mut staged, &mut registered, &mut failed);
            register::sync_snd0info_if_changed(&registered);
        }
        if full_pass && full && !state.game_running() {
            auto_remove(&state, &s, &r, &mut timers, t0.elapsed().as_secs());
        }
        full_pass |= full;
        if full && !state.game_running() {
            start::save_last_pass(&s, &r, &registered);
        }
        // The soft pass and the cache sizes: a background drain, it takes `work` once this pass drops it.
        soft::drain(&state);
        check_space(&state, &s);
        let pass_ms = pass.elapsed().as_millis();
        if pass_ms >= SLOW_PASS_MS {
            log!("scan pass: {} games in {pass_ms} ms (scan {scan_ms} ms: {}; after scan {} ms)", r.games.len(), r.timing, process_at.elapsed().as_millis());
        }
        state.busy.store(false, Ordering::SeqCst);
        drop(work);
        state.wait(Duration::from_secs(s.scan_interval_secs));
    }
}
