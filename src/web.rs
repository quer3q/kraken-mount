//! Tiny HTTP/1.1 server for the web UI opened in the PS5 browser (Connection: close, no keep-alive).
//! Routes: DESIGN.md "Web API".
use crate::config::{self, Settings};
use crate::scan::{Kind, Package, Packing, PkgKind, Source};
use crate::{cache, register, storage, sys};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

pub const PORT: u16 = 8097;
const MAX_REQUEST: usize = 16 << 10;
const LOG_LINES: usize = 100;
/// The page: version and texts filled in by locales/build.py, gzipped (ps5/build.sh, ui-gz). Else the bare
/// source, for the host check only: it has no texts and does not run.
/// ponytail: no inflate fallback for a client without Accept-Encoding: gzip; every browser sends it.
#[cfg(feature = "ui-gz")]
const UI: &[u8] = include_bytes!(env!("KRAKEN_UI_GZ"));
#[cfg(feature = "ui-gz")]
const UI_TYPE: &str = "text/html; charset=utf-8\r\nContent-Encoding: gzip";
#[cfg(not(feature = "ui-gz"))]
const UI: &str = include_str!("ui.html");
#[cfg(not(feature = "ui-gz"))]
const UI_TYPE: &str = "text/html; charset=utf-8";

/// The bytes `GET /` serves.
fn ui() -> Vec<u8> {
    #[cfg(feature = "ui-gz")]
    return UI.to_vec();
    #[cfg(not(feature = "ui-gz"))]
    UI.as_bytes().to_vec()
}

#[derive(Clone)]
pub struct Game {
    pub src: Source,
    /// "pending" | "checking" | "building" | "ready" | "error" | "duplicate"
    pub status: &'static str,
    pub error: Option<String>,
    pub cache_size: u64,
    pub cache_built: Option<u64>,
}

pub struct State {
    /// The last scan: library games first, then duplicates.
    pub games: Mutex<Vec<Game>>,
    /// The last scan's patch and DLC packages (the Install screen).
    pub packages: Mutex<Vec<Package>>,
    pub settings: Mutex<Settings>,
    /// Title ids to rebuild on the next scan.
    pub forced: Mutex<HashSet<String>>,
    /// Purge requested: done by the scan loop, so it never races a build.
    pub purge: AtomicBool,
    pub busy: AtomicBool,
    /// Settings "Disable scanning": the scan loop idles (no scan, build, register or purge). In memory
    /// only: the /system_ex/app mounts are gone after a reboot and only a pass puts them back.
    pub scan_off: AtomicBool,
    /// Start-up is waiting for this ("shadowmount", main::wait_ready); None once ready.
    pub waiting: Mutex<Option<&'static str>>,
    /// Held by the scan loop for a whole pass (scan, purge, build, register); delete takes it.
    pub work: Mutex<()>,
    pub low_space: AtomicBool,
    /// Cache bytes per title id (`cache::size`), set when that cache can have changed (main.rs `finish`, the soft
    /// drain); their sum is `/api/state` `cache.size`. A title missing here has an unknown size (`soft::queue_sizes`).
    pub cache_sizes: Mutex<HashMap<String, u64>>,
    /// `/api/state` `scan` of the scan loop: ("start" | "scan" | "idle", done, total); "scan" counts only while `busy`.
    pub scan: Mutex<(&'static str, usize, usize)>,
    /// The soft drain while it walks: (titles walked, walked + queued).
    pub check: Mutex<Option<(usize, usize)>>,
    /// Title ids registered by this run or with a built cache; launch::watch overlays only these.
    pub titles: Arc<Mutex<HashSet<String>>>,
    /// Title ids with a live game session (launch::watch); the scan loop pauses while non-empty.
    pub running: Arc<Mutex<HashSet<String>>>,
    rescan: Mutex<bool>,
    wake: Condvar,
}

impl State {
    pub fn new(settings: Settings) -> State {
        State {
            games: Mutex::new(Vec::new()),
            packages: Mutex::new(Vec::new()),
            settings: Mutex::new(settings),
            forced: Mutex::new(HashSet::new()),
            purge: AtomicBool::new(false),
            busy: AtomicBool::new(false),
            scan_off: AtomicBool::new(false),
            waiting: Mutex::new(None),
            work: Mutex::new(()),
            low_space: AtomicBool::new(false),
            cache_sizes: Mutex::new(HashMap::new()),
            scan: Mutex::new(("idle", 0, 0)),
            check: Mutex::new(None),
            titles: Arc::new(Mutex::new(HashSet::new())),
            running: Arc::new(Mutex::new(HashSet::new())),
            rescan: Mutex::new(false),
            wake: Condvar::new(),
        }
    }

    /// Updates the entry of the source at `path` (if still listed).
    pub fn update(&self, path: &Path, f: impl FnOnce(&mut Game)) {
        if let Some(g) = self.games.lk().iter_mut().find(|g| g.src.path == path) {
            f(g);
        }
    }

    /// A title's cache size is unknown again: `soft::queue_sizes` walks it before the next drain.
    pub fn forget_size(&self, tid: &str) {
        self.cache_sizes.lk().remove(tid);
    }

    /// A title's cache size, for the total and its library entry.
    pub fn set_size(&self, tid: &str, size: u64) {
        self.cache_sizes.lk().insert(tid.to_string(), size);
        for g in self.games.lk().iter_mut().filter(|g| g.src.title_id == tid && g.status != "duplicate") {
            g.cache_size = size;
        }
    }

    /// Wakes the scan loop now.
    pub fn wake(&self) {
        *self.rescan.lk() = true;
        self.wake.notify_all();
    }

    /// Blocks until `wake` or `timeout`, then clears the flag.
    pub fn wait(&self, timeout: Duration) {
        let flag = self.rescan.lk();
        let (mut flag, _) = self.wake.wait_timeout_while(flag, timeout, |f| !*f).unwrap_or_else(|e| e.into_inner());
        *flag = false;
    }

    /// A game runs: no scan/build/register/purge until it exits (requests stay queued).
    pub fn paused(&self) -> bool {
        !self.running.lk().is_empty()
    }

    /// paused, minus a running homebrew (a launcher like Playden waits for its new games on the home
    /// screen): the scan loop goes on and only leaves that title alone (main.rs `process`).
    pub fn game_running(&self) -> bool {
        self.running.lk().iter().any(|t| !crate::scan::homebrew(t))
    }

    /// Title ids of the library (duplicates excluded).
    pub fn library(&self) -> Vec<String> {
        let games = self.games.lk();
        games.iter().filter(|g| g.status != "duplicate").map(|g| g.src.title_id.clone()).collect()
    }

    fn source(&self, tid: &str) -> Option<Source> {
        let games = self.games.lk();
        games.iter().find(|g| g.src.title_id == tid && g.status != "duplicate").map(|g| g.src.clone())
    }
}

/// `playgo_off`: the setting's title ids; None while add_emulators is off (no stub at all, so the
/// UI shows no switch).
fn game_json(g: &Game, playgo_off: Option<&[String]>, crash: Option<&crate::crash::Crash>) -> serde_json::Value {
    // An install run through ng is still the console's install to the UI.
    let (kind, packing) = if crate::scan::installed_pkg(&g.src) { ("installed", None) } else { kind_json(g.src.kind) };
    serde_json::json!({
        "title_id": g.src.title_id,
        "title_name": g.src.title_name,
        "version": g.src.version,
        "path": g.src.path.to_string_lossy(),
        "kind": kind,
        "packing": packing,
        "image": g.src.image.as_ref().map(|i| i.to_string_lossy()),
        // A PS4 (CUSA) title.
        "ps4": crate::scan::ps4(&g.src.title_id),
        "drive": g.src.drive,
        "size": g.src.size,
        "status": g.status,
        "error": g.error,
        "cache_size": g.cache_size,
        "cache_built": g.cache_built,
        "backport": g.src.backport.as_ref().map(|b| b.to_string_lossy()),
        // ponytail: reads the game's .ampr on every state poll (a few hundred bytes per game).
        "playgo": playgo_off.and_then(|_| crate::cache::playgo_import(&g.src.title_id)),
        "playgo_off": playgo_off.is_some_and(|l| l.iter().any(|t| *t == g.src.title_id)),
        "crash": crash.map(|c| serde_json::json!({"at": c.at, "process": c.process, "status": c.status})),
    })
}

fn kind_json(kind: Kind) -> (&'static str, Option<&'static str>) {
    match kind {
        Kind::Pkg => ("pkg", None),
        Kind::Folder(Packing::Plain) => ("folder", Some("plain")),
        Kind::Folder(Packing::Zstd) => ("folder", Some("zstd")),
        Kind::Folder(Packing::Lz4) => ("folder", Some("lz4")),
        Kind::Installed => ("installed", None),
        Kind::Ps4Pkg => ("ps4pkg", None),
    }
}

/// One entry per `exclude` path; a path that is not a readable game has nulls.
fn hidden_json(exclude: &[String]) -> Vec<serde_json::Value> {
    exclude.iter().map(|p| match crate::scan::read_source(Path::new(p)) {
        Some(s) => {
            let (kind, packing) = kind_json(s.kind);
            serde_json::json!({"path": p, "title_id": s.title_id, "title_name": s.title_name, "version": s.version,
                "kind": kind, "packing": packing, "image": s.image, "drive": s.drive, "size": s.size})
        }
        None => serde_json::json!({"path": p, "title_id": null, "title_name": null, "version": null,
            "kind": null, "packing": null, "image": null, "drive": null, "size": null}),
    }).collect()
}

/// One row of the Install screen's lists (GET /api/install); `path` is also its id.
#[derive(Debug, PartialEq)]
struct InstallRow<'a> {
    path: &'a Path,
    title_id: &'a str,
    name: &'a str,
    version: &'a str,
    /// game | patch | dlc
    kind: &'static str,
    size: u64,
    drive: &'a str,
    /// The installed copy's version; None when the title is not installed.
    installed_version: Option<&'a str>,
    /// The installed copy is a retail install.
    retail: bool,
    /// The package itself is an official (retail) patch.
    pkg_retail: bool,
}

/// (installable, kept). installable: patch, DLC and PS4 base packages not installed yet; kept: .pkg duplicates
/// of an installed title, and patch/DLC packages already installed. `installed`: title id ->
/// (installed version, retail); `dlc_in(content id)`: the console reports that DLC installed.
/// A patch counts as installed when the installed version (appmeta, which a patch install updates)
/// is not older than its own; one with no version stays installable.
/// ponytail: no `/user/patch/<TID>` read; a patch whose version the installed appmeta does not
/// show stays installable.
fn install_lists<'a>(packages: &'a [Package], duplicates: &'a [Source], installed: &HashMap<&str, (&'a str, bool)>,
    dlc_in: &dyn Fn(&str) -> bool) -> (Vec<InstallRow<'a>>, Vec<InstallRow<'a>>) {
    let row = |path: &'a Path, title_id: &'a str, name: &'a str, version: &'a str, kind, size, drive: &'a str| {
        let have = installed.get(title_id);
        InstallRow { path, title_id, name, version, kind, size, drive, installed_version: have.map(|h| h.0),
            retail: have.is_some_and(|h| h.1), pkg_retail: false }
    };
    let mut kept: Vec<InstallRow> = duplicates.iter()
        .filter(|d| d.kind == Kind::Pkg
            && installed.get(d.title_id.as_str()).is_some_and(|h| !ver_less(h.0, &d.version)))
        .map(|d| row(&d.path, &d.title_id, &d.title_name, &d.version, "game", d.size, &d.drive))
        .collect();
    let mut installable = Vec::new();
    for p in packages {
        let (kind, done) = match p.kind {
            // Only a PS4 base package is pushed here (scan.rs): install-only, kept once installed.
            PkgKind::Base => ("game", base_done(installed, p)),
            PkgKind::Patch => ("patch", !p.version.is_empty()
                && installed.get(p.title_id.as_str()).is_some_and(|h| !ver_less(h.0, &p.version))),
            PkgKind::Dlc => ("dlc", dlc_in(&p.content_id)),
        };
        let mut r = row(&p.path, &p.title_id, &p.title_name, &p.version, kind, p.size, &p.drive);
        r.pkg_retail = p.retail;
        if done { kept.push(r) } else { installable.push(r) }
    }
    (installable, kept)
}

/// A PS4 base package whose title is installed at its version or newer.
fn base_done(installed: &HashMap<&str, (&str, bool)>, p: &Package) -> bool {
    installed.get(p.title_id.as_str()).is_some_and(|h| !ver_less(h.0, &p.version))
}

/// The library card of a PS4 base `.pkg` not installed yet: install-only, never mounted or registered.
fn ps4_pkg_card(p: &Package, have: Option<&(&str, bool)>) -> serde_json::Value {
    serde_json::json!({
        "title_id": p.title_id, "title_name": p.title_name, "version": p.version, "path": p.path.to_string_lossy(),
        "kind": "pkg", "packing": null, "image": null, "ps4": true, "drive": p.drive, "size": p.size,
        "status": "package", "error": null, "cache_size": null, "cache_built": null, "backport": null,
        "playgo": null, "playgo_off": false, "crash": null, "installed": have.is_some(),
        "installed_version": have.map(|h| h.0), "ng_off": null, "ng_forced": false, "retail": false,
        "rebuild_queued": false, "registered": false, "mounted": false, "source_present": true,
        "overlay_off": true, "install_only": true,
    })
}

/// Dotted versions ("01.010"), compared number by number: `a` is older than `b`.
fn ver_less(a: &str, b: &str) -> bool {
    let num = |s: &str| s.split('.').map(|p| p.trim().parse::<u64>().unwrap_or(0)).collect::<Vec<_>>();
    let (mut x, mut y) = (num(a), num(b));
    let n = x.len().max(y.len());
    x.resize(n, 0);
    y.resize(n, 0);
    x < y
}

/// Delete, hide and uninstall refuse the console's own install (register::uninstall would remove it).
fn installed_refusal(src: &Source) -> Option<&'static str> {
    (src.kind == Kind::Installed || crate::scan::installed_pkg(src)).then_some("an installed game: uninstall it from the console's menu")
}

/// `web_ui = "loopback"` in this run, fixed at start.
static LOOPBACK: AtomicBool = AtomicBool::new(false);

/// "all" binds every address, "loopback" 127.0.0.1 only.
fn bind_ip() -> &'static str {
    if LOOPBACK.load(Ordering::Relaxed) { "127.0.0.1" } else { "0.0.0.0" }
}

/// Single instance: asks an older copy to quit (POST /api/quit), then binds PORT; retries 5 s. None: port taken.
// Asked before binding: 0.0.0.0 and 127.0.0.1 listeners can coexist (SO_REUSEADDR). Asked each try:
// it refuses while a scan pass runs.
pub fn take_port(web_ui: &str) -> Option<TcpListener> {
    LOOPBACK.store(web_ui == "loopback", Ordering::Relaxed);
    for _ in 0..20 {
        match TcpStream::connect(("127.0.0.1", PORT)) {
            Ok(mut s) => {
                let _ = s.write_all(b"POST /api/quit HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\n\r\n");
                std::thread::sleep(Duration::from_millis(250));
            }
            Err(_) => {
                if let Ok(l) = TcpListener::bind((bind_ip(), PORT)) {
                    return Some(l);
                }
                std::thread::sleep(Duration::from_millis(250));
            }
        }
    }
    None
}

