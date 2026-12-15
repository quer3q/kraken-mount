//! Fast start: the last pass's library, shown and mounted before the first scan (DESIGN.md "Fast start").

use crate::cache::{self, Fresh};
use crate::config::Settings;
use crate::scan::{self, Kind, Source};
use crate::web::{self, State};
use crate::{i18n, image, installed, ps4fake, register, shutdown, storage};
use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Instant;

/// The last full pass's library (DESIGN.md "Fast start"): shown and mounted at start, before the first scan.
const LAST_PASS: &str = "/data/krakenmount/last_pass.json";

/// What a snapshot depends on besides its sources; one written for another key is ignored.
fn pass_key(s: &Settings) -> serde_json::Value {
    serde_json::json!({"v": 1, "ver": env!("CARGO_PKG_VERSION"), "lang": i18n::title_tag(),
        "paths": s.scan_paths, "depth": s.scan_depth, "backports": s.backports})
}

/// Writes the snapshot when it changed. ponytail: a failed write is logged once and not retried until it changes.
pub fn save_last_pass(s: &Settings, r: &scan::ScanResult, registered: &HashSet<String>) {
    static LAST: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
    let list = |v: &[Source]| v.iter().map(Source::to_json).collect::<Vec<_>>();
    let text = serde_json::json!({
        "key": pass_key(s), "games": list(&r.games), "duplicates": list(&r.duplicates),
        "packages": r.packages.iter().map(|p| p.to_json()).collect::<Vec<_>>(),
        "ready": r.games.iter().filter(|g| registered.contains(&g.title_id)).map(|g| &g.title_id).collect::<Vec<_>>(),
    }).to_string();
    let mut last = LAST.lock().unwrap();
    if *last == text {
        return;
    }
    if let Err(e) = crate::sys::write_atomic(LAST_PASS, format!("{LAST_PASS}.tmp"), text.as_bytes(), None, false) {
        log!("{LAST_PASS}: cannot write the last pass: {e}");
    }
    *last = text;
}

type LastPass = (Vec<Source>, HashSet<String>, Vec<Source>, Vec<scan::Package>);

/// (games, ready title ids, duplicates, packages) of a snapshot written for `key`; None for any other
/// file. An entry that does not read back is dropped alone.
fn parse_last_pass(bytes: &[u8], key: &serde_json::Value) -> Option<LastPass> {
    let v: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    if v["key"] != *key {
        return None;
    }
    let list = |k: &str| v[k].as_array().into_iter().flatten();
    Some((
        list("games").filter_map(Source::from_json).collect(),
        list("ready").filter_map(|t| t.as_str().map(str::to_owned)).collect(),
        list("duplicates").filter_map(Source::from_json).collect(),
        list("packages").filter_map(scan::Package::from_json).collect(),
    ))
}

/// Whether a snapshot game may be mounted before the scan: the scan would still pick this source (in a
/// current root, not excluded, not being copied, no install of the title), it is unchanged, registered and
/// its cache is fresh. Anything else waits for the pass. An image is attached here, as the scan does.
/// ponytail: installed titles and installs run through ng always wait for the pass. A PS4 fake install gets only its
/// nullfs (`ps4fake::mount`), as the pass does for a fresh one, and needs its hold link on this package.
/// A better-ranked copy added while Kraken Mount was off is not looked for (that needs the scan): this copy is
/// mounted, still a valid game, and the pass moves the title to the new copy as it does for one added mid-run.
fn early_ok(s: &Settings, roots: &[String], src: &Source) -> bool {
    let (tid, origin) = (&src.title_id, src.origin());
    // Inside a folder that is a game itself now: the scan no longer descends there.
    let nested = |r: &String| origin.ancestors().skip(1).take_while(|a| a.starts_with(r) && *a != std::path::Path::new(r))
        .any(scan::is_game_dir);
    if scan::installed_pkg(src) || !roots.iter().any(|r| origin.starts_with(r) && !nested(r))
        || scan::excluded(origin, &s.exclude, &s.include)
        || installed::copy_in(std::path::Path::new("/"), tid).is_some()
        || scan::source_in_flight(origin, s.stability_wait_secs)
        // registered() reads the linked package through eligible, so a package now ineligible fails here.
        || if src.kind == Kind::Ps4Pkg { !ps4fake::owned(tid) || !ps4fake::registered(tid) || std::path::Path::new("/user/patch").join(tid).exists() }
            else { ps4fake::owned(tid) || !register::is_registered(tid) }
    {
        return false;
    }
    let size = |p: &PathBuf| std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.len() == src.size);
    let same = match (&src.image, src.kind) {
        (Some(img), Kind::Folder(_)) => size(img) && image::probe(img).ok()
            .filter(|p| scan::parse_game(&p.param).is_ok_and(|g| g.0 == *tid) && image::dir_of(img, p) == src.path)
            .is_some_and(|p| image::ensure(img, &p).is_ok_and(|d| d == src.path)),
        (None, Kind::Pkg) => size(&src.path),
        // The hold link names this package (the system's path: /data is /user/data there).
        (None, Kind::Ps4Pkg) => size(&src.path) && ps4fake::package(tid).is_some_and(|l|
            l == src.path || l.strip_prefix("/user/data").is_ok_and(|r| src.path == std::path::Path::new("/data").join(r))),
        (None, Kind::Folder(_)) => scan::is_game_dir(&src.path) && scan::read_game(&src.path).is_ok_and(|g| g.0 == *tid),
        _ => false,
    };
    same && matches!(cache::check(src, s), Fresh::Fresh)
}