/// A poisoned lock still holds its data (and panic=abort never poisons): take it, never panic.
trait Lk<T> {
    fn lk(&self) -> MutexGuard<'_, T>;
}
impl<T> Lk<T> for Mutex<T> {
    fn lk(&self) -> MutexGuard<'_, T> {
        self.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Most connections handled at once, both ports together; more are closed at accept. Idle ones end
/// by the read timeout in `handle`.
const MAX_CONNS: usize = 32;
static CONNS: AtomicUsize = AtomicUsize::new(0);

struct ConnGuard;
impl ConnGuard {
    fn take() -> Option<ConnGuard> {
        if CONNS.fetch_add(1, Ordering::AcqRel) >= MAX_CONNS {
            CONNS.fetch_sub(1, Ordering::AcqRel);
            return None;
        }
        Some(ConnGuard)
    }
}
impl Drop for ConnGuard {
    fn drop(&mut self) {
        CONNS.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Connection threads' stack: handlers keep only small arrays on it (SQLite, serde_json, the Files plan's
/// per-folder recursion, image probes); the 2 MiB default reserved 64 MiB at the cap.
const CONN_STACK: usize = 512 << 10;

/// One short-lived thread for `conn`, within MAX_CONNS. A failed spawn drops the closure: the connection
/// closes and the slot frees.
fn spawn_conn(state: &Arc<State>, conn: TcpStream, smp: bool) {
    let port = if smp { SMP_PORT } else { PORT };
    let Some(guard) = ConnGuard::take() else { return };
    // The listeners are non-blocking (poll); `handle` relies on blocking reads with a timeout.
    if let Err(e) = conn.set_nonblocking(false) {
        log!("web: connection on port {port}: blocking mode failed: {e}");
        return;
    }
    let state = state.clone();
    if let Err(e) = std::thread::Builder::new().stack_size(CONN_STACK).spawn(move || {
        let _guard = guard;
        let _ = handle(&state, conn, smp);
    }) {
        log!("web: connection thread on port {port} failed: {e}");
    }
}

/// A non-blocking listener: poll says when to accept, and a connection gone meanwhile only gives WouldBlock.
fn nonblocking(l: TcpListener, port: u16) -> TcpListener {
    if let Err(e) = l.set_nonblocking(true) {
        log!("web: non-blocking listener on port {port} failed: {e}; an accept may wait for the next connection");
    }
    l
}

/// Accepts on PORT (bind_ip) and on 127.0.0.1:SMP_PORT from this one thread (poll on both), one short-lived
/// thread per connection. Once bound, registers the home-screen tile that opens the UI (once, in its own
/// thread). SMP_PORT is busy while ShadowMount+ still runs: bound again every 2 s until it is free, and
/// after an accept error (rest mode, as PORT).
pub fn serve(state: Arc<State>, listener: TcpListener) {
    use std::os::fd::AsRawFd;
    log!("web UI on port {PORT}");
    std::thread::spawn(|| crate::register::register_tile(PORT));
    let mut listener = nonblocking(listener, PORT);
    let (mut smp, mut smp_logged): (Option<TcpListener>, bool) = (None, false);
    // An error or hang-up with nothing to accept: the socket is dead, bind it again.
    let dead = |r: libc::c_short| r & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0;
    // FreeBSD's non-blocking accept says EWOULDBLOCK before it checks a broken listener, while poll
    // keeps reporting POLLIN: that many readable-but-empty wakes in a row count as dead too.
    const EMPTY_WAKES: u32 = 50;
    let mut empty = [0u32; 2];
    loop {
        if smp.is_none() {
            match TcpListener::bind(("127.0.0.1", SMP_PORT)) {
                Ok(l) => {
                    smp_logged = false;
                    log!("ShadowMount+ API on 127.0.0.1:{SMP_PORT}");
                    smp = Some(nonblocking(l, SMP_PORT));
                }
                Err(e) if !smp_logged => {
                    smp_logged = true;
                    log!("web: ShadowMount+ API port {SMP_PORT} busy ({e}); retrying every 2 s");
                }
                Err(_) => {}
            }
        }
        // A negative fd is skipped by poll: SMP_PORT not bound yet, wake in 2 s to try again.
        let fd = |l: &TcpListener| libc::pollfd { fd: l.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        let mut fds = [fd(&listener), smp.as_ref().map_or(libc::pollfd { fd: -1, events: 0, revents: 0 }, fd)];
        let timeout = if smp.is_some() { -1 } else { 2000 };
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout) } < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() != std::io::ErrorKind::Interrupted {
                log!("web: poll on ports {PORT}, {SMP_PORT} failed: {e}");
                std::thread::sleep(Duration::from_secs(1));
            }
            continue;
        }
        if fds[0].revents != 0 {
            let r = listener.accept();
            empty[0] = if matches!(&r, Err(e) if e.kind() == std::io::ErrorKind::WouldBlock) { empty[0] + 1 } else { 0 };
            match r {
                Ok((conn, _)) => spawn_conn(&state, conn, false),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && !dead(fds[0].revents) && empty[0] < EMPTY_WAKES => {}
                Err(e) => {
                    empty[0] = 0;
                    // Rest mode can close the listening socket (#110: after a wake the UI was gone and a
                    // second copy could bind the port). ponytail: any accept error rebinds (a transient one
                    // only drops the backlog); SMP_PORT waits meanwhile (rebind sleeps 1 s per try).
                    log!("web: accept on port {PORT} failed: {e}; binding it again");
                    drop(listener);
                    listener = nonblocking(rebind(&state), PORT);
                    log!("web UI on port {PORT} again");
                }
            }
        }
        if let (Some(l), r) = (&smp, fds[1].revents) {
            if r != 0 {
                let a = l.accept();
                empty[1] = if matches!(&a, Err(e) if e.kind() == std::io::ErrorKind::WouldBlock) { empty[1] + 1 } else { 0 };
                match a {
                    Ok((conn, _)) => spawn_conn(&state, conn, true),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && !dead(r) && empty[1] < EMPTY_WAKES => {}
                    Err(e) => {
                        empty[1] = 0;
                        log!("web: accept on port {SMP_PORT} failed: {e}; binding it again");
                        smp = None;
                    }
                }
            }
        }
    }
}

/// ShadowMount+'s API port, for clients that only know SMP (Playden, RecompStore; #126).
// Loopback only (SMP binds 0.0.0.0): ps5upload on a PC probes it and would see two mounters.
pub const SMP_PORT: u16 = 10101;

/// Whether a request on SMP_PORT is served: only /api/v1 (the UI, /pkg and the native API stay on PORT).
fn smp_request(head: &str) -> bool {
    head.split_whitespace().nth(1).is_some_and(|t| t.starts_with("/api/v1/"))
}

/// Binds PORT again, retrying every second. A newer copy that took the port meanwhile wins: this
/// one quits, unless a game runs (its overlay would stay mounted; /api/quit refuses then too).
fn rebind(state: &State) -> TcpListener {
    let mut logged = false;
    loop {
        std::thread::sleep(Duration::from_secs(1));
        // A newer copy may hold the other address (0.0.0.0 vs 127.0.0.1, take_port): one that
        // answers counts as AddrInUse even if this bind would work.
        let bound = match TcpStream::connect(("127.0.0.1", PORT)) {
            Ok(_) => Err(std::io::Error::from(std::io::ErrorKind::AddrInUse)),
            Err(_) => TcpListener::bind((bind_ip(), PORT)),
        };
        match bound {
            Ok(l) => return l,
            // An install does not keep this copy: its /pkg URL is on PORT, which the other copy now
            // answers (404), and two copies would scan at once. The install fails; its marker left
            // behind means not installed (as a payload killed mid-install).
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && !state.paused() => {
                if crate::install::active() {
                    log!("web: port {PORT} taken by another copy; quitting, the running install fails");
                } else {
                    log!("web: port {PORT} taken by another copy; quitting");
                }
                std::process::exit(0)
            }
            Err(e) if !logged => {
                logged = true;
                log!("web: bind port {PORT} failed: {e}; retrying every second");
            }
            Err(_) => {}
        }
    }
}

struct Reply {
    code: u16,
    ctype: &'static str,
    body: Vec<u8>,
    /// "no-cache" for what the browser's AppCache keeps (page, manifest, images), else "no-store".
    cache: &'static str,
}

fn reply(code: u16, ctype: &'static str, body: impl Into<Vec<u8>>) -> Reply {
    Reply { code, ctype, body: body.into(), cache: "no-store" }
}

/// For the AppCache: revalidated on every load, so a new payload's page replaces the kept one.
fn cached(ctype: &'static str, body: impl Into<Vec<u8>>) -> Reply {
    Reply { cache: "no-cache", ..reply(200, ctype, body) }
}

/// The AppCache manifest: the tile's page opens offline (no payload yet) and starts the saved ELF.
/// Its comment changes with the version and the page, so a new build's page is fetched again.
fn appcache() -> String {
    static HASH: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let hash = HASH.get_or_init(|| ui().into_iter().fold(0xcbf29ce484222325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3)));
    // A 404 entry fails the whole AppCache update: the icon is listed only when the bundle has it.
    let have = cfg!(feature = "self-copy") || Path::new(&format!("{}/icon0.png", crate::BUNDLE)).is_file();
    let icon = if have { "/app-icon.png\n" } else { "" };
    format!("CACHE MANIFEST\n# {} {hash:016x}\nCACHE:\n/\n{icon}NETWORK:\n*\n", env!("CARGO_PKG_VERSION"))
}

fn no_content() -> Reply {
    reply(204, "", "")
}

fn not_found() -> Reply {
    reply(404, "text/plain", "not found")
}

/// A refused request: HTTP code, FreeBSD errno (the /api/v1 `status`) and the text.
#[derive(Debug, PartialEq)]
struct Fail {
    code: u16,
    errno: i32,
    msg: String,
}

fn fail(code: u16, errno: i32, msg: impl Into<String>) -> Fail {
    Fail { code, errno, msg: msg.into() }
}

impl Fail {
    /// The native routes' plain-text answer.
    fn text(self) -> Reply {
        reply(self.code, "text/plain", self.msg)
    }

    /// The /api/v1 answer (SMP API v1 shape).
    fn json(self) -> Reply {
        reply(self.code, "application/json", serde_json::json!({"status": self.errno, "error": self.msg}).to_string())
    }
}

/// A failed config::save as a Fail.
fn save_fail(e: std::io::Error) -> Fail {
    fail(500, e.raw_os_error().unwrap_or(libc::EIO), e.to_string())
}

/// Puts `item` into `list` (`on`) or takes it out; true when the list changed.
fn set_member(list: &mut Vec<String>, item: &str, on: bool) -> bool {
    let had = list.iter().any(|x| x == item);
    if on && !had {
        list.push(item.to_string());
    } else if !on && had {
        list.retain(|x| x != item);
    }
    on != had
}

/// Excludes `entry` (`on`) or includes it, by quer3q's rule (#135): include takes it off `exclude`,
/// then puts it in `include` while an `exclude` entry above it still covers it; exclude takes it
/// off `include`, then puts it in `exclude` while it is still scanned. True when a list changed.
/// Include also drops the `include` entries below `entry` that no longer override an `exclude`
/// entry (none in between), so including a whole folder starts it over: excluding it again later
/// excludes everything in it. Exclude leaves the entries below alone (the most specific one wins).
fn set_excluded(s: &mut Settings, entry: &str, on: bool) -> bool {
    let mut changed = set_member(if on { &mut s.include } else { &mut s.exclude }, entry, false);
    if crate::scan::excluded(Path::new(entry), &s.exclude, &s.include) != on {
        changed |= set_member(if on { &mut s.exclude } else { &mut s.include }, entry, true);
    }
    if !on {
        let below: Vec<String> = s.include.iter()
            .filter(|i| Path::new(i.as_str()).starts_with(entry) && i.as_str() != entry).cloned().collect();
        for i in below {
            let rest: Vec<String> = s.include.iter().filter(|x| **x != i).cloned().collect();
            if !crate::scan::excluded(Path::new(&i), &s.exclude, &rest) {
                s.include = rest;
                changed = true;
            }
        }
    }
    changed
}

/// An `exclude` entry as config.rs stores it: absolute, no trailing `/` (except "/" itself).
fn exclude_entry(path: &str) -> Option<String> {
    // A control character does not survive config.toml's string syntax; a `..` entry never matches a scanned path.
    if !path.starts_with('/') || path.chars().any(char::is_control) || Path::new(path).components().any(|c| c == Component::ParentDir) {
        return None;
    }
    let p = path.trim_end_matches('/');
    Some(if p.is_empty() { "/" } else { p }.to_string())
}

/// Changes the saved settings with `f` (on the file's copy: a scan pass may have put an older copy
/// into state.settings), held under the settings lock so a concurrent change is not lost. When `f`
/// reports a change: saves, applies and wakes the scan loop. Ok(changed); a save error is logged.
fn change_settings(state: &State, what: &str, f: impl FnOnce(&mut Settings) -> bool) -> std::io::Result<bool> {
    let mut cur = state.settings.lk();
    let mut s = config::try_load().inspect_err(|e| log!("{what}: read {}: {e}", config::CONFIG_PATH))?;
    if !f(&mut s) {
        return Ok(false);
    }
    if let Err(e) = config::save(&s) {
        log!("{what}: save {}: {e}", config::CONFIG_PATH);
        return Err(e);
    }
    *cur = s;
    drop(cur);
    state.wake();
    Ok(true)
}

/// One request; `smp`: it came in on SMP_PORT, which answers only /api/v1.
fn handle(state: &Arc<State>, mut conn: TcpStream, smp: bool) -> std::io::Result<()> {
    conn.set_read_timeout(Some(Duration::from_secs(5)))?;
    conn.set_write_timeout(Some(Duration::from_secs(10)))?;
    let loopback = conn.peer_addr().map(|a| a.ip().is_loopback()).unwrap_or(false);
    let r = match read_request(&mut conn)? {
        Ok((head, _)) if smp && !smp_request(&head) => fail(404, libc::ENOENT, "unknown route").json(),
        // The installer fetching the package of the running install (install.rs).
        Ok((head, _)) if loopback && is_pkg_request(&head) => {
            crate::install::serve_conn(conn, &head);
            return Ok(());
        }
        Ok((head, body)) => route(state, &head, &body, loopback),
        Err(code) => reply(code, "text/plain", "bad or too large request"),
    };
    let reason = match r.code {
        200 => "OK",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        404 => "Not Found",
        409 => "Conflict",
        501 => "Not Implemented",
        413 => "Content Too Large",
        431 => "Request Header Fields Too Large",
        _ => "Error",
    };
    let mut head = format!("HTTP/1.1 {} {reason}\r\nConnection: close\r\n", r.code);
    if r.code != 204 {
        head += &format!("Content-Type: {}\r\nContent-Length: {}\r\n", r.ctype, r.body.len());
    }
    head += &format!("Cache-Control: {}\r\n\r\n", r.cache);
    conn.write_all(head.as_bytes())?;
    if r.code != 204 {
        conn.write_all(&r.body)?;
    }
    conn.flush()
}

/// `GET|HEAD /pkg/...`: a request for install.rs `serve_conn`.
fn is_pkg_request(head: &str) -> bool {
    let mut first = head.split_whitespace();
    matches!(first.next(), Some("GET" | "HEAD")) && first.next().is_some_and(|t| t.starts_with("/pkg/"))
}

/// Request line + headers, and the body by Content-Length; Err(status) when the head exceeds
/// MAX_REQUEST (431), the whole request would (413), or Content-Length is not a number (400).
fn read_request(conn: &mut TcpStream) -> std::io::Result<Result<(String, Vec<u8>), u16>> {
    // A whole request in REQUEST_TIME: a client trickling bytes under the read timeout would hold
    // one of MAX_CONNS for minutes.
    const REQUEST_TIME: Duration = Duration::from_secs(10);
    let deadline = std::time::Instant::now() + REQUEST_TIME;
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 2048];
    // (end of the head, end of the body)
    let mut need: Option<(usize, usize)> = None;
    // Where the search for the head's end resumes (no rescan of the whole buffer per read).
    let mut scanned = 0;
    loop {
        if need.is_none() {
            let found = buf[scanned..].windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + scanned);
            scanned = buf.len().saturating_sub(3);
            if let Some(end) = found {
                let head = String::from_utf8_lossy(&buf[..end]).into_owned();
                let len = head.lines().find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim().eq_ignore_ascii_case("content-length").then(|| v.trim().parse::<usize>())
                });
                let len = match len {
                    None => 0,
                    Some(Ok(n)) => n,
                    Some(Err(_)) => return Ok(Err(400)),
                };
                // checked: a huge Content-Length must not wrap (panic=abort would end the payload).
                match (end + 4).checked_add(len) {
                    Some(n) if n <= MAX_REQUEST => need = Some((end, n)),
                    _ => return Ok(Err(413)),
                }
            }
        }
        match need {
            Some((end, n)) if buf.len() >= n => {
                let head = String::from_utf8_lossy(&buf[..end]).into_owned();
                return Ok(Ok((head, buf[end + 4..n].to_vec())));
            }
            None if buf.len() > MAX_REQUEST => return Ok(Err(431)),
            _ => {}
        }
        if std::time::Instant::now() >= deadline {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        let n = conn.read(&mut chunk)?;
        if n == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

fn route(state: &Arc<State>, head: &str, body: &[u8], loopback: bool) -> Reply {
    let mut parts = head.lines().next().unwrap_or("").split(' ');
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    match (method, path) {
        ("GET", "/") => cached(UI_TYPE, ui()),
        ("GET", "/kraken.appcache") => cached("text/cache-manifest", appcache()),
        ("GET", "/app-icon.png") => crate::bundled("icon0.png").map_or_else(not_found, |b| cached("image/png", b)),
        ("GET", "/api/state") => reply(200, "application/json", api_state(state)),
        ("GET", p) if p.starts_with("/api/sizes/") => sizes(state, &p["/api/sizes/".len()..]),
        ("POST", p) if p.starts_with("/api/sizes/") => duplicate_size(state, &p["/api/sizes/".len()..], body),
        ("GET", p) if p.starts_with("/api/report/") => report(state, &p["/api/report/".len()..]),
        ("GET", "/api/hidden") => {
            let exclude = state.settings.lk().exclude.clone();
            reply(200, "application/json", serde_json::Value::from(hidden_json(&exclude)).to_string())
        }
        ("GET", "/api/settings") => {
            let v = config::to_json(&state.settings.lk());
            reply(200, "application/json", v.to_string())
        }
        ("POST", "/api/settings") => post_settings(state, body),
        ("GET", "/api/install") => get_install(state),
        ("POST", "/api/install") => post_install(state, body),
        ("POST", "/api/install/cancel") => {
            if crate::install::cancel() { no_content() } else { reply(404, "text/plain", "no install is running") }
        }
        ("POST", "/api/install/delete-source") => delete_source(state, body),
        ("GET", "/api/ampr") => reply(200, "application/json", crate::ampr_status().to_string()),
        // The UI's "Update now": forced, one attempt, answered when done (one thread per request).
        ("POST", "/api/ampr/update") => match crate::ampr_update(state, true, 1) {
            Ok(m) => reply(200, "text/plain", m),
            Err(e) if e.contains("already running") => reply(409, "text/plain", e),
            Err(e) => reply(502, "text/plain", e),
        },
        ("POST", "/api/self_update") => self_update(state, body),
        // A newer copy taking over the port (loopback, empty body) or the UI's Shut down (body
        // "shutdown", from any host, as Dump Forge's Stop).
        ("POST", "/api/quit") if (loopback || body == b"shutdown") && state.paused() => {
            log!("quit refused: a game is running (its overlay would stay mounted)");
            reply(409, "text/plain", "a game is running")
        }
        ("POST", "/api/quit") if (loopback || body == b"shutdown") && crate::install::active() => {
            log!("quit refused: an install is running or queued");
            reply(409, "text/plain", "an install is running")
        }
        ("POST", "/api/quit") if (loopback || body == b"shutdown") && crate::files::active() => {
            log!("quit refused: a file job is running");
            reply(409, "text/plain", "a file job is running")
        }
        ("POST", "/api/quit") if loopback || body == b"shutdown" => {
            let user = body == b"shutdown";
            // A newer copy waits for the scan pass; the lock is held until exit, so no pass starts meanwhile.
            if !user {
                let Ok(work) = state.work.try_lock() else {
                    return reply(409, "text/plain", "a scan or build is in progress");
                };
                std::mem::forget(work);
            }
            let settings = state.settings.lk().clone();
            let toast = user && settings.notify;
            log!("{}", if user { "shut down from the web UI" } else { "quit requested by a newer copy" });
            // The user's Stop releases our title stacks and images; a newer copy reuses them.
            if user {
                crate::shutdown::release_all(state);
            }
            std::thread::spawn(move || {
                if toast {
                    sys::notify(&crate::i18n::stopped(crate::i18n::lang()));
                }
                // A newer copy's fan thread takes over after this.
                crate::fan::restore_on_stop(&settings);
                std::thread::sleep(Duration::from_millis(200));
                std::process::exit(0)
            });
            no_content()
        }
        ("POST", "/api/rescan") => {
            state.wake();
            no_content()
        }
        ("POST", "/api/scanning") => {
            let off = match body {
                b"on" => false,
                b"off" => true,
                _ => return reply(400, "text/plain", "expected on or off"),
            };
            if state.scan_off.swap(off, Ordering::SeqCst) != off {
                log!("scanning {}", if off { "off (until restart)" } else { "on" });
            }
            state.wake();
            no_content()
        }
        ("POST", "/api/rebuild-all") => {
            let tids = state.library();
            log!("rebuild of all {} games requested", tids.len());
            state.forced.lk().extend(tids);
            state.wake();
            no_content()
        }
        ("POST", p) if p.starts_with("/api/playgo/") => post_playgo(state, &p["/api/playgo/".len()..], body),
        ("POST", p) if p.starts_with("/api/ng/") => post_ng(state, &p["/api/ng/".len()..], body),
        ("POST", p) if p.starts_with("/api/v1/") => v1(state, &p["/api/v1/".len()..], body),
        ("POST", p) if p.starts_with("/api/rebuild/") => rebuild(state, &p["/api/rebuild/".len()..]),
        ("POST", p) if p.starts_with("/api/uninstall/") => uninstall(state, &p["/api/uninstall/".len()..], body),
        ("POST", p) if p.starts_with("/api/delete/") => delete(state, &p["/api/delete/".len()..], body),
        ("POST", p) if p.starts_with("/api/launch/") => launch(state, &p["/api/launch/".len()..]),
        ("POST", p) if p.starts_with("/api/close/") => close(state, &p["/api/close/".len()..]),
        ("GET", "/api/qr") => qr(head),
        // Files tab (src/files.rs): all reachable from the LAN, as the rest of the UI.
        ("POST", "/api/files/list") => files_reply(crate::files::list(&String::from_utf8_lossy(body), &files_guard(state, false)).map(|v| v.to_string())),
        ("POST", "/api/files/mkdir") => files_reply(crate::files::mkdir(&String::from_utf8_lossy(body), &files_guard(state, true)).map(|_| String::new())),
        ("POST", "/api/files/rename") => files_rename(state, body),
        ("POST", "/api/files/job") => files_job(state, body),
        ("GET", "/api/files/job") => reply(200, "application/json", crate::files::status().to_string()),
        ("POST", "/api/files/cancel") => if crate::files::cancel() { no_content() } else { reply(409, "text/plain", "no file job is running") },
        ("GET", "/api/fan") => reply(200, "application/json", crate::fan::status().to_string()),
        ("POST", p) if p.starts_with("/api/hide/") => match uninstall_keep(state, &p["/api/hide/".len()..], Some(body)) {
            Ok(_) => no_content(),
            Err(f) => f.text(),
        },
        ("POST", "/api/unhide") => unhide(state, body),
        ("POST", "/api/files") => files(state, body),
        ("POST", "/api/scanpath") => scanpath(state, body),
        ("POST", "/api/hidden/delete") => delete_hidden(state, body),
        ("POST", "/api/unhide-all") => unhide_all(state),
        ("POST", p) if p.starts_with("/api/backport/delete/") => match delete_backport(state, &p["/api/backport/delete/".len()..]) {
            Ok(()) => no_content(),
            Err(f) => f.text(),
        },
        ("POST", "/api/backports/delete-all") => delete_backports(state),
        ("POST", "/api/eject") => eject(state, body),
        ("GET", "/api/network") => reply(200, "application/json", crate::netfs::store::status_json().to_string()),
        ("POST", "/api/network/save") => network_save(body),
        ("POST", "/api/network/pair") => network_pair(body),
        ("POST", "/api/network/pair/cancel") => {
            crate::netfs::flink::cancel_pair();
            no_content()
        }
        ("POST", "/api/network/forget") => network_forget(body),
        ("POST", "/api/network/refresh") => {
            crate::netfs::store::refresh();
            no_content()
        }
        ("POST", "/api/ntfs/write") => ntfs_write(body),
        ("POST", "/api/purge") => {
            log!("cache purge requested");
            state.purge.store(true, Ordering::SeqCst);
            state.wake();
            no_content()
        }
        ("GET", p) if p.starts_with("/icon/") => image(state, &p["/icon/".len()..], &["icon0.png"]),
        ("GET", p) if p.starts_with("/pic/") => image(state, &p["/pic/".len()..], &["pic0.png", "pic1.png"]),
        // Debug: read a file under /data (logs, klog.txt). Read-only.
        ("GET", p) if p.starts_with("/file/data/") && state.settings.lk().debug => {
            dbg_file(&p["/file".len()..], query)
        }
        _ => not_found(),
    }
}

fn post_settings(state: &Arc<State>, body: &[u8]) -> Reply {
    // Held across the save: a concurrent /api/playgo change is not lost.
    let mut cur = state.settings.lk();
    let file = match config::try_load() {
        Ok(f) => f,
        Err(e) => {
            log!("settings: read {}: {e}; not saved", config::CONFIG_PATH);
            return reply(500, "text/plain", format!("cannot read {}: {e}", config::CONFIG_PATH));
        }
    };
    // The body's keys over the file's: a client with an older copy (another browser, a hand edit)
    // only changes what it sends.
    let parsed = serde_json::from_slice::<serde_json::Value>(body)
        .map_err(|e| format!("settings: {e}"))
        .and_then(|v| {
            let mut m = config::to_json(&file);
            let (Some(mo), Some(vo)) = (m.as_object_mut(), v.as_object()) else { return Err("settings: expected a JSON object".to_string()) };
            mo.extend(vo.iter().map(|(k, x)| (k.clone(), x.clone())));
            Ok((config::from_json(&m)?, v))
        });
    let (mut s, v) = match parsed {
        Ok(s) => s,
        Err(e) => {
            log!("settings rejected: {e}");
            return reply(400, "text/plain", e);
        }
    };
    // Lists the body did not send stay exactly as in the file: from_json would trim their items.
    if v.get("scanpath").is_none() {
        s.scan_paths.clone_from(&file.scan_paths);
    }
    if v.get("exclude").is_none() {
        s.exclude.clone_from(&file.exclude);
    }
    if v.get("include").is_none() {
        s.include.clone_from(&file.include);
    }
    if v.get("playgo_off").is_none() {
        s.playgo_off.clone_from(&file.playgo_off);
    }
    if v.get("ampr_installed_on").is_none() {
        s.ampr_installed_on.clone_from(&file.ampr_installed_on);
    }
    if v.get("ampr_installed_off").is_none() {
        s.ampr_installed_off.clone_from(&file.ampr_installed_off);
    }
    if v.get("ampr_off").is_none() {
        s.ampr_off.clone_from(&file.ampr_off);
    }
    let sent_overlay = v.get("overlay_off").is_some();
    if !sent_overlay {
        s.overlay_off.clone_from(&file.overlay_off);
    }
    if let Some(t) = s.overlay_off.iter().filter(|_| sent_overlay).find(|t| state.source(t).is_some_and(|src| src.kind == Kind::Pkg && !crate::scan::installed_pkg(&src))) {
        log!("settings rejected: {t}: overlay_off for a pkg game");
        return reply(409, "text/plain", format!("{t}: a pkg game needs its overlay"));
    }
    if let Err(e) = config::save(&s) {
        log!("settings: save {}: {e}", config::CONFIG_PATH);
        return reply(500, "text/plain", e.to_string());
    }
    log!("settings saved");
    let rescan = !config::ui_only_change(&cur, &s);
    *cur = s;
    drop(cur);
    if rescan {
        state.wake();
    }
    crate::fan::sync(state);
    no_content()
}

/// POST /api/self_update, body `{"version":"<tag>"}`: downloads the newer release found at start
/// and sends it to elfldr; the new copy then takes over the port. 200 `{}`, else update::install's code.
fn self_update(state: &State, body: &[u8]) -> Reply {
    let v: Option<serde_json::Value> = serde_json::from_slice(body).ok();
    let Some(version) = v.as_ref().and_then(|v| v["version"].as_str()) else {
        return reply(400, "text/plain", "expected {\"version\":\"<tag>\"}");
    };
    // The new copy's quit waits for the pass and take_port gives up after 5 s: install holds off new
    // passes (update::holding) and waits up to a minute for the running one.
    if crate::install::active() {
        return reply(409, "text/plain", "an install is running");
    }
    if crate::files::active() {
        return reply(409, "text/plain", "a file job is running");
    }
    match crate::update::install(version, &|| state.paused() || crate::install::active() || crate::files::active(), &|| state.work.try_lock().is_ok()) {
        Ok(()) => reply(200, "application/json", "{}"),
        Err((code, e)) => reply(code, "text/plain", e),
    }
}

/// POST /api/playgo/<TID>, body `on` or `off`: the bundled PlayGo stub for one game (playgo_off).
fn post_playgo(state: &State, tid: &str, body: &[u8]) -> Reply {
    if !crate::scan::valid_tid(tid) || state.source(tid).is_none() {
        return not_found();
    }
    let off = match body {
        b"on" => false,
        b"off" => true,
        _ => return reply(400, "text/plain", "expected on or off"),
    };
    if let Err(e) = change_settings(state, &format!("{tid}: PlayGo stub"), |s| set_member(&mut s.playgo_off, tid, off)) {
        return reply(500, "text/plain", e.to_string());
    }
    log!("{tid}: PlayGo stub {}", if off { "off" } else { "on" });
    no_content()
}

/// POST /api/ng/<TID>, body `on` or `off`: ampr-emu-ng for one installed game or one plain folder game.
/// Installed: the value of the global `ampr_installed` clears the title's override (it follows the
/// global switch again). Plain folder: `off` puts the title in `ampr_off`, `on` takes it out; refused
/// while `inject_ampr` is off (no folder gets ampr-emu-ng then). zstd/LZ4 folders and pkg games: 409.
fn post_ng(state: &State, tid: &str, body: &[u8]) -> Reply {
    let Some(src) = Some(tid).filter(|t| crate::scan::valid_tid(t)).and_then(|t| state.source(t)) else {
        return not_found();
    };
    let on = match body {
        b"on" => true,
        b"off" => false,
        _ => return reply(400, "text/plain", "expected on or off"),
    };
    if src.kind == Kind::Folder(Packing::Plain) {
        if !state.settings.lk().inject_ampr {
            return reply(409, "text/plain", "inject_ampr is off: no folder game gets ampr-emu-ng");
        }
        return match change_settings(state, &format!("{tid}: ampr-emu-ng"), |s| set_member(&mut s.ampr_off, tid, !on)) {
            Ok(changed) => {
                if changed {
                    log!("{tid}: ampr-emu-ng {}", if on { "on" } else { "off" });
                }
                no_content()
            }
            Err(e) => reply(500, "text/plain", e.to_string()),
        };
    }
    if src.kind != Kind::Installed && !crate::scan::installed_pkg(&src) {
        return reply(409, "text/plain", "not an installed game or a plain folder game");
    }
    if !on && crate::scan::installed_pkg(&src) && crate::scan::own_ampr_known(&src.path) {
        return reply(409, "text/plain", "its package carries its own ampr emulator: it always runs through ampr-emu-ng");
    }
    let r = change_settings(state, &format!("{tid}: ampr-emu-ng"), |s| {
        let differs = on != s.ampr_installed;
        set_member(&mut s.ampr_installed_on, tid, on && differs) | set_member(&mut s.ampr_installed_off, tid, !on && differs)
    });
    match r {
        Ok(changed) => {
            if changed {
                log!("{tid}: ampr-emu-ng {}", if on { "on" } else { "off" });
            }
            no_content()
        }
        Err(e) => reply(500, "text/plain", e.to_string()),
    }
}

/// The fakelib overlay of one title on or off (overlay_off; /api/v1/games/fakelib). Off is refused for
/// a pkg (needs ng's pkg mode). `unlisted`: a title not in the library yet is set too (a launcher sets
/// it before the first scan), else 404. Ok(listed).
fn set_overlay(state: &State, tid: &str, off: bool, unlisted: bool) -> Result<bool, Fail> {
    if !crate::scan::valid_tid(tid) {
        return Err(fail(404, libc::ENOENT, "not found"));
    }
    let src = state.source(tid);
    if src.is_none() && !unlisted {
        return Err(fail(404, libc::ENOENT, "not found"));
    }
    // ponytail: an unlisted title that turns out to be a pkg keeps its overlay anyway (cache.rs
    // overlay_off ignores pkg sources); only a listed pkg is refused here.
    if let Some(src) = src.as_ref().filter(|s| off && s.kind == Kind::Pkg) {
        log!("{tid}: overlay off refused: {} is a pkg (needs ampr-emu-ng's pkg mode)", src.path.display());
        return Err(fail(409, libc::EPERM, "a pkg game needs its overlay (ampr-emu-ng's pkg mode)"));
    }
    if change_settings(state, &format!("{tid}: overlay"), |s| set_member(&mut s.overlay_off, tid, off)).map_err(save_fail)? {
        log!("{tid}: overlay {}{}", if off { "off" } else { "on" }, if src.is_none() { " (not in the library yet)" } else { "" });
    }
    Ok(src.is_some())
}

/// Whether any component of `path` exists as a symlink (a link could point out of /data).
/// ponytail: a swap between this check and the open is not caught; debug-only route.
fn has_symlink(path: &str) -> bool {
    let mut cur = PathBuf::new();
    Path::new(path).components().any(|c| {
        cur.push(c);
        fs::symlink_metadata(&cur).is_ok_and(|m| m.file_type().is_symlink())
    })
}

/// Serves an absolute path under /data (no traversal above /data). Whole file: first 256 KiB as
/// text. With ?off=N&len=M: those bytes (M <= 16 MiB) as octet-stream, read in place, so large
/// files can be pulled in pieces.
fn dbg_file(path: &str, query: &str) -> Reply {
    use std::os::unix::fs::FileExt;
    if path.contains("..") || has_symlink(path) {
        return not_found();
    }
    let arg = |k: &str| {
        query.split('&').find_map(|kv| kv.strip_prefix(k)?.strip_prefix('=')?.parse::<u64>().ok())
    };
    if let (Some(off), Some(len)) = (arg("off"), arg("len")) {
        let Ok(f) = std::fs::File::open(path) else { return not_found() };
        let mut buf = vec![0u8; len.min(16 << 20) as usize];
        let mut n = 0;
        while n < buf.len() {
            match f.read_at(&mut buf[n..], off + n as u64) {
                Ok(0) => break,
                Ok(k) => n += k,
                Err(_) => return not_found(),
            }
        }
        buf.truncate(n);
        return reply(200, "application/octet-stream", buf);
    }
    let mut b = Vec::new();
    match std::fs::File::open(path).and_then(|f| f.take(256 * 1024).read_to_end(&mut b)) {
        Ok(_) => {
            reply(200, "text/plain; charset=utf-8", b)
        }
        Err(_) => not_found(),
    }
}

/// kraken.log lines (with the title id) at the end of a game's report.
const REPORT_LOG_LINES: usize = 40;

/// GET /api/report/<TID>: plain text to paste into an issue; 404 for an invalid or absent library title.
fn report(state: &State, tid: &str) -> Reply {
    if !crate::scan::valid_tid(tid) {
        return not_found();
    }
    let Some(g) = state.games.lk().iter().find(|g| g.src.title_id == tid && g.status != "duplicate").cloned()
    else {
        return not_found();
    };
    let s = state.settings.lk().clone();
    let ampr = crate::ampr_status();
    let crash = crate::crash::load().remove(tid);
    let log = log_tail();
    let log = String::from_utf8_lossy(&log);
    reply(200, "text/plain; charset=utf-8", report_text(&g, &s, &ampr, crash.as_ref(), &log))
}

fn report_text(g: &Game, s: &Settings, ampr: &serde_json::Value, crash: Option<&crate::crash::Crash>, log: &str) -> String {
    let src = &g.src;
    let kind = match src.kind {
        Kind::Pkg => "pkg",
        Kind::Folder(Packing::Plain) => "folder",
        Kind::Folder(Packing::Zstd) => "folder (zstd)",
        Kind::Folder(Packing::Lz4) => "folder (lz4)",
        Kind::Installed => "installed",
        Kind::Ps4Pkg => "ps4 pkg (fake install)",
    };
    let mut ampr = format!("{} {}", ampr["kind"].as_str().unwrap_or("?"), ampr["version"].as_str().unwrap_or("")).trim_end().to_string();
    if src.kind == Kind::Folder(Packing::Plain) && !s.ng_folder(&src.title_id) && s.inject_ampr {
        ampr += " (off for this game: ampr_off)";
    }
    let playgo = if !s.add_emulators { "not added (add_emulators off)" }
        else if s.playgo_off.iter().any(|t| *t == src.title_id) { "off" } else { "on" };
    let crash = crash.map_or("none recorded".to_string(), |c| {
        format!("{} in {}, {} (console dump folder {})", sys::utc(c.at as libc::time_t), c.process, c.status, c.folder)
    });
    let mut out = format!(
        "Kraken Mount {}\nFirmware: (please fill in)\nGame: {} ({}), version {}\nSource: {} ({kind}, {})\n\
         Status: {}{}\nampr-emu-ng: {ampr}\nPlayGo stub: {playgo}\nLast crash: {crash}\n",
        env!("CARGO_PKG_VERSION"), src.title_name, src.title_id, src.version, src.path.display(), src.drive,
        g.status, g.error.as_deref().map_or(String::new(), |e| format!(" ({e})")),
    );
    if let Some(image) = &src.image {
        out += &format!("Image: {}\n", image.display());
    }
    let lines: Vec<&str> = log.lines().filter(|l| l.contains(src.title_id.as_str())).collect();
    out += &format!("\nkraken.log, last {} lines with {}:\n", REPORT_LOG_LINES, src.title_id);
    for l in &lines[lines.len().saturating_sub(REPORT_LOG_LINES)..] {
        out += l;
        out.push('\n');
    }
    out
}

fn api_state(state: &State) -> Vec<u8> {
    let settings = state.settings.lk().clone();
    let playgo_off = settings.add_emulators.then_some(settings.playgo_off.as_slice());
    let overlay_off = &settings.overlay_off;
    let crashes = crate::crash::load();
    // A rebuild asked for but not started yet (the pass picks it up, or a game is running).
    let queued = state.forced.lk().clone();
    // A copy: presence reads app.db, the mount table and the sources without holding the lock.
    let all_games = state.games.lk().clone();
    let installed = installed_map(&all_games);
    let install = install_summary(state, &all_games, &installed);
    let mut games: Vec<_> = all_games.iter().zip(presence(&all_games)).map(|(g, [registered, mounted, present])| {
        let mut v = game_json(g, playgo_off, crashes.get(&g.src.title_id));
        // The title has an installed copy (that row itself, or a Kraken source it beat).
        let have = installed.get(g.src.title_id.as_str());
        v["installed"] = have.is_some().into();
        // The game sheet's ampr-emu-ng switch: installed rows and plain folders (null on the others).
        let installed_row = g.src.kind == Kind::Installed || crate::scan::installed_pkg(&g.src);
        // Its package carries its own ampr emulator: always through ng, the switch locked on.
        let forced = crate::scan::installed_pkg(&g.src) && crate::scan::own_ampr_known(&g.src.path);
        v["ng_forced"] = forced.into();
        // A PS4 title never runs ng (cache.rs overlay_off): no switch.
        v["ng_off"] = if crate::scan::ps4(&g.src.title_id) {
            None
        } else if installed_row {
            Some(!forced && !settings.ng_installed(&g.src.title_id))
        } else if g.src.kind == Kind::Folder(Packing::Plain) && settings.inject_ampr {
            // A plain folder (ampr_off); zstd/LZ4 folders cannot start without it: no switch.
            Some(!settings.ng_folder(&g.src.title_id))
        } else {
            None
        }.into();
        v["installed_version"] = have.map(|h| h.0).into();
        // Only the installed row: the Retail badge is the install's, not a .pkg's.
        v["retail"] = (g.src.kind == Kind::Installed && have.is_some_and(|h| h.1)).into();
        v["rebuild_queued"] = queued.contains(&g.src.title_id).into();
        v["registered"] = registered.into();
        v["mounted"] = mounted.into();
        v["source_present"] = present.into();
        // As cache.rs: a pkg source keeps its fakelib whatever overlay_off says.
        // A PS4 title's overlay is always off (cache.rs), so its PlayGo switch hides too.
        v["overlay_off"] = (g.src.kind != Kind::Pkg && (crate::scan::ps4(&g.src.title_id) || overlay_off.contains(&g.src.title_id))).into();
        v
    }).collect();
    // Only PS4 base packages are Base in `packages` (scan.rs); a card until installed at their version.
    // A package that is a Ps4Pkg game is already a card above.
    games.extend(state.packages.lk().iter().filter(|p| p.kind == PkgKind::Base && !base_done(&installed, p)
        && !all_games.iter().any(|g| g.src.kind == Kind::Ps4Pkg && g.src.path == p.path))
        .map(|p| ps4_pkg_card(p, installed.get(p.title_id.as_str()))));
    let all = storage::drives();
    let mut drives: Vec<_> = all
        .iter()
        .map(|d| serde_json::json!({"mount": d.mount, "label": d.label, "kind": d.kind, "total": d.total, "free": d.free,
            "ejectable": storage::ejectable(&d.mount)}))
        .collect();
    // Network and NTFS drives: after the local ones; `free` and every local-mount use stay on `all`.
    drives.extend(crate::netfs::store::drives().into_iter().map(|mut d| {
        d["ejectable"] = (d["kind"] == "ntfs").into();
        d
    }));
    let free = all.iter().find(|d| d.mount == "/data").map_or(0, |d| d.free);
    let log = log_tail();
    let log = String::from_utf8_lossy(&log);
    let lines: Vec<&str> = log.lines().collect();
    let tail = &lines[lines.len().saturating_sub(LOG_LINES)..];
    let mut running: Vec<String> = state.running.lk().iter().cloned().collect();
    running.sort();
    // A pass wins over the soft drain; "scan" left behind by a pass that ended early counts as idle.
    let (phase, done, total) = match (*state.scan.lk(), *state.check.lk()) {
        (("scan", ..), c) if !state.busy.load(Ordering::SeqCst) => c.map_or(("idle", 0, 0), |(d, t)| ("check", d, t)),
        (("idle", ..), Some((d, t))) => ("check", d, t),
        (s, _) => s,
    };
    let v = serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "update": crate::update::available(),
        "busy": state.busy.load(Ordering::SeqCst),
        "scan": {"phase": phase, "done": done, "total": total},
        "scan_off": state.scan_off.load(Ordering::SeqCst),
        "paused": !running.is_empty(),
        "waiting": *state.waiting.lk(),
        "running": running,
        "games": games,
        "install": install,
        "drives": drives,
        "cache": {
            "path": cache::CACHES,
            "size": state.cache_sizes.lk().values().sum::<u64>(),
            "free": free,
            "low_space": state.low_space.load(Ordering::SeqCst),
            "ampr_present": Path::new(cache::AMPR_DIR).join("libSceAmpr.sprx").is_file(),
        },
        "log": tail,
    });
    v.to_string().into_bytes()
}