/// Before the first pass: the last pass's library goes to the UI as `pending` (the first publish replaces
/// it), and its ready games that pass `early_ok` get their /system_ex/app stack, so they launch at once.
/// Nothing is built, registered or unmounted here, and nothing is taken as registered: the pass checks
/// every title as before.
pub fn fast_start(state: &State) {
    let t0 = Instant::now();
    let s = state.settings.lock().unwrap().clone();
    let Some((games, ready, duplicates, packages)) =
        std::fs::read(LAST_PASS).ok().and_then(|b| parse_last_pass(&b, &pass_key(&s))) else { return };
    let shown = |p: &std::path::Path| !scan::excluded(p, &s.exclude, &s.include);
    *state.packages.lock().unwrap() = packages.into_iter().filter(|p| shown(&p.path)).collect();
    {
        let mut list = state.games.lock().unwrap();
        for (from, status) in [(&games, "pending"), (&duplicates, "duplicate")] {
            list.extend(from.iter().filter(|g| shown(g.origin()))
                .map(|g| web::Game { src: g.clone(), status, error: None, cache_size: 0, cache_built: None }));
        }
    }
    let roots = storage::scan_roots(&s.scan_paths);
    // A game already running (a restart of the payload): the watcher may not have adopted it yet.
    let sandboxes: Vec<String> = std::fs::read_dir("/mnt/sandbox").into_iter().flatten().flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    let _work = state.work.lock().unwrap();
    let mut mounted = 0;
    let known: Vec<&Source> = games.iter().filter(|g| ready.contains(&g.title_id)).collect();
    for (i, src) in known.iter().enumerate() {
        // `/api/state` scan: games checked so far of the snapshot's ready ones.
        *state.scan.lock().unwrap() = ("start", i, known.len());
        if shutdown::stopping() || state.game_running() {
            break;
        }
        // A homebrew started since the sandbox listing (it does not pause the loop): left alone, as process does.
        let runs = state.running.lock().unwrap().contains(&src.title_id);
        if runs || sandboxes.iter().any(|n| n.starts_with(&src.title_id)) || !early_ok(&s, &roots, src) {
            continue;
        }
        // Before the mount makes it launchable: the watcher overlays and tracks only `titles` (the pass adds built caches too).
        state.titles.lock().unwrap().insert(src.title_id.clone());
        let r = if src.kind == Kind::Ps4Pkg { ps4fake::mount(&src.title_id) }
            else { register::mount(&src.title_id, &cache::app0(src), crate::backport_of(src)) };
        match r {
            Ok(()) => mounted += 1,
            Err(e) => log!("{} ({}): fast start: {e}; left to the scan", src.title_id, src.path.display()),
        }
    }
    *state.scan.lock().unwrap() = ("idle", 0, 0);
    log!("fast start: {} games listed, {mounted} mounted in {} ms", games.len(), t0.elapsed().as_millis());
}