/// Per game: [registered, mounted (/system_ex/app/<TID> is a mount point), source present], from
/// one app.db read and one mount table for all of them.
fn presence(games: &[Game]) -> Vec<[bool; 3]> {
    let tids: Vec<&str> = games.iter().map(|g| g.src.title_id.as_str()).collect();
    let registered = register::registered(&tids);
    static FAILED: AtomicBool = AtomicBool::new(false);
    let mounts: HashSet<String> = match mount_table() {
        Ok(m) => {
            FAILED.store(false, Ordering::Relaxed);
            m.into_iter().map(|(on, _, _)| on).collect()
        }
        Err(e) => {
            // Once until it reads again: /api/state polls this every second or two per open UI.
            if !FAILED.swap(true, Ordering::Relaxed) {
                log!("title status: getfsstat: {e}; titles shown as not mounted");
            }
            HashSet::new()
        }
    };
    games.iter().zip(registered).map(|(g, registered)| {
        let (tid, path) = (&g.src.title_id, g.src.path.exists());
        // A fake-installed PS4 title has no /system_ex/app stack.
        if g.src.kind == Kind::Ps4Pkg {
            return [crate::ps4fake::registered(tid), crate::ps4fake::mounted(tid), path];
        }
        [registered, mounts.contains(&format!("/system_ex/app/{tid}")), path]
    }).collect()
}

/// The last LOG_TAIL bytes of kraken.log (sys.rs rotates it at ~4 MiB), from a line start.
fn log_tail() -> Vec<u8> {
    use std::io::{Seek, SeekFrom};
    const LOG_TAIL: u64 = 64 << 10;
    let Ok(mut f) = std::fs::File::open(sys::LOG_PATH) else { return Vec::new() };
    let len = f.metadata().map_or(0, |m| m.len());
    let off = len.saturating_sub(LOG_TAIL);
    let mut b = Vec::new();
    if f.seek(SeekFrom::Start(off)).is_err() || f.take(LOG_TAIL).read_to_end(&mut b).is_err() {
        return Vec::new();
    }
    if off > 0 {
        let cut = b.iter().position(|&c| c == b'\n').map_or(b.len(), |i| i + 1);
        b.drain(..cut);
    }
    b
}

/// The library's installed copies: title id -> (version, retail).
/// ponytail: retail reads 8 bytes of each installed app.pkg on every call (/api/state polls it).
fn installed_map(games: &[Game]) -> HashMap<&str, (&str, bool)> {
    games.iter().filter(|g| (g.src.kind == Kind::Installed || crate::scan::installed_pkg(&g.src)) && g.status != "duplicate").map(|g| {
        let mut head = [0u8; 8];
        let pkg = if g.src.kind == Kind::Installed { g.src.path.join("app.pkg") } else { g.src.path.clone() };
        let retail = match fs::File::open(&pkg).and_then(|mut f| f.read_exact(&mut head)) {
            // A PS4 app.pkg: the signature check, memoized by size and mtime.
            Ok(()) if &head[..4] == b"\x7FCNT" => fs::metadata(&pkg).ok()
                .and_then(|m| crate::scan::pkg_retail(&pkg, m.len(), m.modified().ok()?)).unwrap_or(false),
            Ok(()) => crate::installed::retail_header(&head),
            Err(_) => false,
        };
        (g.src.title_id.as_str(), (g.src.version.as_str(), retail))
    }).collect()
}

/// sceAppInstUtilGetAddcontInstalledStatus of `cid`, remembered for a minute or until the install job
/// records a new result: each call swaps the process credentials (installer.c), and /api/state polls.
/// ponytail: a DLC removed from the console menu still shows as kept for up to a minute.
/// `ask` false: the remembered answer only (false when none), never the native call, which waits
/// behind an install or register's InstallAll on the shared lock. With `ask`, the remembered
/// answer too while such a long call runs (`install::appinst_busy`): no web thread waits on it.
fn dlc_installed(cid: &str, results: &[(String, String)], ask: bool) -> bool {
    /// sceAppInstUtilGetAddcontInstalledStatus: no installed-content record.
    const NOT_FOUND: i32 = 0x80E9_0004_u32 as i32;
    type Memo = (Vec<(String, String)>, HashMap<String, (bool, std::time::Instant)>);
    static MEMO: Mutex<Option<Memo>> = Mutex::new(None);
    {
        let mut memo = MEMO.lock().unwrap_or_else(|e| e.into_inner());
        let (seen, map) = memo.get_or_insert_with(Default::default);
        if seen.as_slice() != results {
            *seen = results.to_vec();
            map.clear();
        }
        let had = map.get(cid);
        if !ask || crate::install::appinst_busy()
            || had.is_some_and(|(_, at)| at.elapsed() < Duration::from_secs(60)) {
            return had.is_some_and(|(on, _)| *on);
        }
    } // MEMO is not held across the native call
    let on = match crate::install::addcont_installed(cid) {
        Ok(on) => on,
        Err(NOT_FOUND) => false,
        Err(rc) => {
            log!("install: DLC {cid}: installed status failed ({:#010x}); listed as not installed", rc as u32);
            false
        }
    };
    let mut memo = MEMO.lock().unwrap_or_else(|e| e.into_inner());
    memo.get_or_insert_with(Default::default).1.insert(cid.to_string(), (on, std::time::Instant::now()));
    on
}

fn row_json(r: &InstallRow) -> serde_json::Value {
    let path = r.path.to_string_lossy();
    serde_json::json!({"id": path, "path": path, "title_id": r.title_id, "name": r.name, "version": r.version,
        "kind": r.kind, "size": r.size, "drive": r.drive, "installed_version": r.installed_version, "retail": r.retail,
        "pkg_retail": r.pkg_retail})
}

/// (installable, kept) of GET /api/install, from the last scan (`games`: State.games). `ask`: see
/// dlc_installed.
fn install_rows(state: &State, games: &[Game], installed: &HashMap<&str, (&str, bool)>,
    results: &[(String, String)], ask: bool) -> (Vec<serde_json::Value>, Vec<serde_json::Value>) {
    let mut packages = state.packages.lk().clone();
    for p in crate::netfs::store::packages() {
        if !packages.iter().any(|q| q.path == p.path) {
            packages.push(p);
        }
    }
    let dups: Vec<Source> = games.iter().filter(|g| g.status == "duplicate").map(|g| g.src.clone()).collect();
    let (can, kept) = install_lists(&packages, &dups, installed, &|cid| dlc_installed(cid, results, ask));
    (can.iter().map(row_json).collect(), kept.iter().map(row_json).collect())
}

fn job_json(j: &crate::install::Job) -> serde_json::Value {
    serde_json::json!({"id": j.id, "title_id": j.title_id, "name": j.name, "kind": j.kind, "done_bytes": j.done_bytes,
        "total_bytes": j.total_bytes, "phase": j.phase, "error": j.error})
}

/// GET /api/install.
fn get_install(state: &State) -> Reply {
    let (current, queue, results) = crate::install::snapshot();
    let games = state.games.lk().clone();
    let (installable, kept) = install_rows(state, &games, &installed_map(&games), &results, true);
    reply(200, "application/json", serde_json::json!({
        "current": current.as_ref().map(job_json),
        "queue": queue.iter().map(|j| j.id.as_str()).collect::<Vec<_>>(),
        "results": results,
        "installable": installable,
        "kept": kept,
    }).to_string())
}

/// The rail item of /api/state: running, percent of the running install, queue + installable + kept.
fn install_summary(state: &State, games: &[Game], installed: &HashMap<&str, (&str, bool)>) -> serde_json::Value {
    let (current, queue, results) = crate::install::snapshot();
    // No native DLC call per /api/state poll: a DLC counts once either way (installable or kept).
    let (can, kept) = install_rows(state, games, installed, &results, false);
    let percent = current.as_ref().filter(|j| j.total_bytes > 0)
        .map(|j| (j.done_bytes.saturating_mul(100) / j.total_bytes).min(100) as u8);
    serde_json::json!({"running": current.is_some(), "percent": percent, "count": queue.len() + can.len() + kept.len()})
}

/// The path a POST body names; Err: 400.
fn body_path(body: &[u8]) -> Result<PathBuf, Reply> {
    match std::str::from_utf8(body).map(str::trim) {
        Ok(p) if !p.is_empty() => Ok(PathBuf::from(p)),
        _ => Err(reply(400, "text/plain", "body: expected the path of a .pkg")),
    }
}

/// POST /api/install, body = a library .pkg game's path (a duplicate too: the update of an installed
/// copy) or a patch/DLC package's path.
fn post_install(state: &State, body: &[u8]) -> Reply {
    let path = match body_path(body) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let text = path.to_string_lossy();
    let virt = crate::netfs::is_virtual(&text);
    if virt && !text.to_ascii_lowercase().ends_with(".pkg") {
        return reply(400, "text/plain", "body: expected the path of a .pkg");
    }
    let game = state.games.lk().iter().find(|g| g.src.path == path).map(|g| g.src.clone());
    let item = match game {
        Some(src) => crate::install::Item::Game(src),
        // A network or NTFS package: classified now, through netfs (its own timeouts).
        None if virt => match crate::scan::package_at(&text) {
            Some(p) => crate::install::Item::Pkg(p),
            None => return reply(404, "text/plain", "not a readable .pkg package"),
        },
        None => match state.packages.lk().iter().find(|p| p.path == path) {
            Some(p) => crate::install::Item::Pkg(p.clone()),
            None => return reply(404, "text/plain", "not a game or package of the last scan"),
        },
    };
    let tid = match &item {
        crate::install::Item::Game(src) => src.title_id.clone(),
        crate::install::Item::Pkg(p) => p.title_id.clone(),
    };
    let uninstalling = UNINSTALLING.lk();
    if uninstalling.as_deref() == Some(tid.as_str()) {
        return reply(409, "text/plain", "the game is being uninstalled");
    }
    if virt && crate::files::writing(Path::new(&path)) {
        return reply(409, "text/plain", "the package is still being copied");
    }
    match crate::install::enqueue(item) {
        Ok(()) => no_content(),
        Err((code, msg)) => {
            log!("install {}: refused: {msg}", path.display());
            reply(code, "text/plain", msg)
        }
    }
}

/// POST /api/install/delete-source, body = the path of a `kept` row: deletes only that .pkg, after
/// /api/delete's path checks. Never uninstalls, never touches the cache.
fn delete_source(state: &State, body: &[u8]) -> Reply {
    let path = match body_path(body) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let Ok(work) = state.work.try_lock() else {
        return reply(409, "text/plain", "a scan or build is in progress; try again in a moment");
    };
    let mut work = Some(work);
    let (current, queue, results) = crate::install::snapshot();
    let id = path.to_string_lossy();
    if current.iter().chain(&queue).any(|j| j.id == id) {
        return reply(409, "text/plain", "the package is queued or installing");
    }
    let games = state.games.lk().clone();
    let (_, kept) = install_rows(state, &games, &installed_map(&games), &results, true);
    let Some(row) = kept.iter().find(|r| r["path"] == *id) else {
        log!("install: delete of {} refused: not a .pkg of an installed title", path.display());
        return reply(409, "text/plain", "not the .pkg of an installed title");
    };
    let tid = row["title_id"].as_str().unwrap_or_default().to_string();
    // A kept DLC row is already its installed status (dlc_installed asked above); it installs
    // regardless of the base game.
    if row["kind"] != "dlc" && !crate::installed::is_installed(&tid) {
        log!("{tid}: delete of {} refused: the title is not installed", path.display());
        return reply(409, "text/plain", "the title is not installed");
    }
    let roots = {
        let settings = state.settings.lk();
        storage::owned_roots(&settings.scan_paths)
    };
    let src = Source { path: path.clone(), kind: Kind::Pkg, title_id: tid.clone(), title_name: String::new(),
        version: String::new(), drive: String::new(), size: 0, backport: None, image: None };
    // A virtual row: install.rs's rule (only inside the storage's packages folder), removed through netfs.
    let virt = crate::netfs::is_virtual(&id);
    // The hold keeps an install or a Files job off the package once the work lock is gone.
    // ponytail: a Files job started on a folder above it during the removal is not stopped; at worst one of the two fails.
    let _hold = match virt.then(|| crate::install::hold_drive(&id)) {
        Some(Err(())) => return reply(409, "text/plain", "the package is queued or installing"),
        h => h,
    };
    if virt && (crate::files::uses(&id) || crate::files::writing(&path)) {
        return reply(409, "text/plain", "a file job is using the package");
    }
    if virt {
        drop(work.take()); // network I/O (stat, remove) must not hold up the scan and builds
    }
    let safe = if virt { crate::install::net_delete_ok(&id) } else { safe_delete_source(&src, &roots).map_err(String::from) };
    if let Err(reason) = safe {
        log!("{tid}: delete of the installed .pkg {} rejected: {reason}", path.display());
        return reply(409, "text/plain", reason);
    }
    let removed = if virt { crate::netfs::remove(&id) } else { fs::remove_file(&path) };
    if let Err(e) = removed {
        log!("{tid}: delete of the installed .pkg {}: {e}", path.display());
        return reply(500, "text/plain", e.to_string());
    }
    log!("{tid}: deleted the installed .pkg {}", path.display());
    state.games.lk().retain(|g| g.src.path != path);
    state.packages.lk().retain(|p| p.path != path);
    state.wake();
    no_content()
}

fn rebuild(state: &State, tid: &str) -> Reply {
    if !crate::scan::valid_tid(tid) || state.source(tid).is_none() {
        return not_found();
    }
    log!("{tid}: rebuild requested");
    state.forced.lk().insert(tid.to_string());
    state.wake();
    no_content()
}

/// POST /api/sizes/<TID>, body = a duplicate row's path: `{game}` of that copy only (the .pkg's length,
/// a folder's du); its DLC, saves and cache are the title's, shown on the library copy.
fn duplicate_size(state: &State, tid: &str, body: &[u8]) -> Reply {
    let Some(dup) = Some(tid).filter(|t| crate::scan::valid_tid(t)).and_then(|t| duplicate(state, t, body)) else {
        return not_found();
    };
    let game = match dup.kind {
        Kind::Folder(_) => cache::du(&dup.path),
        Kind::Pkg | Kind::Ps4Pkg => fs::metadata(&dup.path).map_or(dup.size, |m| m.len()),
        Kind::Installed => dup.size,
    };
    reply(200, "application/json", serde_json::json!({ "game": game }).to_string())
}

fn sizes(state: &State, tid: &str) -> Reply {
    if !crate::scan::valid_tid(tid) {
        return not_found();
    }
    let Some(src) = state.source(tid) else { return not_found() };
    let game = match src.kind {
        Kind::Pkg | Kind::Ps4Pkg => fs::metadata(&src.path).map(|m| m.len()).unwrap_or_else(|e| {
            log!("{tid}: stat {}: {e}", src.path.display());
            src.size
        }),
        Kind::Folder(_) if src.image.is_some() => src.size,
        Kind::Folder(_) => cache::du(&src.path),
        // app.pkg's size, or the ext copy's du (installed::list).
        Kind::Installed => src.size,
    };
    let dlc: u64 = [
        "/user/addcont", "/mnt/ext0/user/addcont", "/mnt/ext0/ps5/user/addcont",
        "/mnt/ext1/user/addcont", "/mnt/ext1/ps5/user/addcont",
    ].iter().map(|root| cache::du(&Path::new(root).join(tid))).sum();
    let family = if tid.starts_with("PPSA") { "savedata_prospero" } else { "savedata" };
    let save = match fs::read_dir("/user/home") {
        Ok(entries) => {
            let mut total = 0;
            let mut failed = false;
            for entry in entries {
                match entry.and_then(|e| Ok((e.file_name(), e.file_type()?, e.path()))) {
                    Ok((name, ty, home)) => {
                        let name = name.to_string_lossy();
                        if ty.is_dir() && name.len() == 8 && name.bytes().all(|b| b.is_ascii_hexdigit()) {
                            total += cache::du(&home.join(family).join(tid));
                        }
                    }
                    Err(e) => {
                        log!("{tid}: read /user/home: {e}");
                        failed = true;
                        break;
                    }
                }
            }
            if failed { None } else { Some(total) }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(0),
        Err(e) => {
            log!("{tid}: read /user/home: {e}");
            None
        }
    };
    reply(200, "application/json", serde_json::json!({
        "game": game, "dlc": dlc, "save": save, "cache": cache::size(tid),
    }).to_string())
}

pub(crate) fn safe_delete_source(src: &Source, roots: &[String]) -> Result<(), &'static str> {
    let path = src.origin();
    if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
        return Err("source path is not a safe absolute path");
    }
    if ["/", "/data", "/user", "/mnt", "/system", "/system_ex"].iter().any(|p| path == Path::new(p))
        || path.parent() == Some(Path::new("/mnt"))
        || storage::drives().iter().any(|d| path == Path::new(&d.mount)) {
        return Err("source path is a protected root");
    }
    // /system_ex/app/<TID> is our title stack: a delete there goes through it into the source and cache.
    if path.starts_with("/system") || path.starts_with("/system_ex") {
        return Err("source path is under a system folder");
    }
    // An installed copy's files (/user/app/<TID>/app.pkg, /mnt/extN/user/app/...), even when a
    // custom scan root lists them as a .pkg duplicate.
    if path.to_string_lossy().contains("/user/app/") {
        return Err("source path belongs to an installed game");
    }
    let roots: Vec<&Path> = roots.iter().map(|r| {
        let trimmed = r.trim_end_matches('/');
        Path::new(if trimmed.is_empty() { "/" } else { trimmed })
    }).collect();
    if roots.iter().any(|root| path == *root || root.starts_with(path)) {
        return Err("source path is a scan root or its parent");
    }
    let Some(root) = roots.iter().filter(|root| path.starts_with(root)).max_by_key(|r| r.as_os_str().len()) else {
        return Err("source path is outside scan roots");
    };
    // No symlink from the scan root down to the source: the path text must be where it lives.
    // ponytail: links above the root are not checked (system paths may be links; the root is the user's choice).
    // ponytail: checked once; a link swapped in before remove_dir_all is not caught (std does not follow it).
    if path.ancestors().skip(1).take_while(|a| a.starts_with(root))
        .any(|a| fs::symlink_metadata(a).map(|m| m.file_type().is_symlink()).unwrap_or(true)) {
        return Err("source path goes through a symlink");
    }
    let meta = fs::symlink_metadata(path).map_err(|_| "source path is missing or inaccessible")?;
    match src.kind {
        Kind::Folder(_) if src.image.is_some() => if meta.is_file() { Ok(()) } else { Err("source image is not a file") },
        Kind::Pkg | Kind::Ps4Pkg if meta.is_file() && path.extension().is_some_and(|e| e.eq_ignore_ascii_case("pkg")) => Ok(()),
        Kind::Folder(_) if meta.is_dir() => Ok(()),
        Kind::Pkg | Kind::Ps4Pkg => Err("source is not a .pkg file"),
        Kind::Folder(_) => Err("source is not a directory"),
        // The console's own install: never deleted or uninstalled from here.
        Kind::Installed => Err("an installed game is not deleted here"),
    }
}

/// What a file change must not touch: the library's sources and mounted folders, image mounts and
/// their images, a queued or running .pkg install.
fn files_guard(state: &State, resolve: bool) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = state.games.lk().iter().filter(|g| g.status != "duplicate")
        .flat_map(|g| [g.src.path.clone(), g.src.origin().to_path_buf()]).collect();
    v.extend(crate::image::mounts().into_iter().flat_map(|(mp, image)| [mp, image]));
    let (current, queue, _) = crate::install::snapshot();
    v.extend(current.iter().chain(&queue).map(|j| PathBuf::from(&j.id)));
    // The caches hold game-written files and are mounted for the titles; the saved copy is what elfldr loads, with its bundle.
    v.extend([crate::cache::CACHES, crate::installed::MARKERS, crate::SELF_COPY, crate::BUNDLE].map(PathBuf::from));
    // files.rs compares paths as text: each also as resolved, so a link above one does not hide it.
    // Not for the listing, which only compares names (and canonicalizing every path per call is slow).
    if !resolve {
        return v;
    }
    let real: Vec<PathBuf> = v.iter().filter_map(|p| p.canonicalize().ok()).filter(|r| !v.contains(r)).collect();
    v.extend(real);
    v
}

/// A files.rs answer: 200 with the JSON (or 204 when empty), else its code and message.
fn files_reply(r: Result<String, crate::files::Fail>) -> Reply {
    match r {
        Ok(s) if s.is_empty() => no_content(),
        Ok(s) => reply(200, "application/json", s),
        Err((code, msg)) => reply(code, "text/plain", msg),
    }
}

/// The JSON body of a files request, or its 400.
fn files_body(body: &[u8]) -> Result<serde_json::Value, Reply> {
    serde_json::from_slice(body).map_err(|_| reply(400, "text/plain", "body: expected JSON"))
}

/// POST /api/files/job, body = {"op": "copy|move|unpack|delete", "from": path, "to": path, "replace": bool}.
fn files_job(state: &Arc<State>, body: &[u8]) -> Reply {
    let b = match files_body(body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let field = |k: &str| b[k].as_str().unwrap_or_default().to_string();
    let replace = b["replace"].as_bool().unwrap_or(false);
    let st = state.clone();
    files_reply(crate::files::start(&field("op"), &field("from"), &field("to"), replace, &files_guard(state, true), move || st.wake()).map(|_| String::new()))
}

/// POST /api/files/rename, body = {"path": path, "name": new name}.
fn files_rename(state: &Arc<State>, body: &[u8]) -> Reply {
    let b = match files_body(body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let field = |k: &str| b[k].as_str().unwrap_or_default().to_string();
    let r = crate::files::rename(&field("path"), &field("name"), &files_guard(state, true));
    if r.is_ok() {
        state.wake();
    }
    files_reply(r.map(|_| String::new()))
}

/// Starts a ready library title, as its home screen tile does.
fn launch(state: &State, tid: &str) -> Reply {
    if !crate::scan::valid_tid(tid) {
        return not_found();
    }
    let status = state.games.lk().iter()
        .find(|g| g.src.title_id == tid && g.status != "duplicate").map(|g| g.status);
    let Some(status) = status else { return not_found() };
    if state.paused() {
        return reply(409, "text/plain", "a game is running");
    }
    if status != "ready" {
        return reply(409, "text/plain", "the game is not ready");
    }
    match sys::launch_app(tid) {
        Ok(()) => no_content(),
        Err(e) => {
            log!("{tid}: launch: {e}");
            reply(502, "text/plain", e)
        }
    }
}

/// The console's LAN address: the source address of a UDP socket connected to a TEST-NET-1 host (a
/// UDP connect sends nothing). None without a route.
fn lan_ip() -> Option<std::net::Ipv4Addr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    match s.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_unspecified() => Some(ip),
        _ => None,
    }
}

/// The request's Host header when it names an IPv4 address other than loopback (a phone or PC opened
/// the page by the console's address).
fn host_ip(head: &str) -> Option<std::net::Ipv4Addr> {
    let host = head.lines().find_map(|l| l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case("host")).map(|(_, v)| v.trim()))?;
    let ip: std::net::Ipv4Addr = host.split(':').next()?.parse().ok()?;
    (!ip.is_loopback() && !ip.is_unspecified()).then_some(ip)
}

/// GET /api/qr: `{url, svg}`, `http://<LAN IP>:8097/` and its QR code (Settings, for a phone); the
/// route's source address, else the request's Host (a LAN without a default gateway); 404 without either.
/// shortcut: opened on the console itself (127.0.0.1) on a LAN without a gateway, no QR; getifaddrs
/// would cover it if that setup matters.
fn qr(head: &str) -> Reply {
    let Some(ip) = lan_ip().or_else(|| host_ip(head)) else { return reply(404, "text/plain", "no address to show") };
    let url = format!("http://{ip}:{PORT}/");
    let code = match qrcode::QrCode::with_error_correction_level(url.as_bytes(), qrcode::EcLevel::L) {
        Ok(c) => c,
        Err(e) => return reply(500, "text/plain", format!("qr: {e}")),
    };
    // ps5-dump-forge qr_svg: a 2-module quiet zone, one path, scaled by CSS.
    let (w, q) = (code.width(), 2);
    let mut d = String::new();
    for (i, c) in code.to_colors().iter().enumerate() {
        if *c == qrcode::Color::Dark {
            d += &format!("M{},{}h1v1h-1z", i % w + q, i / w + q);
        }
    }
    let n = w + 2 * q;
    let svg = format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {n} {n}\" shape-rendering=\"crispEdges\">\
         <rect width=\"{n}\" height=\"{n}\" fill=\"#fff\"/><path fill=\"#000\" d=\"{d}\"/></svg>");
    reply(200, "application/json", serde_json::json!({ "url": url, "svg": svg }).to_string())
}

/// POST /api/close/<TID>: closes the title while the launch watcher has it running (sys::close_app).
fn close(state: &State, tid: &str) -> Reply {
    if !crate::scan::valid_tid(tid) || state.source(tid).is_none() {
        return not_found();
    }
    if !state.running.lk().contains(tid) {
        return reply(409, "text/plain", "the game is not running");
    }
    match sys::close_app(tid) {
        Ok(()) => {
            log!("{tid}: closed from the web UI");
            no_content()
        }
        Err(e) => {
            log!("{tid}: close: {e}");
            reply(502, "text/plain", e)
        }
    }
}

/// The guards of delete and uninstall: `work` (the scan loop holds it while it scans, builds or
/// registers; never wait a build out here), a library title, no game running, the title not building.
fn lock_title<'a>(state: &'a State, tid: &str) -> Result<(std::sync::MutexGuard<'a, ()>, Source), Fail> {
    if !crate::scan::valid_tid(tid) {
        return Err(fail(404, libc::ENOENT, "not found"));
    }
    let Ok(work) = state.work.try_lock() else {
        return Err(fail(409, libc::EBUSY, "a scan or build is in progress; try again in a moment"));
    };
    Ok((work, check_title(state, tid)?))
}

/// lock_title without taking `work` (the caller holds it).
fn check_title(state: &State, tid: &str) -> Result<Source, Fail> {
    let Some(src) = state.source(tid) else { return Err(fail(404, libc::ENOENT, "not found")) };
    if state.paused() || state.running.lk().contains(tid) {
        return Err(fail(409, libc::EBUSY, "a game is running"));
    }
    if state.games.lk().iter().any(|g| g.src.title_id == tid && matches!(g.status, "building" | "checking")) {
        return Err(fail(409, libc::EBUSY, "the game is being built"));
    }
    Ok(src)
}

/// The duplicate row of `tid` whose source path is `path` (the bytes the UI sent).
fn duplicate(state: &State, tid: &str, path: &[u8]) -> Option<Source> {
    state.games.lk().iter()
        .find(|g| g.status == "duplicate" && g.src.title_id == tid && g.src.path.as_os_str().as_encoded_bytes() == path)
        .map(|g| g.src.clone())
}

/// /api/delete of a duplicate: only its source goes (the checks of a library delete). The library
/// copy's registration, mount and cache belong to the title and stay.
fn delete_duplicate(state: &State, tid: &str, dup: &Source) -> Reply {
    if let Some(msg) = installed_refusal(dup) {
        return reply(409, "text/plain", msg);
    }
    let (current, queue, _) = crate::install::snapshot();
    let id = dup.path.to_string_lossy();
    if current.iter().chain(&queue).any(|j| j.id == id) {
        log!("{tid}: delete refused: duplicate {} is queued or installing", dup.path.display());
        return reply(409, "text/plain", "the package is queued or installing; cancel it first");
    }
    let roots = {
        let settings = state.settings.lk();
        storage::owned_roots(&settings.scan_paths)
    };
    if let Err(reason) = safe_delete_source(dup, &roots) {
        log!("{tid}: delete rejected: duplicate {}: {reason}", dup.path.display());
        return reply(409, "text/plain", reason);
    }
    let result = match dup.kind {
        Kind::Folder(_) if dup.image.is_some() => remove_image(dup),
        Kind::Pkg | Kind::Ps4Pkg => fs::remove_file(&dup.path),
        Kind::Folder(_) => fs::remove_dir_all(&dup.path),
        Kind::Installed => return reply(409, "text/plain", "an installed game is not deleted here"),
    };
    if let Err(e) = result {
        // ponytail: a folder remove_dir_all that failed midway leaves a partial duplicate.
        log!("{tid}: delete duplicate {}: {e}", dup.origin().display());
        state.wake();
        return reply(500, "text/plain", e.to_string());
    }
    log!("{tid}: deleted the duplicate {}", dup.origin().display());
    state.games.lk().retain(|g| g.src.path != dup.path);
    state.wake();
    no_content()
}

/// Deletes an image game's image file once its mounts are released (an inner image, a title on it;
/// never forced: busy is an error and the file stays).
fn remove_image(src: &Source) -> std::io::Result<()> {
    let image = src.origin();
    crate::image::release_tree(&crate::image::mount_point(image), &mount_table()?)?;
    fs::remove_file(image)
}

/// The base .pkg of `tid` at `path` among the scan's packages, as a deletable Pkg source.
fn base_pkg(state: &State, tid: &str, path: &str) -> Option<Source> {
    state.packages.lk().iter().find(|p| p.kind == PkgKind::Base && p.title_id == tid && p.path.as_os_str() == path)
        .map(|p| Source { path: p.path.clone(), kind: Kind::Pkg, title_id: tid.to_string(), title_name: String::new(),
            version: String::new(), drive: String::new(), size: 0, backport: None, image: None })
}

/// The title an uninstall runs for: post_install refuses it, so no job can start or be queued after the queue check.
static UNINSTALLING: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// POST /api/uninstall/<TID>: the console's own uninstall of an installed game, then the listed duplicate
/// copies and Kraken's cache of the title go. Every check runs before anything changes.
// ponytail: synchronous, holds the request thread and the AppInst lock for the uninstall's duration.
fn uninstall(state: &State, tid: &str, body: &[u8]) -> Reply {
    let (_work, src) = match lock_title(state, tid) {
        Ok(x) => x,
        Err(f) => return f.text(),
    };
    // Under `work`, so only one uninstall sets it; before the queue check (post_install checks it under this lock).
    *UNINSTALLING.lk() = Some(tid.to_string());
    let r = uninstall_title(state, tid, &src, body);
    *UNINSTALLING.lk() = None;
    r
}

fn uninstall_title(state: &State, tid: &str, src: &Source, body: &[u8]) -> Reply {
    let t = |s: String| reply(409, "text/plain", s);
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) else { return reply(400, "text/plain", "body: expected JSON") };
    let (Some(path), Some(dels)) = (v["path"].as_str(), v["delete"].as_array()) else { return reply(400, "text/plain", "body: expected JSON") };
    let Some(dels) = dels.iter().map(|d| d.as_str()).collect::<Option<Vec<_>>>() else { return reply(400, "text/plain", "body: expected JSON") };
    if installed_refusal(src).is_none() {
        return t("not an installed game".into());
    }
    if path.as_bytes() != src.path.as_os_str().as_encoded_bytes() {
        log!("{tid}: uninstall refused: asked for {path:?}, library source is {}", src.path.display());
        return t("the library changed; reopen the game and try again".into());
    }
    let (current, queue, _) = crate::install::snapshot();
    if crate::install::busy_tid().as_deref() == Some(tid) || current.iter().chain(&queue).any(|j| j.title_id == tid) {
        return t("an install of this game is queued or running".into());
    }
    match register::uninstall_blocked(tid) {
        Ok(false) => {}
        Ok(true) => return t("the console marks this title as not uninstallable".into()),
        Err(e) => {
            log!("{tid}: uninstall refused: app.db: {e}");
            return t(format!("cannot read app.db: {e}"));
        }
    }
    let roots = {
        let settings = state.settings.lk();
        storage::owned_roots(&settings.scan_paths)
    };
    let mut copies = Vec::new();
    for p in &dels {
        // A duplicate row, or the title's base .pkg the scan keeps as a package (a PS4 one: fake-installed once the install goes).
        let Some(dup) = duplicate(state, tid, p.as_bytes()).or_else(|| base_pkg(state, tid, p)) else {
            return t(format!("{p}: not a copy of this game"));
        };
        if let Some(msg) = installed_refusal(&dup) {
            return t(format!("{p}: {msg}"));
        }
        let id = dup.path.to_string_lossy();
        if current.iter().chain(&queue).any(|j| j.id == id) {
            return t(format!("{p}: the package is queued or installing; cancel it first"));
        }
        if let Err(reason) = safe_delete_source(&dup, &roots) {
            log!("{tid}: uninstall rejected: duplicate {p}: {reason}");
            return t(format!("{p}: {reason}"));
        }
        copies.push(dup);
    }
    let dropped = match register::drop_cache_layer(tid) {
        Ok(d) => d,
        Err(e) => {
            log!("{tid}: uninstall refused: cache layer: {e}");
            return t(e.to_string());
        }
    };
    if let Err(e) = register::uninstall(tid) {
        log!("{tid}: uninstall failed: {e}");
        // The game stays: its layer goes back now, not only on a scan pass (scanning may be off).
        if dropped {
            if let Err(e) = register::mount_over_install(tid, &cache::app0(src)) {
                log!("{tid}: cache layer not restored: {e}");
            }
        }
        return reply(500, "text/plain", e.to_string());
    }
    log!("{tid}: uninstalled {}", src.path.display());
    crate::installed::unmark(tid);
    register::forget(tid);
    state.titles.lk().remove(tid);
    let (mut errs, mut gone) = (Vec::new(), Vec::new());
    for dup in &copies {
        let r = match dup.kind {
            Kind::Folder(_) if dup.image.is_some() => remove_image(dup),
            Kind::Pkg | Kind::Ps4Pkg => fs::remove_file(&dup.path),
            Kind::Folder(_) => fs::remove_dir_all(&dup.path),
            Kind::Installed => continue,
        };
        match r {
            Ok(()) => {
                log!("{tid}: deleted the copy {}", dup.origin().display());
                gone.push(dup.path.clone());
            }
            Err(e) => {
                log!("{tid}: delete copy {}: {e}", dup.origin().display());
                errs.push(format!("{}: {e}", dup.origin().display()));
            }
        }
    }
    let cache = cache::dir(tid);
    // Before the delete: one that fails midway is walked again.
    state.forget_size(tid);
    if cache.exists() {
        match fs::remove_dir_all(&cache) {
            Ok(()) => log!("{tid}: deleted the cache {}", cache.display()),
            Err(e) => {
                log!("{tid}: delete cache {}: {e}", cache.display());
                errs.push(format!("{}: {e}", cache.display()));
            }
        }
    }
    // A copy that failed to go stays listed (scanning may be off).
    state.games.lk().retain(|g| g.src.path != src.path && !gone.contains(&g.src.path));
    state.packages.lk().retain(|p| !gone.contains(&p.path));
    state.wake();
    if errs.is_empty() { no_content() } else { reply(500, "text/plain", format!("uninstalled; not deleted: {}", errs.join("; "))) }
}

fn delete(state: &State, tid: &str, body: &[u8]) -> Reply {
    let (_work, src) = match lock_title(state, tid) {
        Ok(x) => x,
        Err(f) => return f.text(),
    };
    if let Some(dup) = duplicate(state, tid, body).filter(|d| d.path != src.path) {
        return delete_duplicate(state, tid, &dup);
    }
    if let Some(msg) = installed_refusal(&src) {
        log!("{tid}: delete refused: {} is the console's install", src.path.display());
        return reply(409, "text/plain", msg);
    }
    // The UI sends the path it showed in the confirmation; a scan may have picked another copy since.
    if body != src.path.as_os_str().as_encoded_bytes() {
        log!("{tid}: delete refused: asked for {:?}, library source is {}", String::from_utf8_lossy(body), src.path.display());
        return reply(409, "text/plain", "the library changed; reopen the game and try again");
    }
    // As delete_source: the install job reads (and serves) a queued or running .pkg.
    // ponytail: a job queued after this check fails at its start on the missing file.
    let (current, queue, _) = crate::install::snapshot();
    let id = src.path.to_string_lossy();
    if current.iter().chain(&queue).any(|j| j.id == id) {
        log!("{tid}: delete refused: {} is queued or installing", src.path.display());
        return reply(409, "text/plain", "the package is queued or installing; cancel it first");
    }
    let roots = {
        let settings = state.settings.lk();
        storage::owned_roots(&settings.scan_paths)
    };
    if let Err(reason) = safe_delete_source(&src, &roots) {
        log!("{tid}: delete rejected {}: {reason}", src.origin().display());
        return reply(409, "text/plain", reason);
    }
    // A fake-installed PS4 title has no /system_ex/app stack: ps4fake::remove unmounts and unregisters it.
    let ps4 = src.kind == Kind::Ps4Pkg;
    if let Err(e) = if ps4 { crate::ps4fake::remove(tid, &state.running.lk().clone()) } else { register::unmount_title(tid) } {
        log!("{tid}: unmount {}: {e}", src.origin().display());
        return reply(409, "text/plain", e.to_string());
    }
    // Source first: if it cannot be removed, the cache (game-written files) and the tile stay.
    let result = match src.kind {
        Kind::Folder(_) if src.image.is_some() => remove_image(&src),
        Kind::Pkg | Kind::Ps4Pkg => fs::remove_file(&src.path),
        Kind::Folder(_) => fs::remove_dir_all(&src.path),
        // Refused by safe_delete_source above.
        Kind::Installed => return reply(409, "text/plain", "an installed game is not deleted here"),
    };
    if let Err(e) = result {
        log!("{tid}: delete source {}: {e}", src.origin().display());
        // Unmounted above: the next pass remounts it (process: register::mount on a registered title).
        // ponytail: a folder remove_dir_all that failed midway leaves a partial source; not restored.
        state.wake();
        return reply(500, "text/plain", e.to_string());
    }
    if let Err(e) = if ps4 { Ok(()) } else { register::uninstall(tid) } {
        // ponytail: the tile may stay; the next scan does not re-register a deleted source.
        log!("{tid}: uninstall {}: {e}", src.origin().display());
    }
    state.titles.lk().remove(tid);
    state.games.lk().retain(|g| g.src.path != src.path);
    state.wake();
    let cache_dir = cache::dir(tid);
    // Before the delete: one that fails midway is walked again.
    state.forget_size(tid);
    if cache_dir.exists() {
        if let Err(e) = fs::remove_dir_all(&cache_dir) {
            log!("{tid}: delete cache {}: {e}", cache_dir.display());
            return reply(500, "text/plain", format!("source deleted; cache not: {e}"));
        }
    }
    log!("{tid}: deleted {}", src.origin().display());
    if state.settings.lk().notify {
        sys::notify(&crate::i18n::deleted(crate::i18n::lang(), &src.title_name));
    }
    no_content()
}

/// /api/v1/manual/remove (`exclude` true) or add: Kraken Mount sees every folder in its scan roots,
/// so removing a manual source means excluding it, adding one includes it again (set_excluded: also
/// under an excluded folder). Idempotent.
fn manual(state: &State, b: &Obj, exclude: bool) -> Result<serde_json::Value, Fail> {
    let path = str_field(b, "path")?;
    let Some(entry) = exclude_entry(path) else {
        return Err(fail(400, libc::EINVAL, "path: expected an absolute path"));
    };
    let what = format!("{} {entry}", if exclude { "exclude" } else { "include" });
    let changed = change_settings(state, &what, |s| set_excluded(s, &entry, exclude))
        .map_err(save_fail)?;
    if changed {
        log!("{entry}: {} the excluded paths from the web API", if exclude { "added to" } else { "removed from" });
    }
    Ok(serde_json::json!({"changed": changed}))
}

/// /api/v1/games/uninstall: off the home screen and unmounted; the source is excluded so the next
/// scan leaves it alone. Never deletes the source or the cache (game-written files stay).
/// `expect`: the source path the UI showed (/api/hide); empty = any.
fn uninstall_keep(state: &State, tid: &str, expect: Option<&[u8]>) -> Result<serde_json::Value, Fail> {
    let (_work, src) = lock_title(state, tid)?;
    let path = src.origin().to_string_lossy().into_owned();
    // /api/hide of a duplicate: only its path joins `exclude`; the library copy stays registered.
    if let Some(dup) = expect.and_then(|b| duplicate(state, tid, b)).filter(|d| d.path != src.path) {
        // An installed copy ignores `exclude` (scan claims installs first): nothing to hide.
        if let Some(msg) = installed_refusal(&dup) {
            return Err(fail(409, libc::EPERM, msg));
        }
        let Some(entry) = exclude_entry(&dup.origin().to_string_lossy()) else {
            return Err(fail(409, libc::EINVAL, "the source path is not absolute"));
        };
        change_settings(state, &format!("{tid}: exclude {entry}"), |s| set_member(&mut s.exclude, &entry, true)).map_err(save_fail)?;
        state.games.lk().retain(|g| g.src.path != dup.path);
        log!("{tid}: hid the duplicate {}", dup.origin().display());
        return Ok(serde_json::json!({}));
    }
    if let Some(msg) = installed_refusal(&src) {
        log!("{tid}: uninstall refused: {path} is the console's install");
        return Err(fail(409, libc::EPERM, msg));
    }
    if let Some(b) = expect.filter(|b| !b.is_empty() && *b != src.path.as_os_str().as_encoded_bytes()) {
        log!("{tid}: hide refused: asked for {:?}, library source is {path}", String::from_utf8_lossy(b));
        return Err(fail(409, libc::EBUSY, "the library changed; reopen the game and try again"));
    }
    // As auto-remove: an installed copy of this title id (or one we did not stage) is never uninstalled.
    // Hide of a title never staged (first build failed or pending) only excludes it.
    let ps4 = src.kind == Kind::Ps4Pkg;
    let staged = match register::is_ours(tid) {
        _ if ps4 => false,
        Ok(()) => true,
        Err(p) if expect.is_some() && p == Path::new("/user/app").join(tid) => false,
        Err(p) => {
            log!("{tid}: uninstall refused: {} is not a Kraken Mount registration", p.display());
            return Err(fail(409, libc::EPERM, format!("{} is not a Kraken Mount registration", p.display())));
        }
    };
    // Never staged: a mount at /system_ex/app/<TID> is not ours to take down.
    // A fake-installed PS4 title: ps4fake::remove (unmount + uninstall + hold dir) instead of the /system_ex/app stack.
    if let Err(e) = if ps4 { crate::ps4fake::remove(tid, &state.running.lk().clone()) } else if staged { register::unmount_title(tid) } else { Ok(()) } {
        log!("{tid}: unmount {path}: {e}");
        return Err(fail(409, libc::EBUSY, e.to_string()));
    }
    // A removed fake install's footprint is gone.
    state.forget_size(tid);
    // ponytail: a non-UTF-8 source path is excluded by its lossy text, which then matches nothing.
    let Some(entry) = exclude_entry(&path) else {
        log!("{tid}: uninstall refused: {path} is not an absolute path");
        state.wake();
        return Err(fail(409, libc::EINVAL, "the source path is not absolute"));
    };
    // Every copy of the title (duplicates too): otherwise the next scan picks a duplicate as the
    // winner and registers the title again.
    // ponytail: only the listed copies; one still being copied (scan's `unstable`) is not known here.
    let mut entries = vec![entry];
    let others: Vec<PathBuf> = state.games.lk().iter()
        .filter(|g| g.src.title_id == tid && g.src.path != src.path).map(|g| g.src.origin().to_path_buf()).collect();
    for p in &others {
        match exclude_entry(&p.to_string_lossy()) {
            Some(e) if !entries.contains(&e) => entries.push(e),
            Some(_) => {}
            None => log!("{tid}: duplicate {} is not an absolute path: not excluded", p.display()),
        }
    }
    let what = format!("{tid}: exclude {}", entries.join(", "));
    // Excluded first, so a failed save leaves the title registered and untouched (the next pass
    // remounts it); a failed uninstall takes back what this call added, so the next pass remounts
    // the title that is still on the home screen and the caller can retry.
    let mut added = Vec::new();
    let change = change_settings(state, &what, |s| {
        added = entries.iter().filter(|e| set_member(&mut s.exclude, e, true)).cloned().collect();
        !added.is_empty()
    });
    if let Err(e) = change {
        state.wake();
        return Err(save_fail(e));
    }
    if let Err(e) = if staged { register::uninstall(tid) } else { Ok(()) } {
        log!("{tid}: uninstall {path}: {e}");
        let mut msg = e.to_string();
        let undo = |s: &mut Settings| added.iter().fold(false, |c, e| set_member(&mut s.exclude, e, false) | c);
        if !added.is_empty() && change_settings(state, &what, undo).is_err() {
            msg += &format!("; {} stay excluded (config save failed): take them off with manual/add", added.join(", "));
        }
        state.wake();
        return Err(fail(500, libc::EIO, msg));
    }
    register::forget(tid);
    state.titles.lk().remove(tid);
    state.games.lk().retain(|g| g.src.title_id != tid);
    state.wake();
    log!("{tid}: uninstalled from the web API, {path} kept and excluded");
    Ok(serde_json::json!({}))
}

/// POST /api/hidden/delete, body = an `exclude` path that is a readable game (scan::read_source): its
/// source is deleted (the checks of a library delete: `work` free, its title not running, not queued
/// or installing, `safe_delete_source`), then the path leaves `exclude`. The title's cache stays (Purge).
fn delete_hidden(state: &State, body: &[u8]) -> Reply {
    let Ok(path) = std::str::from_utf8(body) else { return reply(400, "text/plain", "path: expected UTF-8") };
    if !state.settings.lk().exclude.iter().any(|e| e == path) {
        return reply(404, "text/plain", "not hidden");
    }
    let Some(src) = crate::scan::read_source(Path::new(path)) else {
        return reply(409, "text/plain", "not a game Kraken Mount can read");
    };
    let Ok(_work) = state.work.try_lock() else {
        return reply(409, "text/plain", "a scan or build is in progress; try again in a moment");
    };
    let tid = src.title_id.clone();
    // As check_title: paused covers a game that is starting, before the watcher lists it as running.
    if state.paused() || state.running.lk().contains(&tid) {
        return reply(409, "text/plain", "a game is running");
    }
    let (current, queue, _) = crate::install::snapshot();
    if current.iter().chain(&queue).any(|j| j.id == path) {
        return reply(409, "text/plain", "the package is queued or installing; cancel it first");
    }
    let roots = {
        let settings = state.settings.lk();
        storage::owned_roots(&settings.scan_paths)
    };
    if let Err(reason) = safe_delete_source(&src, &roots) {
        log!("{tid}: delete rejected: hidden {path}: {reason}");
        return reply(409, "text/plain", reason);
    }
    // A source hidden by hand (manual/remove, config) stays registered: as /api/delete, its home-screen
    // entry goes too when this path is the registered source and the registration is ours.
    // An image's registered source is the game folder in its mount (image::holds).
    let registered = cache::stamp_source(&tid).is_some_and(|s| if src.image.is_some() {
        crate::image::holds(Path::new(path), Path::new(&s))
    } else {
        s == path
    }) && register::is_ours(&tid).is_ok();
    if src.kind == Kind::Ps4Pkg && cache::stamp_source(&tid).is_some_and(|s| s == path) {
        if let Err(e) = crate::ps4fake::remove(&tid, &state.running.lk().clone()) {
            log!("{tid}: delete hidden {path}: remove: {e}");
            return reply(409, "text/plain", e.to_string());
        }
        state.forget_size(&tid);
    }
    if registered {
        if let Err(e) = register::unmount_title(&tid) {
            log!("{tid}: delete hidden {path}: unmount: {e}");
            return reply(409, "text/plain", e.to_string());
        }
    }
    let result = match src.kind {
        Kind::Folder(_) if src.image.is_some() => remove_image(&src),
        Kind::Pkg | Kind::Ps4Pkg => fs::remove_file(path),
        Kind::Folder(_) => fs::remove_dir_all(path),
        Kind::Installed => return reply(409, "text/plain", "an installed game is not deleted here"),
    };
    if let Err(e) = result {
        // ponytail: a folder remove_dir_all that failed midway leaves a partial source (still hidden).
        log!("{tid}: delete hidden {path}: {e}");
        // Still registered: mounted again (an excluded source is not remounted by the scan). shortcut: no backport layer.
        // ponytail: an image's mounts are already released here, so its remount fails (logged); Unhide mounts it again.
        if registered {
            if let Err(m) = register::mount(&tid, &cache::app0(&src), None) {
                log!("{tid}: delete hidden {path}: remount: {m}");
            }
        }
        return reply(500, "text/plain", e.to_string());
    }
    log!("{tid}: deleted the hidden {path}");
    if registered {
        if let Err(e) = register::uninstall(&tid) {
            log!("{tid}: uninstall after deleting the hidden {path}: {e}");
        }
        register::forget(&tid);
        state.titles.lk().remove(&tid);
    }
    if let Err(e) = change_settings(state, &format!("{tid}: unexclude {path}"), |s| set_member(&mut s.exclude, path, false)) {
        return reply(500, "text/plain", format!("deleted; still listed as hidden: {e}"));
    }
    no_content()
}


/// POST /api/files, body = a folder (empty = the scan roots that exist): the Scan rules listing
/// (dump-forge list_dir), each entry with `excluded` and `included` (its own include entry overrides).
/// ponytail: a link keeps its own path (the one the scan and `exclude` see), not its target's; a
/// truncated listing is the first 10,000 the folder yields, sorted, not the first 10,000 by name.
fn files(state: &State, body: &[u8]) -> Reply {
    let Ok(path) = std::str::from_utf8(body) else { return reply(400, "text/plain", "path: expected UTF-8") };
    let (exclude, include, roots) = {
        let s = state.settings.lk();
        (s.exclude.clone(), s.include.clone(), storage::scan_roots(&s.scan_paths))
    };
    let excluded = |p: &Path| crate::scan::excluded(p, &exclude, &include);
    // `included`: the entry is an `include` entry that overrides an `exclude` entry above it (scanned
    // now, skipped without that entry). An entry that changes nothing is not marked.
    let included = |p: &Path| include.iter().any(|i| Path::new(i) == p) && !excluded(p) && {
        let rest: Vec<String> = include.iter().filter(|i| Path::new(i.as_str()) != p).cloned().collect();
        crate::scan::excluded(p, &exclude, &rest)
    };
    if path.is_empty() {
        let entries: Vec<_> = roots.iter().filter(|r| Path::new(r).is_dir())
            .map(|r| serde_json::json!({"name": r, "path": r, "dir": true, "size": null, "link": false,
                "excluded": excluded(Path::new(r)), "included": included(Path::new(r))}))
            .collect();
        return reply(200, "application/json", serde_json::json!({"path": null, "parent": null, "entries": entries, "truncated": false}).to_string());
    }
    let Some(dir) = exclude_entry(path) else { return reply(400, "text/plain", "path: expected an absolute path") };
    let dir = PathBuf::from(dir);
    let read = match fs::read_dir(&dir) {
        Ok(read) => read,
        Err(e) => return reply(if e.kind() == std::io::ErrorKind::NotFound { 404 } else { 500 }, "text/plain", e.to_string()),
    };
    let (mut entries, mut truncated) = (Vec::new(), false);
    for entry in read.flatten() {
        let Ok(name) = entry.file_name().into_string() else { continue };
        if entries.len() == crate::files::LIST_MAX {
            truncated = true;
            break;
        }
        let full = dir.join(&name);
        let link = entry.file_type().is_ok_and(|t| t.is_symlink());
        // A link: what it points at is a folder or has the size; a dangling one: the link itself.
        let Ok(meta) = fs::metadata(&full).or_else(|_| entry.metadata()) else { continue };
        entries.push((name, full, meta.is_dir(), meta.len(), link));
    }
    entries.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
    let entries: Vec<_> = entries.into_iter().map(|(name, full, is_dir, len, link)| serde_json::json!({
        "name": name, "path": full.to_string_lossy(), "dir": is_dir, "size": (!is_dir).then_some(len), "link": link,
        "excluded": excluded(&full), "included": included(&full),
    })).collect();
    let parent = dir.parent().map(|p| p.to_string_lossy().into_owned());
    reply(200, "application/json", serde_json::json!({"path": dir.to_string_lossy(), "parent": parent, "entries": entries,
        "truncated": truncated}).to_string())
}

/// POST /api/scanpath `{path, on}` -> 204: adds or removes `path` in the scan paths (the Scan rules view).
/// Edits the effective list (every default root when `scan_paths` is empty, so later drives stay scanned). 404 when an added path is not a
/// folder, 409 when a remove would leave no root to show; idempotent.
fn scanpath(state: &State, body: &[u8]) -> Reply {
    let Ok(b) = serde_json::from_slice::<Obj>(body) else { return reply(400, "text/plain", "expected a JSON object") };
    let (Some(path), Some(on)) = (b.get("path").and_then(|v| v.as_str()).and_then(exclude_entry), b.get("on").and_then(|v| v.as_bool())) else {
        return reply(400, "text/plain", "expected {path: an absolute path, on: bool}");
    };
    if on && (Path::new(&path).starts_with("/system") || Path::new(&path).starts_with("/system_ex")) {
        return reply(400, "text/plain", "system folders are not scanned");
    }
    if on && !Path::new(&path).is_dir() {
        return reply(404, "text/plain", "not a folder");
    }
    let mut last = false;
    let r = change_settings(state, &format!("scan path {path}"), |s| {
        let mut list = storage::owned_roots(&s.scan_paths);
        let changed = set_member(&mut list, &path, on);
        // An empty list means the defaults again, so it is refused too.
        if changed && !on && (list.is_empty() || !storage::scan_roots(&list).iter().any(|r| Path::new(r).is_dir())) {
            last = true;
            return false;
        }
        s.scan_paths = list;
        changed
    });
    match r {
        _ if last => reply(409, "text/plain", "the last scan path"),
        Ok(changed) => {
            if changed {
                log!("{path}: {} the scan paths from the web UI", if on { "added to" } else { "removed from" });
            }
            no_content()
        }
        Err(e) => save_fail(e).text(),
    }
}

/// POST /api/unhide, body = an `exclude` path: as /api/v1/manual/add; 404 when it was not excluded.
fn unhide(state: &State, body: &[u8]) -> Reply {
    let Ok(path) = std::str::from_utf8(body) else { return reply(400, "text/plain", "path: expected UTF-8") };
    let b = Obj::from_iter([("path".to_string(), path.into())]);
    match manual(state, &b, false) {
        Ok(v) if v["changed"] == true => no_content(),
        Ok(_) => reply(404, "text/plain", "not hidden"),
        Err(f) => f.text(),
    }
}

fn unhide_all(state: &State) -> Reply {
    let mut n = 0;
    let r = change_settings(state, "unhide all", |s| {
        n = s.exclude.len();
        s.exclude.clear();
        n > 0
    });
    match r {
        Ok(true) => {
            log!("{n} paths removed from the excluded paths from the web UI");
            no_content()
        }
        Ok(false) => reply(404, "text/plain", "not hidden"),
        Err(e) => save_fail(e).text(),
    }
}

/// The only dir delete_backport removes: `<TID>*` in a `backports` dir.
fn backport_ok(tid: &str, target: &Path) -> Result<(), &'static str> {
    if !target.is_absolute() || target.components().any(|c| !matches!(c, Component::RootDir | Component::Normal(_))) {
        return Err("backport path is not a safe absolute path");
    }
    let in_backports = target.parent().and_then(Path::file_name).is_some_and(|n| n.eq_ignore_ascii_case("backports"));
    if !in_backports || !target.file_name().is_some_and(|n| n.to_string_lossy().starts_with(tid)) {
        return Err("backport path is not backports/<TID>*");
    }
    Ok(())
}

/// POST /api/backport/delete/<TID>: deletes the scan's backport dir of the title, then queues a
/// rebuild. A folder game's stack is redone without the unionfs first (busy: nothing deleted).
fn delete_backport(state: &State, tid: &str) -> Result<(), Fail> {
    let (_work, src) = lock_title(state, tid)?;
    delete_backport_locked(state, tid, src)
}

fn delete_backport_locked(state: &State, tid: &str, src: Source) -> Result<(), Fail> {
    let Some(bp) = src.backport.clone() else { return Err(fail(404, libc::ENOENT, "no backport")) };
    let not_dir = |p: &Path| fs::symlink_metadata(p).map_or(true, |m| !m.is_dir());
    let checked = backport_ok(tid, &bp)
        .and_then(|()| if not_dir(&bp) || bp.parent().is_some_and(not_dir) { Err("backport is missing or a symlink") } else { Ok(()) });
    if let Err(reason) = checked {
        log!("{tid}: backport delete rejected {}: {reason}", bp.display());
        return Err(fail(409, libc::EPERM, reason));
    }
    if crate::launch::backport_in_use(&bp) {
        log!("{tid}: backport delete {}: redirects into a sandbox still read from it", bp.display());
        return Err(fail(409, libc::EBUSY, "backport redirects still active"));
    }
    if matches!(src.kind, Kind::Folder(_)) {
        if let Err(e) = register::drop_backport(tid, &cache::app0(&src)) {
            log!("{tid}: backport delete {}: {e}", bp.display());
            state.wake();
            return Err(fail(409, libc::EBUSY, e.to_string()));
        }
    }
    if let Err(e) = fs::remove_dir_all(&bp) {
        // ponytail: a remove that failed midway leaves a partial backport; the next pass uses what is left.
        log!("{tid}: delete backport {}: {e}", bp.display());
        state.wake();
        return Err(fail(500, e.raw_os_error().unwrap_or(libc::EIO), e.to_string()));
    }
    state.update(&src.path, |g| g.src.backport = None);
    state.forced.lk().insert(tid.to_string());
    state.wake();
    log!("{tid}: backport {} deleted; rebuild queued", bp.display());
    Ok(())
}

/// POST /api/backports/delete-all: delete_backport per library title with one; failures as
/// "<TID>: <reason>" lines.
fn delete_backports(state: &State) -> Reply {
    let tids: Vec<String> = state.games.lk().iter()
        .filter(|g| g.status != "duplicate" && g.src.backport.is_some()).map(|g| g.src.title_id.clone()).collect();
    if tids.is_empty() {
        return reply(404, "text/plain", "no backport");
    }
    // Held for all titles: each delete wakes the scan loop, which would take it in between.
    let Ok(_work) = state.work.try_lock() else {
        return reply(409, "text/plain", "a scan or build is in progress; try again in a moment");
    };
    let failed: Vec<(u16, String)> = tids.iter()
        .filter_map(|t| check_title(state, t).and_then(|src| delete_backport_locked(state, t, src)).err()
            .map(|f| (f.code, format!("{t}: {}", f.msg))))
        .collect();
    match failed.iter().map(|(c, _)| *c).max() {
        None => no_content(),
        Some(code) => reply(code, "text/plain", failed.into_iter().map(|(_, m)| m).collect::<Vec<_>>().join("\n")),
    }
}

type Obj = serde_json::Map<String, serde_json::Value>;

/// An /api/v1 request body: one JSON object; an empty body is {}.
fn v1_body(body: &[u8]) -> Result<Obj, Fail> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(Obj::new());
    }
    match serde_json::from_slice(body) {
        Ok(serde_json::Value::Object(o)) => Ok(o),
        Ok(_) => Err(fail(400, libc::EINVAL, "expected a JSON object")),
        Err(e) => Err(fail(400, libc::EINVAL, format!("bad JSON: {e}"))),
    }
}

fn str_field<'a>(b: &'a Obj, key: &str) -> Result<&'a str, Fail> {
    b.get(key).and_then(|v| v.as_str()).ok_or_else(|| fail(400, libc::EINVAL, format!("{key}: expected a string")))
}

/// /api/v1/games/fakelib: true = overlay off. `mode` ("disabled", "full" or "default"; "emulators"
/// is not supported) wins over `ignore_global_fakelib` (true = off).
fn fakelib_off(b: &Obj) -> Result<bool, Fail> {
    match (b.get("mode"), b.get("ignore_global_fakelib")) {
        (Some(m), _) => match m.as_str() {
            Some("disabled") => Ok(true),
            Some("full" | "default") => Ok(false),
            Some("emulators") => Err(fail(501, libc::ENOTSUP, "mode emulators is not supported")),
            _ => Err(fail(400, libc::EINVAL, "mode: expected full, default or disabled")),
        },
        (None, Some(v)) => v.as_bool().ok_or_else(|| fail(400, libc::EINVAL, "ignore_global_fakelib: expected a boolean")),
        (None, None) => Err(fail(400, libc::EINVAL, "expected mode or ignore_global_fakelib")),
    }
}

/// POST /api/v1/<route>: the ShadowMount+ API v1 subset Playden calls (DESIGN.md "Web API").
fn v1(state: &State, route: &str, body: &[u8]) -> Reply {
    use serde_json::json;
    let r = v1_body(body).and_then(|b| match route {
        "version" => Ok(json!({
            "api_version": 1,
            "kraken_mount_version": env!("CARGO_PKG_VERSION"),
            "capabilities": ["list_games", "add_manual_source", "remove_manual_source", "uninstall_game", "rescan", "fakelib",
                "fakelib_unlisted", "reregister_missing", "game_info"],
        })),
        "games" => Ok(v1_games(state)),
        "games/info" => v1_game_info(state, str_field(&b, "title_id")?),
        "scan" => {
            state.wake();
            Ok(json!({}))
        }
        "manual/add" => manual(state, &b, false),
        "manual/remove" => manual(state, &b, true),
        "games/uninstall" => uninstall_keep(state, str_field(&b, "title_id")?, None),
        "games/fakelib" => {
            let tid = str_field(&b, "title_id")?;
            let off = fakelib_off(&b)?;
            let listed = set_overlay(state, tid, off, true)?;
            Ok(json!({"fakelib_mode": if off { "disabled" } else { "full" }, "saved": true, "applies_on_next_launch": true,
                "listed": listed}))
        }
        _ => Err(fail(404, libc::ENOENT, "unknown route")),
    });
    match r {
        Ok(mut v) => {
            v["status"] = 0.into();
            reply(200, "application/json", v.to_string())
        }
        Err(f) => f.json(),
    }
}

/// Library titles (no duplicates) in SMP's games shape.
fn v1_games(state: &State) -> serde_json::Value {
    let games: Vec<Game> = state.games.lk().iter().filter(|g| g.status != "duplicate").cloned().collect();
    let overlay_off = state.settings.lk().overlay_off.clone();
    let list: Vec<_> = games.iter().zip(presence(&games)).map(|(g, flags)| v1_game(g, flags, &overlay_off)).collect();
    serde_json::json!({"count": list.len(), "games": list})
}

/// games/info: one library title's games entry, at the top level as SMP answers it (its `status` is
/// then the API's 0); 404 ENOENT when the title is not in the library.
fn v1_game_info(state: &State, tid: &str) -> Result<serde_json::Value, Fail> {
    let game = state.games.lk().iter().find(|g| g.src.title_id == tid && g.status != "duplicate").cloned();
    let Some(g) = game else { return Err(fail(404, libc::ENOENT, "title not in the library")) };
    let overlay_off = state.settings.lk().overlay_off.clone();
    let flags = presence(std::slice::from_ref(&g))[0];
    Ok(v1_game(&g, flags, &overlay_off))
}

/// A title's entry in SMP's games shape.
fn v1_game(g: &Game, [registered, mounted, present]: [bool; 3], overlay_off: &[String]) -> serde_json::Value {
    let path = g.src.origin().to_string_lossy();
    let folder = matches!(g.src.kind, Kind::Folder(_));
    let installed = g.src.kind == Kind::Installed || crate::scan::installed_pkg(&g.src);
    serde_json::json!({
        "title_id": g.src.title_id,
        "name": g.src.title_name,
        "version": g.src.version,
        "path": path,
        // An image game: `path` is the image file (manual/remove excludes it), the folder its mount.
        "runtime_path": if folder { g.src.path.to_string_lossy() } else { "".into() },
        "source_type": if folder { "folder" } else if installed { "installed" } else { "pkg" },
        // The console's own install: Kraken Mount neither registers nor uninstalls it.
        "managed": !installed,
        "installed": registered,
        "mounted": mounted,
        "source_available": present,
        "status": g.status,
        "error": g.error.as_deref().unwrap_or(""),
        // As cache.rs: a pkg source keeps its fakelib whatever overlay_off says.
        "fakelib_mode": if g.src.kind != Kind::Pkg && (crate::scan::ps4(&g.src.title_id) || overlay_off.contains(&g.src.title_id)) { "disabled" } else { "full" },
    })
}

// Lives in ps5/usb.c (IPMI to SceAutoMounterIpc, SMP sm_usb.c port).
extern "C" {
    fn km_usb_eject(path: *const libc::c_char, source: *const libc::c_char, fsid: u64, native_status: *mut i32) -> i32;
}

/// (mount point, source without "<above>:", fsid) of every mount (register::mount_table).
pub(crate) fn mount_table() -> std::io::Result<Vec<(String, String, u64)>> {
    Ok(register::mount_table()?.into_iter().map(|(on, m)| (on, m.from, m.fsid)).collect())
}

fn mount_entry(fs: &libc::statfs) -> (String, String, u64) {
    let (on, m) = register::mnt_of(fs);
    (on, m.from, m.fsid)
}

/// The mount exactly at `path`: Ok(None) when the path resolves to its parent FS (an unmounted
/// /mnt/usbN reports /mnt) or is gone (ENOENT); any other statfs error is Err (SMP sm_usb_check_mount).
fn mount_at(path: &str) -> std::io::Result<Option<(String, String, u64)>> {
    let c = std::ffi::CString::new(path).map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))?;
    let mut fs: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c.as_ptr(), &mut fs) } != 0 {
        let e = std::io::Error::last_os_error();
        return if e.raw_os_error() == Some(libc::ENOENT) { Ok(None) } else { Err(e) };
    }
    Ok(Some(mount_entry(&fs)).filter(|m| m.0 == path))
}

/// SMP usb_disk_source_length: the length of "/dev/daN" when followed by the end, 'p' or 's'.
fn disk_len(source: &str) -> usize {
    let Some(rest) = source.strip_prefix("/dev/da") else { return 0 };
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return 0;
    }
    match rest.as_bytes().get(digits) {
        None | Some(b'p' | b's') => 7 + digits,
        _ => 0,
    }
}

/// A request body that is a JSON object with strings of at most 512 bytes (untrusted LAN input).
fn net_object(body: &[u8]) -> Result<serde_json::Value, Reply> {
    let v: serde_json::Value = serde_json::from_slice(body).map_err(|_| reply(400, "text/plain", "body: expected JSON"))?;
    let obj = v.as_object().ok_or_else(|| reply(400, "text/plain", "body: expected a JSON object"))?;
    if obj.values().any(|x| x.as_str().is_some_and(|s| s.len() > 512) || x.is_array() || x.is_object()) {
        return Err(reply(400, "text/plain", "body: a value is too long or not a plain value"));
    }
    Ok(v)
}

/// A storage id (`[a-z0-9]{1,16}`) or NTFS volume name (`[A-Za-z0-9]{1,32}`).
fn net_name(s: &str, upper: bool) -> bool {
    (1..=if upper { 32 } else { 16 }).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_digit() || c.is_ascii_lowercase() || (upper && c.is_ascii_uppercase()))
}

fn net_fail((code, msg): (u16, String)) -> Reply {
    reply(code, "text/plain", msg)
}

/// POST /api/network/save: validation is store::upsert's; the body here only has to be a plain object.
fn network_save(body: &[u8]) -> Reply {
    let v = match net_object(body) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let str_ok = ["id", "name", "protocol", "host", "user", "packages"].iter().all(|k| v[*k].is_null() || v[*k].is_string());
    let pass_ok = v["pass"].is_null() || v["pass"].is_string();
    let port_ok = v["port"].is_null() || v["port"].as_u64().is_some_and(|p| p <= 65535);
    if !str_ok || !pass_ok || !port_ok {
        return reply(400, "text/plain", "body: id, name, protocol, host, user, packages, pass must be strings and port a number 0 to 65535");
    }
    match crate::netfs::store::upsert(&v) {
        Ok(id) => reply(200, "application/json", serde_json::json!({"id": id}).to_string()),
        Err(e) => net_fail(e),
    }
}

/// POST /api/network/pair {host, port?}: 202, the UI polls GET /api/network for the pairing.
fn network_pair(body: &[u8]) -> Reply {
    let v = match net_object(body) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let Some(host) = v["host"].as_str().map(str::trim).filter(|h| !h.is_empty() && h.len() <= 253) else {
        return reply(400, "text/plain", "host: expected an address");
    };
    let port = match &v["port"] {
        serde_json::Value::Null => 0,
        p => match p.as_u64().filter(|&p| p <= 65535) {
            Some(p) => p as u16,
            None => return reply(400, "text/plain", "port: expected 0 to 65535"),
        },
    };
    match crate::netfs::flink::pair(host, port) {
        Ok(()) => reply(202, "text/plain", ""),
        Err(e) => net_fail(e),
    }
}

/// POST /api/network/forget, body = the storage id.
fn network_forget(body: &[u8]) -> Reply {
    let id = String::from_utf8_lossy(body).trim().to_string();
    if !net_name(&id, false) || crate::netfs::store::get(&id).is_none() {
        return reply(404, "text/plain", "no such storage");
    }
    match crate::netfs::store::forget(&id) {
        Ok(()) => no_content(),
        Err(e) => net_fail(e),
    }
}

/// POST /api/ntfs/write {vol, on}: the volume's write switch; the refusal text is the driver's reason.
fn ntfs_write(body: &[u8]) -> Reply {
    let v = match net_object(body) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let (Some(vol), Some(on)) = (v["vol"].as_str(), v["on"].as_bool()) else {
        return reply(400, "text/plain", "body: expected {vol, on}");
    };
    if !net_name(vol, true) || !crate::netfs::ntfs::volumes().iter().any(|x| x.id == vol) {
        return reply(404, "text/plain", "no such NTFS drive");
    }
    if !on && crate::files::uses(&format!("ntfs://{vol}/")) {
        return reply(409, "text/plain", "a file job is using the drive");
    }
    match crate::netfs::ntfs::set_writable(vol, on) {
        Ok(()) => no_content(),
        Err(e) => {
            log!("ntfs {vol}: write {on} refused: {e}");
            reply(409, "text/plain", e)
        }
    }
}

/// POST /api/eject of `ntfs://<vol>`: no install or Files job on it, then sync + unmount (ntfs.rs).
fn eject_ntfs(path: &str) -> Reply {
    let vol = path.strip_prefix("ntfs://").unwrap_or_default();
    if !net_name(vol, true) || !crate::netfs::ntfs::volumes().iter().any(|x| x.id == vol) {
        return reply(404, "text/plain", "no such NTFS drive");
    }
    let prefix = format!("ntfs://{vol}/");
    // The hold first: no job starts from the volume while its files are checked and it is released.
    let Ok(_hold) = crate::install::hold_drive(&prefix) else {
        return reply(409, "text/plain", "an install runs from that drive, or another drive is being ejected");
    };
    if crate::files::uses(&prefix) {
        return reply(409, "text/plain", "a file job is using the drive");
    }
    match crate::netfs::ntfs::eject(vol) {
        Ok(()) => {
            log!("eject {path}: done");
            no_content()
        }
        Err(e) => {
            log!("eject {path}: {e}");
            reply(409, "text/plain", e)
        }
    }
}

/// POST /api/eject: unmounts our titles on the drive, then asks the system to eject it (SMP
/// run_usb_eject_job). `work` is held throughout so the scan loop cannot remount meanwhile.
fn eject(state: &State, body: &[u8]) -> Reply {
    let path = String::from_utf8_lossy(body).into_owned();
    if path.starts_with("ntfs://") {
        return eject_ntfs(&path);
    }
    if !storage::ejectable(&path) {
        return reply(400, "text/plain", "not an ejectable drive");
    }
    let (source, fsid) = match mount_at(&path) {
        Ok(Some((_, source, fsid))) => (source, fsid),
        Ok(None) => return reply(404, "text/plain", "the drive is not mounted"),
        Err(e) => {
            log!("eject {path}: statfs: {e}");
            return reply(500, "text/plain", format!("cannot read the drive: {e}"));
        }
    };
    let Ok(work) = state.work.try_lock() else {
        return reply(409, "text/plain", "a scan or build is in progress; try again in a moment");
    };
    if state.paused() {
        return reply(409, "text/plain", "a game is running");
    }
    // Held to the end: no install or Files job on the drive starts while it is released.
    let Ok(_hold) = crate::install::hold_drive(&format!("{path}/")) else {
        log!("eject {path} refused: an install from it is running or queued");
        return reply(409, "text/plain", "an install runs from that drive, or another drive is being ejected");
    };
    // After the hold, so a Files job cannot start in between (files::start checks install::ejecting).
    // ponytail: any Files job refuses (its paths may be on any drive); a stuck job blocks eject until cancelled.
    if crate::files::active() {
        log!("eject {path} refused: a file job is running");
        return reply(409, "text/plain", "a file job is running");
    }
    // ponytail: the drive's identity is taken now, not when the page was drawn; a drive swapped in
    // between is ejected. Harmless: it is only an unmount.
    // An unreadable table fails closed: the dependency checks below need it.
    let mounts = match mount_table() {
        Ok(m) => m,
        Err(e) => {
            log!("eject {path}: getfsstat: {e}");
            return reply(500, "text/plain", format!("cannot read the mount table: {e}"));
        }
    };
    let disk = disk_len(&source);
    let other = mounts.iter().find(|(on, from, _)| {
        *on != path && disk != 0 && disk_len(from) == disk && from[..disk] == source[..disk]
    });
    if let Some((on, from, _)) = other {
        log!("eject {path}: another partition of the drive is mounted: {on} ({from})");
        return reply(409, "text/plain", format!("another partition of this drive is mounted: {on}"));
    }
    let mut tids: Vec<&str> = mounts
        .iter()
        .filter_map(|(on, from, _)| {
            let tid = on.strip_prefix("/system_ex/app/").filter(|t| crate::scan::valid_tid(t))?;
            (*from == path || from.starts_with(&format!("{path}/"))).then_some(tid)
        })
        .collect();
    tids.sort_unstable();
    tids.dedup();
    for tid in tids {
        if let Err(e) = register::unmount_title(tid) {
            log!("eject {path}: {tid}: unmount: {e}");
            drop(work);
            state.wake();
            return reply(409, "text/plain", e.to_string());
        }
    }
    // Images on the drive (.exfat/.ffpkg/.ffpfs/.ffpfsc): inner images and titles, then the image
    // mounts (they keep the drive busy).
    let prefix = format!("{path}/");
    for (mp, image) in crate::image::mounts() {
        if !image.to_string_lossy().starts_with(&prefix) {
            continue;
        }
        if let Err(e) = crate::image::release_tree(&mp, &mounts) {
            log!("eject {path}: image {}: {e}", image.display());
            drop(work);
            state.wake();
            return reply(409, "text/plain", e.to_string());
        }
    }
    // PS4 fake installs whose package is on the drive: their nullfs holds it. Prefix test on the drive path is enough:
    // the hold link may be the /user/data form of a /data path, but /data is never ejectable. The scan remounts them.
    let running: Vec<String> = state.running.lk().iter().cloned().collect();
    // An unreadable hold link (empty path) may point here: released too, the scan mounts it again.
    let (_, left) = crate::ps4fake::release_all(&running, |p| p.as_os_str().is_empty() || p.starts_with(&prefix));
    if left > 0 {
        log!("eject {path}: {left} PS4 fake install(s) still in use");
        drop(work);
        state.wake();
        return reply(409, "text/plain", "a PS4 game's package on this drive is still in use; try again in a moment");
    }
    // The launch watcher does not take `work`: a game may have started since the check above (SMP
    // rechecks too). ponytail: a game starting between here and the IPMI call is not caught; its
    // sandbox's /mnt/usbN alias then keeps the drive busy or goes with it.
    let result = if state.paused() {
        log!("eject {path}: a game started; not ejected");
        reply(409, "text/plain", "a game is running")
    } else {
        eject_and_confirm(&path, &source, fsid)
    };
    drop(work);
    // The next pass forgets the gone drive's games; on failure it remounts the titles unmounted above.
    state.wake();
    result
}

fn eject_and_confirm(path: &str, source: &str, fsid: u64) -> Reply {
    let (Ok(cpath), Ok(csource)) = (std::ffi::CString::new(path), std::ffi::CString::new(source)) else {
        return reply(400, "text/plain", "NUL in the path");
    };
    let mut native = 0i32;
    let rc = unsafe { km_usb_eject(cpath.as_ptr(), csource.as_ptr(), fsid, &mut native) };
    if rc == libc::ENOENT || rc == libc::ESTALE {
        log!("eject {path}: the mount changed (errno {rc})");
        return reply(409, "text/plain", "the drive changed; refresh and try again");
    }
    if rc != 0 {
        log!("eject {path}: failed: errno {rc}, native status {:#010x}", native as u32);
        return reply(502, "text/plain", format!("eject failed: errno {rc}, native status {:#010x}", native as u32));
    }
    for _ in 0..50 {
        // Only a seen unmount counts; a statfs error keeps polling (SMP: unconfirmed).
        if let Ok(None) = mount_at(path) {
            log!("eject {path}: done ({source})");
            return no_content();
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    log!("eject {path}: requested, but still mounted after 5 s");
    reply(502, "text/plain", "unmount not confirmed; keep the drive connected and refresh")
}

/// Game art: the page asks for it with `?v=<cache_built>`, so a new build is a new URL and the browser may keep it
/// 30 days without asking; the page then shows covers before the payload answers.
fn art(png: Vec<u8>) -> Reply {
    Reply { cache: "max-age=2592000", ..reply(200, "image/png", png) }
}

/// The first of `names` in the source's sce_sys, else in /user/appmeta/<TID>/, else (a pkg) in the .pkg, else (PS4) in
/// the base .pkg or an installed game's app.pkg.
fn image(state: &State, tid: &str, names: &[&str]) -> Reply {
    if !crate::scan::valid_tid(tid) {
        return not_found();
    }
    let src = state.source(tid);
    let mut dirs: Vec<PathBuf> = src.iter().map(cache::sce_sys).collect();
    dirs.push(Path::new("/user/appmeta").join(tid));
    for dir in &dirs {
        for name in names {
            let path = crate::scan::ci_path(dir, name);
            if let Ok(png) = crate::scan::read_capped(&path, 32 << 20) {
                return art(png);
            }
        }
    }
    // An installed PS4 game whose appmeta has no images (extended storage): its own app.pkg, below.
    let own = src.as_ref().filter(|s| s.kind == Kind::Installed && crate::scan::ps4(tid)).map(|s| s.path.join("app.pkg"));
    // A pkg whose cache is not built (yet, or it failed): straight from the .pkg.
    if let Some(src) = src.filter(|s| s.kind == Kind::Pkg) {
        for name in names {
            match cache::pkg_file(&src.path, &format!("sce_sys/{name}")) {
                Ok(png) => return art(png),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => log!("{tid}: image {name} from {}: {e}", src.path.display()),
            }
        }
    }
    // A PS4 base .pkg (an install-only card), else the installed game's app.pkg: its container's sce_sys entries.
    let pkg = state.packages.lk().iter().find(|p| p.kind == PkgKind::Base && p.title_id == tid).map(|p| p.path.clone()).or(own);
    if let Some(png) = pkg.and_then(|pkg| names.iter().find_map(|name| crate::scan::cnt_file(&pkg, name))) {
        return art(png);
    }
    not_found()
}
