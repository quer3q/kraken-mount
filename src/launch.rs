//! Launch watcher: a unionfs of /data/krakenmount/caches/<TID>/fakelib (with ng's libSceAmpr.sprx)
//! over the sandbox's /mnt/sandbox/<TID>_<n>/<x>/common/lib, so the game loads ng. Port of SMP
//! sm_fakelib.c and sm_game_lifecycle.c (SceSysCore kqueue), without the ShellCore hooks. Order:
//! /mnt/sandbox vnode event (before spawn), NOTE_EXEC fallback, unmount on NOTE_EXIT or when the
//! sandbox dir goes. See DESIGN.md "Launch: fakelib overlay".
use crate::sys;
use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Condvar, Mutex};

/// The console's system fonts, mounted read-only into each title's sandbox.
const FONTS: &str = "/preinst/common/font";
const SANDBOX_ROOT: &str = "/mnt/sandbox";
/// Fast path: the wait for ShellCore's common/lib mount after the sandbox dir appears.
const READY_WAIT_MS: u64 = 3000;
/// Its check interval (the loop's timer, never a sleep).
const READY_POLL_MS: u64 = 1;
/// A live session's sandbox USB/ext aliases are synced with the plugged drives this often.
const DRIVE_SYNC_MS: u64 = 2000;
/// A hot-plugged drive whose sandbox alias fails to mount is tried this many syncs, then left.
const DRIVE_MOUNT_TRIES: usize = 5;
/// SMP GAME_LIFECYCLE_POLL_INTERVAL_US: busy unmount retry interval.
const RETRY_MS: u64 = 250;
/// SMP GAME_SANDBOX_CLEANUP_TIMEOUT_US: busy retries end here, the session is kept. Never MNT_FORCE.
const CLEANUP_TIMEOUT_MS: u64 = 10_000;
/// A kept session (scan stays paused) is retried, unforced, this often.
const KEPT_RETRY_MS: u64 = 5_000;
/// The overlay outlives an exit this long: an exit-spawned ELF (~0.4 s later) execs in the same
/// sandbox, which cannot take a new overlay (EBUSY).
const EXIT_GRACE_MS: u64 = 3000;
/// ShellCore's nullfs on common/lib, always below our overlay.
const SYSTEM_LIB: &str = "/system/common/lib";
/// poll_rests: the wait after a session's cleanup, and between looks.
const REST_WAIT_MS: u64 = 2000;
const REST_TRIES: u32 = 5;
/// SMP: unresolved exec pids are kept up to 32 and repolled for up to 11 s.
const PENDING_MAX: usize = 32;
const PENDING_TIMEOUT_MS: u64 = 11_000;
/// Repoll interval for exec pids without a title id yet (SMP: 250 ms; shorter here, the race).
const PENDING_POLL_MS: u64 = 10;
/// SMP main.c KINFO_PID_OFFSET / KINFO_TDNAME_OFFSET in the PS5 kinfo_proc.
const KINFO_PID_OFFSET: usize = 72;
const KINFO_TDNAME_OFFSET: usize = 447;

/// SMP sm_platform.h app_info_t.
#[repr(C)]
struct AppInfo {
    app_id: u32,
    unknown1: u64,
    title_id: [u8; 14],
    unknown2: [u8; 0x3c],
}

extern "C" {
    fn sceKernelGetAppInfo(pid: libc::pid_t, info: *mut AppInfo) -> i32;
}

use crate::sys::uptime_ms as now_ms;

macro_rules! tlog {
    ($($arg:tt)*) => {
        log!("[launch] {}", format!($($arg)*))
    };
}

mod nsfs;

/// A fake-signed game started while the kstuff probe gave no answer: the probe is not trusted this run.
static PROBE_WRONG: AtomicBool = AtomicBool::new(false);

/// The watcher's kqueue, for prepare_sleep's EVFILT_USER wake-up (-1: none, the loop polls).
static WAKE_KQ: AtomicI32 = AtomicI32::new(-1);
/// prepare_sleep's request, worked by Watcher::poll_sleep.
static SLEEP_REQ: Mutex<Option<SleepReq>> = Mutex::new(None);
static SLEEP_DONE: Condvar = Condvar::new();
const WAKE_ID: usize = 1;

struct SleepReq {
    /// The sandboxes whose USB-backed game got its SIGKILL; None before that pass.
    killed: Option<Vec<String>>,
    /// The titles still holding a USB layer at the last pass; None before the first.
    left: Option<Vec<String>>,
}

/// Logs the rest-mode edge. While shutdown::sleeping() no sandbox USB/ext alias is mounted.
pub fn log_rest_mode(on: bool) {
    tlog!("rest mode {}", if on { "on: no sandbox USB aliases" } else { "off" });
}

/// Before rest mode (SMP terminate_game_for_sleep): kills USB-backed games and unmounts the sandbox
/// drive aliases. Blocks up to `timeout`; returns the titles still on a drive.
pub fn prepare_sleep(timeout: std::time::Duration) -> Vec<String> {
    let mut g = SLEEP_REQ.lock().unwrap();
    *g = Some(SleepReq { killed: None, left: None });
    let kq = WAKE_KQ.load(Ordering::SeqCst);
    if kq >= 0 {
        let _ = kevent_add(kq, kev(WAKE_ID, libc::EVFILT_USER, 0, libc::NOTE_TRIGGER));
    }
    let (mut g, _) = SLEEP_DONE
        .wait_timeout_while(g, timeout, |r| r.as_ref().is_some_and(|r| r.left.as_ref().is_none_or(|l| !l.is_empty())))
        .unwrap();
    match g.take().and_then(|r| r.left) {
        Some(left) => left,
        // No watcher pass in time: the running titles whose stack is on a drive.
        None => {
            let table = crate::web::mount_table().unwrap_or_default();
            let images = crate::image::mounts();
            let mut v: Vec<String> = table.iter()
                .filter_map(|(on, ..)| on.strip_prefix("/system_ex/app/").or_else(|| on.strip_prefix("/user/app/")))
                .filter(|t| crate::storage::usb_backed(t, &table, &images) && find_title_pid(t).is_some())
                .map(str::to_string).collect();
            v.sort();
            v.dedup();
            v
        }
    }
}

/// A fake-signed game exec'd: kstuff works whatever its probe says (logged once per run).
fn kstuff_started(tid: &str) {
    if !sys::kstuff_loaded() && !PROBE_WRONG.swap(true, Ordering::Relaxed) {
        let (rax, carry) = sys::kstuff_probe();
        tlog!("kstuff probe got no answer but {tid} started: this kstuff build does not answer KEKCALL_CHECK (rax={rax:#x}, carry={carry})");
    }
}

/// A fake-signed launch ended (`why`) with no game process: kstuff is missing if the probe is silent too.
/// ponytail: `notify` is read from the settings file; a kstuff build that never answers the probe
/// gets the toast for any failed launch, unless a game started earlier this run.
fn kstuff_no_exec(tid: &str, why: &str) {
    if sys::kstuff_loaded() {
        tlog!("{tid} no game process ({why}); kstuff probe answered");
        return;
    }
    let (rax, carry) = sys::kstuff_probe();
    if PROBE_WRONG.load(Ordering::Relaxed) {
        tlog!("{tid} no game process ({why}); kstuff probe gives no answer (rax={rax:#x}, carry={carry}), not trusted this run");
        return;
    }
    tlog!("{tid} did not start ({why}): kstuff is not running (probe rax={rax:#x}, carry={carry})");
    if crate::config::load().notify {
        sys::notify(&crate::i18n::kstuff_missing(crate::i18n::lang(), tid));
    }
}

/// Fake-signed: every folder and pkg title; an installed one unless its app.pkg is retail.
/// ponytail: an ext install has no app.pkg and counts as fake-signed.
fn fake_signed(tid: &str, installed: bool) -> bool {
    !installed || !crate::cache::stamp_source(tid)
        .is_some_and(|dir| crate::installed::retail_of(&std::path::Path::new(&dir).join("app.pkg")))
}

/// A backport redirect of ours (live, or retained after a failed delete) reads from `path`.
pub fn backport_in_use(path: &std::path::Path) -> bool {
    nsfs::in_use(path)
}

fn errno() -> i32 {
    io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

pub(crate) fn c_field(buf: &[libc::c_char]) -> String {
    let bytes: Vec<u8> = buf.iter().take_while(|&&c| c != 0).map(|&c| c as u8).collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// The mount on top at `path` as statfs reports it.
pub(crate) struct Top {
    on: String,
    pub(crate) fstype: String,
    from: String,
    fsid: libc::fsid_t,
    pub(crate) rdonly: bool,
}

pub(crate) fn top_mount(path: &str) -> io::Result<Top> {
    let p = CString::new(path).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    let mut fs: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(p.as_ptr(), &mut fs) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(top_of(&fs))
}

fn top_of(fs: &libc::statfs) -> Top {
    Top {
        on: c_field(&fs.f_mntonname),
        fstype: c_field(&fs.f_fstypename),
        from: c_field(&fs.f_mntfromname),
        fsid: fs.f_fsid,
        rdonly: fs.f_flags & libc::MNT_RDONLY as u64 != 0,
    }
}

/// Every mount, oldest first (register::statfs_table, mount order).
fn all_mounts() -> Vec<Top> {
    try_mounts().unwrap_or_default()
}

/// As `all_mounts`; None when the read failed (an empty list would read as "every drive gone").
fn try_mounts() -> Option<Vec<Top>> {
    match crate::register::statfs_table() {
        // An empty table is a failed read too: never "every drive gone".
        Ok(t) if !t.is_empty() => Some(t.iter().map(top_of).collect()),
        Ok(_) => {
            tlog!("mount table: empty");
            None
        }
        Err(e) => {
            tlog!("mount table: {e}");
            None
        }
    }
}

/// The writable nullfs of `from` at `path` that `Session::mount_app0` made, from `all` (oldest first):
/// one over a read-only mount of `path`, the only place mount_app0 puts it. A writable /app0 with
/// nothing read-only under it is the system's own (seen for homebrew folders, whoever launched them):
/// unmounted by an adopted session at exit, it powered the console off (CE-108262-9).
fn our_app0(all: &[Top], path: &str, from: &str) -> Vec<libc::fsid_t> {
    let mut over_ro = false;
    let mut ours = Vec::new();
    for m in all.iter().filter(|m| m.on == path) {
        if m.rdonly {
            over_ro = true;
        } else if over_ro && m.fstype == "nullfs" && m.from == from {
            ours.push(m.fsid);
        }
    }
    ours
}

/// SMP sandbox_mount_matches(overlay = true): a unionfs whose source (minus "<above>:") is `src`.
fn is_our_overlay(t: &Top, src: &str) -> bool {
    t.fstype == "unionfs" && t.from.strip_prefix("<above>:").unwrap_or(&t.from) == src
}

fn same_fsid(a: &libc::fsid_t, b: &libc::fsid_t) -> bool {
    unsafe {
        std::slice::from_raw_parts(a as *const _ as *const u8, std::mem::size_of::<libc::fsid_t>())
            == std::slice::from_raw_parts(b as *const _ as *const u8, std::mem::size_of::<libc::fsid_t>())
    }
}

/// SMP find_pid_by_name.
pub fn find_pid(name: &str) -> Option<libc::pid_t> {
    proc_find(|_, td| td == name.as_bytes())
}

/// The first process whose app info title id is `tid` (a game started before this watcher).
fn find_title_pid(tid: &str) -> Option<libc::pid_t> {
    proc_find(|pid, _| title_of(pid).as_deref() == Some(tid))
}

/// Walks sysctl KERN_PROC_PROC with the PS5 kinfo_proc offsets: first pid where `f(pid, tdname)`.
fn proc_find(mut f: impl FnMut(libc::pid_t, &[u8]) -> bool) -> Option<libc::pid_t> {
    let mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PROC, 0];
    let mut len = 0usize;
    let null = std::ptr::null_mut();
    if unsafe { libc::sysctl(mib.as_ptr(), 4, null, &mut len, std::ptr::null(), 0) } != 0 {
        return None;
    }
    let mut buf = vec![0u8; len + len / 4];
    len = buf.len();
    let out = buf.as_mut_ptr() as *mut libc::c_void;
    if unsafe { libc::sysctl(mib.as_ptr(), 4, out, &mut len, std::ptr::null(), 0) } != 0 {
        return None;
    }
    let buf = &buf[..len];
    let mut off = 0;
    while buf.len() - off >= 4 {
        let size = i32::from_ne_bytes(buf[off..off + 4].try_into().unwrap()) as usize;
        if size <= KINFO_TDNAME_OFFSET || size > buf.len() - off {
            return None;
        }
        let ki = &buf[off..off + size];
        let pid = i32::from_ne_bytes(ki[KINFO_PID_OFFSET..KINFO_PID_OFFSET + 4].try_into().unwrap());
        let td = &ki[KINFO_TDNAME_OFFSET..];
        if let Some(n) = td.iter().position(|&b| b == 0) {
            if f(pid, &td[..n]) {
                return Some(pid);
            }
        }
        off += size;
    }
    None
}

/// The running game of `tid`: (pid, app id from sceKernelGetAppInfo), for sys::close_app.
pub fn game_app(tid: &str) -> Option<(libc::pid_t, u32)> {
    let pid = find_title_pid(tid)?;
    let mut info: AppInfo = unsafe { std::mem::zeroed() };
    (unsafe { sceKernelGetAppInfo(pid, &mut info) } == 0).then_some((pid, info.app_id))
}

/// SMP resolve_game_title_id: sceKernelGetAppInfo(pid).title_id, None while it is empty.
fn title_of(pid: libc::pid_t) -> Option<String> {
    let mut info: AppInfo = unsafe { std::mem::zeroed() };
    if unsafe { sceKernelGetAppInfo(pid, &mut info) } != 0 {
        return None;
    }
    let n = info.title_id.iter().position(|&b| b == 0).unwrap_or(info.title_id.len());
    if n == 0 || n >= info.title_id.len() {
        return None;
    }
    Some(String::from_utf8_lossy(&info.title_id[..n]).into_owned())
}

/// "<TID>_<digits>" -> TID (SMP resolve_sandbox_paths name filter).
fn sandbox_tid(name: &str) -> Option<&str> {
    let (tid, n) = name.rsplit_once('_')?;
    (!n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).then_some(tid)
}

/// sandbox_tid, only for a TID in `titles`.
fn sandbox_title(name: &str, titles: &HashSet<String>) -> Option<String> {
    sandbox_tid(name).filter(|tid| titles.contains(*tid)).map(str::to_string)
}

fn has_files(dir: &str) -> bool {
    std::fs::read_dir(dir).map(|mut d| d.next().is_some()).unwrap_or(false)
}

fn is_dir(path: &str) -> bool {
    std::fs::metadata(path).map(|m| m.is_dir()).unwrap_or(false)
}

fn list(dir: &str) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    for e in std::fs::read_dir(dir)? {
        let name = e?.file_name().to_string_lossy().into_owned();
        if !name.starts_with('.') {
            names.push(name);
        }
    }
    Ok(names)
}

/// SMP resolve_sandbox_paths, second half: the first <x> (not app0) with a <x>/common/lib dir.
fn find_lib(sandbox: &str) -> Option<String> {
    let root = format!("{SANDBOX_ROOT}/{sandbox}");
    list(&root).ok()?.into_iter().filter(|x| x != "app0").find_map(|x| {
        let lib = format!("{root}/{x}/common/lib");
        is_dir(&lib).then_some(lib)
    })
}

/// SMP resolve_sandbox_paths, first half: the one live "<tid>_<n>" sandbox with an app0 dir.
/// Two live sandboxes are EBUSY (SMP: "need an explicit owner"), unless all but one are `stale`
/// sessions' (a dir ShellCore left behind); a stale one alone is taken over by the exec.
/// ponytail: an exec in the stale sandbox itself would go to the new one; none is expected there
/// once its last pid is 10 s gone (an exit-spawned ELF comes within EXIT_GRACE_MS).
fn resolve_sandbox(tid: &str, stale: &HashSet<&str>) -> io::Result<String> {
    let mut found = Vec::new();
    for name in list(SANDBOX_ROOT)? {
        let Some(n) = name.strip_prefix(tid).and_then(|r| r.strip_prefix('_')) else { continue };
        if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        if !is_dir(&format!("{SANDBOX_ROOT}/{name}/app0")) {
            continue;
        }
        found.push(name);
    }
    let fresh: Vec<&String> = found.iter().filter(|n| !stale.contains(n.as_str())).collect();
    match (found.len(), fresh.len()) {
        (0, _) => Err(io::Error::from_raw_os_error(libc::ENOENT)),
        (1, _) => Ok(found[0].clone()),
        (_, 1) => Ok(fresh[0].clone()),
        _ => Err(io::Error::from_raw_os_error(libc::EBUSY)),
    }
}

/// Our layer on common/lib: the cache's fakelib (the game's libs with ampr copied on top, cache.rs).
fn our_srcs(tid: &str) -> [String; 1] {
    [crate::cache::dir(tid).join("fakelib").to_string_lossy().into_owned()]
}

/// One launch of one of our titles: its sandbox, our unionfs layers on its common/lib, the game pid.
struct Session {
    tid: String,
    lib: Option<String>,
    /// The layers this launch wants on common/lib, bottom first (subset of our_srcs, may be empty).
    srcs: Vec<String>,
    /// fsids of the unionfs mounts we made, oldest first.
    layers: Vec<libc::fsid_t>,
    /// Our nullfs mounts of /data and the USB/ext drives inside the sandbox (path, fsid).
    data: Vec<(String, libc::fsid_t)>,
    /// The sandbox dirs mount_dir created, removed once their mounts are gone (SMP created_mount_path).
    made: Vec<String>,
    /// The drive aliases mount_data saw (alias, volume fsid, busy unmount logged); None before it ran.
    /// ponytail: None for an adopted session, so its aliases are not synced.
    drives: Option<Vec<(String, libc::fsid_t, bool)>>,
    /// One entry per failed hot-plug alias mount (DRIVE_MOUNT_TRIES).
    drive_tries: Vec<String>,
    /// Fast path (ready_step) still waiting: (now_ms at the sandbox's first sight, common/lib done).
    ready: Option<(u64, bool)>,
    /// Every live process of the title in this sandbox; the exit cleanup starts when the last exits.
    pids: Vec<libc::pid_t>,
    /// (deadline, next try) of a busy cleanup, in now_ms.
    cleanup: Option<(u64, u64)>,
    /// The cleanup failed for good: layers kept, retried every KEPT_RETRY_MS, never forced.
    kept: bool,
    /// Kept, and no process of the title found at the last retry (an adopted session tracks one pid).
    no_game: bool,
    /// After an exit: the overlay is kept until this now_ms while it stays on top of common/lib.
    grace: Option<u64>,
    /// Adopted with sandbox mounts but no game process: the grace waits for one to show up.
    no_pid: bool,
    /// Exits whose crash dump was not there yet: (pid, exit status, now_ms), looked for again at the end.
    exits: Vec<(libc::pid_t, String, u64)>,
    /// An installed title's redirects (nsfs.rs) still waiting for the nsfs /app0; None once settled.
    backport: Option<Want>,
    /// The sandbox whose /app0 holds our backport redirects (nsfs.rs), released at cleanup.
    redirected: Option<String>,
    /// now_ms when the session started (the sandbox seen, else the exec): the redirect timing.
    seen: u64,
    /// A fake-signed launch not exec'd yet: the exec, or its absence, is the kstuff verdict.
    kstuff: bool,
    /// A layer of ours was mounted or adopted on common/lib: only then does the end get a Rest.
    overlaid: bool,
}

/// An installed title's nsfs.rs redirects: the backport's loose files, and with hide_ampr
/// (cache::ng_dropped) the install's own libSceAmpr.sprx to the system's.
#[derive(Clone)]
struct Want {
    backport: Option<String>,
    hide_ampr: bool,
}

impl Session {
    /// Mounts up: not waiting for common/lib, not after an exit or in a cleanup.
    fn live(&self) -> bool {
        self.ready.is_none() && self.grace.is_none() && self.cleanup.is_none()
    }

    /// Kept with the game gone and nothing of the title left (no overlay, redirect or /app0 mount),
    /// only /data, fonts or a drive alias that will not come off: not `running`, still retried.
    fn stale(&self) -> bool {
        self.kept && self.no_game && self.pids.is_empty() && self.layers.is_empty() && self.redirected.is_none()
            && !self.data.iter().any(|(p, _)| p.ends_with("/app0") || p.contains("/app0/"))
    }

    fn new(tid: &str) -> Session {
        let [fakelib] = our_srcs(tid);
        let mut srcs = Vec::new();
        if has_files(&fakelib) {
            srcs.push(fakelib);
        }
        // Folder and pkg games carry their backport in /app0 already (register.rs unionfs, the cache).
        let installed = crate::cache::stamp_kind(tid).as_deref() == Some(crate::cache::STAMP_INSTALLED);
        // PS4 titles: no NSFS redirects, no kstuff verdict, no fonts nullfs (mount_fonts); the session still holds `running`.
        let ps4 = crate::scan::ps4(tid);
        let backport = (installed && !ps4).then(|| Want { backport: crate::cache::stamp_backport(tid), hide_ampr: crate::cache::ng_dropped(tid) })
            .filter(|w| w.backport.is_some() || w.hide_ampr);
        Session {
            tid: tid.to_string(), lib: None, srcs, layers: Vec::new(), data: Vec::new(), made: Vec::new(), drives: None, drive_tries: Vec::new(), ready: None, pids: Vec::new(), cleanup: None, kept: false, no_game: false, grace: None, no_pid: false,
            exits: Vec::new(), backport, redirected: None, seen: now_ms(), kstuff: !ps4 && fake_signed(tid, installed), overlaid: false,
        }
    }

    /// SMP's pre-spawn NSFS redirects into sandbox `name`. `when`: "sandbox", "poll" or "exec" (the
    /// last try). Before exec, NotNsfs/NotReady (the system replaces its first nsfs /app0 a few ms
    /// later) is tried again, quietly.
    fn redirect(&mut self, name: &str, when: &str) {
        let Some(w) = self.backport.clone() else { return };
        let r = nsfs::apply(&self.tid, name, w.backport.as_deref().map(std::path::Path::new), w.hide_ampr);
        let bp = match (&w.backport, w.hide_ampr) {
            (Some(b), true) => format!("{b} + the install's libSceAmpr.sprx hidden"),
            (Some(b), false) => b.clone(),
            (None, _) => "the install's libSceAmpr.sprx hidden (ampr_installed off)".into(),
        };
        if nsfs::has(name) {
            self.redirected = Some(name.to_string());
        }
        let ms = now_ms().saturating_sub(self.seen);
        match r {
            Ok(nsfs::Applied::NotNsfs | nsfs::Applied::NotReady) if when != "exec" => return,
            Ok(nsfs::Applied::NotReady) => {
                tlog!("{} sandbox /app0 not ready at exec ({ms} ms after sandbox seen); no backport redirects: {bp}", self.tid)
            }
            Ok(nsfs::Applied::NotNsfs) => {
                tlog!("{} sandbox /app0 not nsfs at exec ({ms} ms after sandbox seen); no backport redirects: {bp}", self.tid)
            }
            Ok(nsfs::Applied::Done(n)) => tlog!("{} backport redirects ACTIVE: {n} from {bp} into {SANDBOX_ROOT}/{name}/app0 ({when}, {ms} ms after sandbox seen, {} exec)",
                self.tid, if when == "exec" { "after" } else { "before" }),
            Err(e) => tlog!("{} backport redirects FAILED errno={} ({e}) ({when}, {ms} ms after sandbox seen): {bp} -> {SANDBOX_ROOT}/{name}/app0",
                self.tid, e.raw_os_error().unwrap_or(0)),
        }
        self.backport = None;
    }

    /// The session's end: the second and last look for the dumps not there at exit.
    fn recheck_exits(&self) {
        let now = now_ms();
        for (pid, status, at) in &self.exits {
            let when = format!("{} ms after exit", now.saturating_sub(*at));
            if !crate::crash::check(&self.tid, *pid, status, &when) && status.starts_with("killed") {
                tlog!("{} pid={pid} {status}; no crash dump in {} {when}", self.tid, crate::crash::DIR);
            }
        }
    }

    /// Index in `srcs` of our overlay on top of common/lib now, if one is.
    fn top_layer(&self) -> Option<usize> {
        let lib = self.lib.as_ref()?;
        let t = top_mount(lib).ok().filter(|t| t.on == *lib)?;
        self.srcs.iter().position(|s| is_our_overlay(&t, s))
    }

    /// Mounts srcs[start..] in order (newest on top), then the sandbox /data and USB nullfs.
    fn mount(&mut self, start: usize, why: &str) -> bool {
        let Some(lib) = self.lib.clone() else { return false };
        let mut any = false;
        for src in self.srcs[start.min(self.srcs.len())..].to_vec() {
            // ponytail: a failed layer does not stop the next one; each is useful alone.
            any |= self.mount_layer(&lib, &src, why);
        }
        if any {
            self.mount_data(&lib);
        }
        any
    }

    /// SMP mount_sandbox_layer(overlay), SMP's exact options, then its track_sandbox_layer check.
    fn mount_layer(&mut self, lib: &str, src: &str, why: &str) -> bool {
        let t0 = now_ms();
        let opts = [
            ("fstype", Some("unionfs")),
            ("from", Some(src)),
            ("fspath", Some(lib)),
            ("copymode", Some("transparent")),
            ("notime", None),
            ("fnodup", None),
        ];
        if let Err(e) = sys::nmount_opt(&opts, 0) {
            tlog!("{} overlay mount FAILED ({why}) ({e}): {src} -> {lib}", self.tid);
            return false;
        }
        match top_mount(lib) {
            Ok(t) if t.on == lib && t.fstype == "unionfs" => {
                self.layers.push(t.fsid);
                self.overlaid = true;
                tlog!("{} overlay MOUNTED ({why}, nmount {} ms): {src} -> {lib}", self.tid, now_ms() - t0);
                true
            }
            Ok(t) => {
                tlog!("{} overlay mounted but top at {lib} is {} on {}", self.tid, t.fstype, t.on);
                false
            }
            Err(e) => {
                tlog!("{} overlay mounted but statfs {lib} failed: {e}", self.tid);
                false
            }
        }
    }

    /// SMP mount_sandbox_fonts: the console's fonts, read-only, for every title (the sandbox has no
    /// /preinst). None on a firmware without the folder.
    fn mount_fonts(&mut self, lib: &str) {
        if crate::scan::ps4(&self.tid) {
            return;
        }
        if std::path::Path::new(FONTS).is_dir() {
            self.mount_dir(&format!("{}{FONTS}", sandbox_dir(lib)), FONTS, libc::MNT_RDONLY as i32);
        }
    }

    /// An empty fakelib: by overlay_off (every PS4 title) only the fonts, else what an overlay session gets.
    fn mount_bare(&mut self, lib: &str) {
        if crate::scan::ps4(&self.tid) || crate::cache::overlay_off_state(&self.tid) {
            tlog!("{} overlay_off: no /data or drive mounts", self.tid);
            self.mount_fonts(lib);
        } else {
            tlog!("{} empty fakelib: no overlay; mounting /data and drives", self.tid);
            self.mount_data(lib);
        }
    }

    /// SMP mount_sandbox_directory: nullfs of /data and every mounted /mnt/usbN, /mnt/extN in the
    /// sandbox (ng needs /data; the sandbox has none), then the fonts, writable /app0, /app0/kraken.
    fn mount_data(&mut self, lib: &str) {
        // A fake-installed PS4 title: nothing is mounted in its sandbox, the session only tracks the process.
        if crate::cache::stamp_kind(&self.tid).as_deref() == Some(crate::cache::STAMP_PS4PKG) {
            return;
        }
        let root = sandbox_dir(lib);
        self.mount_dir(&format!("{root}/data"), "/data", 0);
        let mut drives = Vec::new();
        // Rest mode: none now; the drive sync after it mounts them (they stay out of `drives`).
        for (from, fsid) in drive_volumes().unwrap_or_default().into_iter().filter(|_| !crate::shutdown::sleeping()) {
            // A failed alias stays out of `drives`, so sync_drives tries it again.
            // Read-write for every title, as SMP: a homebrew writes its own files on its drive (#171).
            if self.mount_dir(&format!("{root}{from}"), &from, 0) {
                drives.push((from, fsid, false));
            }
        }
        self.drives = Some(drives);
        self.mount_fonts(lib);
        // An installed title: /app0 stays the system's, no /app0/kraken.
        if crate::cache::stamp_kind(&self.tid).as_deref() == Some(crate::cache::STAMP_INSTALLED) {
            return;
        }
        // Writable /app0, then the pkg's folder at /app0/kraken (ng finds the .pkg there).
        let app0 = format!("{root}/app0");
        if !self.mount_app0(&app0) {
            return;
        }
        if let Some(pkg) = crate::cache::pkg_source(&self.tid) {
            // Read-only: the game must never write next to its .pkg. A single-file nullfs: ENOTDIR.
            if let Some(pkg_dir) = std::path::Path::new(&pkg).parent().and_then(|p| p.to_str()) {
                self.mount_dir(&format!("{app0}/{}", crate::cache::PKG_MOUNT_DIR), pkg_dir, libc::MNT_RDONLY as i32);
            }
        }
    }

    /// A rw nullfs of /system_ex/app/<TID> over the sandbox's /app0 when the system's is read-only.
    /// False while the system's /app0 is not mounted yet (the exec pass tries again).
    fn mount_app0(&mut self, app0: &str) -> bool {
        let from = format!("/system_ex/app/{}", self.tid);
        match top_mount(app0) {
            Ok(t) if t.on == app0 && !t.rdonly => {
                tlog!("{} sandbox /app0 already writable ({} from {})", self.tid, t.fstype, t.from);
                return true;
            }
            Ok(t) if t.on == app0 => {}
            _ => {
                tlog!("{} sandbox /app0 not mounted yet: {app0}", self.tid);
                return false;
            }
        }
        let opts = [("fstype", Some("nullfs")), ("from", Some(from.as_str())), ("fspath", Some(app0))];
        // Not in the gap of a stack remount (register::lock_stacks): that would show an empty /app0.
        let r = {
            let _stack = crate::register::lock_stacks();
            sys::nmount_opt(&opts, 0)
        };
        if let Err(e) = r {
            // Still the system's /app0: /app0/kraken can go on it, the game just can't write.
            tlog!("{} sandbox /app0 rw mount FAILED ({e}): {from} -> {app0}", self.tid);
            return true;
        }
        match top_mount(app0) {
            Ok(t) if t.on == app0 && t.fstype == "nullfs" && !t.rdonly => {
                self.data.push((app0.to_string(), t.fsid));
                tlog!("{} sandbox /app0 MOUNTED writable: {from} -> {app0}", self.tid);
            }
            _ => tlog!("{} sandbox /app0 rw mount not visible at {app0}", self.tid),
        }
        true
    }

    /// False only when the mount failed (worth a retry); kept or occupied paths count as done.
    fn mount_dir(&mut self, path: &str, from: &str, flags: i32) -> bool {
        if let Ok(t) = top_mount(path) {
            if t.on == path && t.fstype == "nullfs" && (t.from == from || (from == "/data" && t.from == "/user/data")) {
                tlog!("{} sandbox {from} already mounted from {}", self.tid, t.from);
                return true;
            }
            // SMP track_sandbox_layer "occupied": never mount on top of someone else's mount.
            if t.on == path {
                tlog!("{} sandbox {from} NOT mounted: {path} occupied by {} from {}", self.tid, t.fstype, t.from);
                return true;
            }
        }
        let mut missing: Vec<String> = std::path::Path::new(path).ancestors().take_while(|p| !p.exists())
            .map(|p| p.to_string_lossy().into_owned()).collect();
        if let Err(e) = std::fs::create_dir_all(path) {
            tlog!("{} sandbox {from} mkdir {path} FAILED: {e}", self.tid);
            return false;
        }
        missing.reverse();
        self.made.extend(missing);
        let opts = [("fstype", Some("nullfs")), ("from", Some(from)), ("fspath", Some(path))];
        if let Err(e) = sys::nmount_opt(&opts, flags) {
            tlog!("{} sandbox {from} mount FAILED ({e}): {path}", self.tid);
            self.remove_dirs(path);
            return false;
        }
        match top_mount(path) {
            Ok(t) if t.on == path && t.fstype == "nullfs" => {
                self.data.push((path.to_string(), t.fsid));
                tlog!("{} sandbox {from} MOUNTED: {from} -> {path}", self.tid);
                true
            }
            _ => {
                tlog!("{} sandbox {from} mounted but not visible at {path}", self.tid);
                false
            }
        }
    }

    /// rmdir (only if empty) of the dirs we created for the mount at `gone`; tried once.
    fn remove_dirs(&mut self, gone: &str) {
        let mounted: Vec<&str> = self.data.iter().map(|(p, _)| p.as_str()).collect();
        for d in dirs_to_remove(&self.made, gone, &mounted) {
            self.made.retain(|m| *m != d);
            match std::fs::remove_dir(&d) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => tlog!("{} sandbox dir we created kept ({e}): {d}", self.tid),
                _ => {}
            }
        }
    }

    /// Unmounts our sandbox nullfs mounts, newest first, never forced. Errno of the first that stays.
    fn unmount_data(&mut self) -> Option<i32> {
        let mut first_err = None;
        let mut kept = Vec::new();
        while let Some((path, fsid)) = self.data.pop() {
            match unmount_at(&path, &fsid) {
                Ok(()) => {
                    tlog!("{} sandbox nullfs UNMOUNTED: {path}", self.tid);
                    self.remove_dirs(&path);
                }
                Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT) | Some(libc::EINVAL)) => self.remove_dirs(&path),
                Err(e) => {
                    first_err.get_or_insert(e.raw_os_error().unwrap_or(libc::EIO));
                    kept.push((path, fsid));
                }
            }
        }
        kept.reverse();
        self.data = kept;
        first_err
    }

    /// SMP sync_sandbox_storage_root: the alias of a gone or replaced volume leaves the sandbox
    /// (never forced; busy: next sync, no new alias over it), a new volume gets its alias.
    fn sync_drives(&mut self, now: &[(String, libc::fsid_t)]) {
        let (Some(lib), Some(mut drives)) = (self.lib.clone(), self.drives.take()) else { return };
        let root = sandbox_dir(&lib);
        drives.retain_mut(|(alias, fsid, logged)| {
            if now.iter().any(|(a, f)| a == alias && same_fsid(f, fsid)) {
                return true;
            }
            let path = format!("{root}{alias}");
            let Some(i) = self.data.iter().position(|(p, _)| *p == path) else { return false };
            match unmount_at(&path, &self.data[i].1) {
                Err(e) if !matches!(e.raw_os_error(), Some(libc::ENOENT) | Some(libc::EINVAL)) => {
                    if !std::mem::replace(logged, true) {
                        tlog!("{} drive {alias} gone or replaced; sandbox alias busy errno={} ({e}), retrying every {DRIVE_SYNC_MS} ms: {path}",
                            self.tid, e.raw_os_error().unwrap_or(0));
                    }
                    true
                }
                _ => {
                    tlog!("{} drive {alias} gone or replaced; sandbox alias UNMOUNTED: {path}", self.tid);
                    self.data.remove(i);
                    self.remove_dirs(&path);
                    false
                }
            }
        });
        for (alias, fsid) in now.iter().filter(|_| !crate::shutdown::sleeping()) {
            if !drives.iter().any(|(a, ..)| a == alias) {
                let tries = self.drive_tries.iter().filter(|a| *a == alias).count();
                if tries >= DRIVE_MOUNT_TRIES {
                    continue;
                }
                tlog!("{} drive {alias} plugged during the game", self.tid);
                if self.mount_dir(&format!("{root}{alias}"), alias, 0) {
                    self.drive_tries.retain(|a| a != alias);
                    drives.push((alias.clone(), *fsid, false));
                } else {
                    self.drive_tries.push(alias.clone());
                }
            }
        }
        self.drives = Some(drives);
    }

    /// Rest mode: our sandbox USB/ext aliases out, never forced. They leave `drives`, so the drive
    /// sync after rest mode mounts them back. True when none is left.
    fn unmount_drives(&mut self, log: bool) -> bool {
        let Some(root) = self.lib.as_deref().map(sandbox_dir) else { return true };
        let mut left = false;
        for (path, fsid) in self.data.clone().into_iter().rev() {
            let Some(alias) = path.strip_prefix(&root).filter(|a| crate::storage::ejectable(a)) else { continue };
            match unmount_at(&path, &fsid) {
                Err(e) if !matches!(e.raw_os_error(), Some(libc::ENOENT) | Some(libc::EINVAL)) => {
                    left = true;
                    if log {
                        tlog!("{} rest mode: sandbox alias busy errno={} ({e}): {path}", self.tid, e.raw_os_error().unwrap_or(0));
                    }
                    continue;
                }
                Ok(()) => tlog!("{} rest mode: sandbox alias UNMOUNTED: {path}", self.tid),
                Err(_) => {}
            }
            self.data.retain(|(p, _)| *p != path);
            self.remove_dirs(&path);
            if let Some(d) = self.drives.as_mut() {
                d.retain(|(a, ..)| a != alias);
            }
        }
        !left
    }

    /// Strategy 1, one non-blocking check: once <x>/common/lib is ShellCore's mount point, our
    /// unionfs on it. False when the sandbox vanished with nothing of ours in it.
    fn ready_step(&mut self, name: &str) -> bool {
        let Some((t0, mut lib_done)) = self.ready else { return true };
        let tid = self.tid.clone();
        let waited = now_ms() - t0;
        // An installed title's backport: as soon as /app0 is nsfs, before the eboot.bin loads.
        self.redirect(name, "sandbox");
        if lib_done {
        } else if let Some(lib) = self.lib.clone().or_else(|| find_lib(name)) {
            self.lib = Some(lib.clone());
            if let Ok(t) = top_mount(&lib) {
                if t.on == lib {
                    match self.srcs.iter().position(|x| is_our_overlay(&t, x)) {
                        None if self.srcs.is_empty() => self.mount_bare(&lib),
                        Some(i) if i + 1 == self.srcs.len() => {
                            self.overlaid = true;
                            tlog!("{tid} common/lib already has our overlay: {lib}")
                        }
                        Some(i) => {
                            self.overlaid = true;
                            tlog!("{tid} common/lib has our layer {}; mounting the rest", self.srcs[i]);
                            self.mount(i + 1, "sandbox");
                        }
                        // SMP track_sandbox_layer: another unionfs owns it; leave it alone.
                        None if t.fstype == "unionfs" => {
                            tlog!("{tid} common/lib occupied by unionfs from {}; not mounting", t.from)
                        }
                        None => {
                            tlog!("{tid} common/lib ready after {waited} ms ({} from {}): {lib}", t.fstype, t.from);
                            self.mount(0, "sandbox");
                        }
                    }
                    lib_done = true;
                }
            }
        }
        self.ready = None;
        if lib_done && self.backport.is_none() {
            return true;
        }
        if waited >= READY_WAIT_MS {
            if !lib_done {
                tlog!("{tid} common/lib not a mount point after {waited} ms (lib={:?}); waiting for exec", self.lib);
            }
            if self.backport.is_some() {
                tlog!("{tid} sandbox /app0 not nsfs after {waited} ms; backport redirects polled until exec");
            }
            return true;
        }
        let root = format!("{SANDBOX_ROOT}/{name}");
        if !is_dir(&root) {
            tlog!("{tid} sandbox vanished while waiting: {root}");
            if std::mem::take(&mut self.kstuff) {
                kstuff_no_exec(&tid, "sandbox vanished before exec");
            }
            if self.layers.is_empty() && self.data.is_empty() && self.redirected.is_none() {
                return false;
            }
            // Something of ours is in it already: the cleanup takes it.
            self.backport = None;
            self.cleanup = Some((now_ms() + CLEANUP_TIMEOUT_MS, 0));
            return true;
        }
        self.ready = Some((t0, lib_done));
        true
    }

    /// SMP cleanup_fakelib_mount + unmount_sandbox_layer: our layers, newest first, never forced.
    /// A covered layer goes by fsid, never by path. Errno of the first that stays, None when all gone.
    fn unmount_pass(&mut self) -> Option<i32> {
        // The backport redirects: deleted only in their own namespace, never forced (nsfs.rs).
        let busy = self.redirected.as_deref().and_then(nsfs::release);
        if busy.is_none() {
            self.redirected = None;
        }
        let Some(lib) = self.lib.clone() else {
            self.layers.clear();
            return busy;
        };
        let mut first_err = self.unmount_data().or(busy);
        while let Some(fsid) = self.layers.pop() {
            let rc = match top_mount(&lib) {
                Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT) | Some(libc::ENOTDIR)) => {
                    // The sandbox is gone; only the fsid can still name a lingering layer.
                    unmount_fsid(&fsid)
                }
                Err(e) => Err(e),
                Ok(t) if t.on == lib && same_fsid(&t.fsid, &fsid) => sys::unmount(&lib, 0),
                Ok(_) => unmount_fsid(&fsid),
            };
            match rc {
                Ok(()) => tlog!("{} overlay UNMOUNTED: {lib}", self.tid),
                Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT) | Some(libc::EINVAL)) => {
                    tlog!("{} overlay already gone: {lib}", self.tid)
                }
                Err(e) => {
                    // Busy: keep it and every layer below it, so the order stays newest first.
                    first_err.get_or_insert(e.raw_os_error().unwrap_or(libc::EIO));
                    self.layers.push(fsid);
                    break;
                }
            }
        }
        first_err
    }

    /// Logs what keeps each mount we still hold busy: a mount under or over it, else an open file.
    fn log_holders(&self) {
        let all = all_mounts();
        let lib = self.lib.as_deref().unwrap_or_default();
        for (path, fsid) in self.data.iter().map(|(p, f)| (p.as_str(), f)).chain(self.layers.iter().map(|f| (lib, f))) {
            let under = format!("{path}/");
            let mut n = 0;
            for m in all.iter().filter(|m| m.on.starts_with(&under) || (m.on == path && !same_fsid(&m.fsid, fsid))) {
                tlog!("{} {path}: busy, held by {} on {} (from {})", self.tid, m.fstype, m.on, m.from);
                n += 1;
            }
            if n == 0 {
                tlog!("{} {path}: busy, no mount on or under it: an open file holds it", self.tid);
            }
        }
    }
}

/// A sandbox whose session ended with our overlay over ShellCore's common/lib (poll_rests).
struct Rest {
    name: String,
    tid: String,
    lib: String,
    /// now_ms of the next look.
    next: u64,
    tries: u32,
    /// The last look found only ShellCore's nullfs.
    seen: bool,
}

/// The mounts of `all` at or under the sandbox dir `root`.
fn mounts_in<'a>(all: &'a [Top], root: &str) -> Vec<&'a Top> {
    all.iter().filter(|m| m.on.strip_prefix(root).is_some_and(|r| r.is_empty() || r.starts_with('/'))).collect()
}

/// The sandbox's mounts are down to ShellCore's own nullfs on `lib`.
fn only_system_lib(left: &[&Top], lib: &str) -> bool {
    matches!(left, [m] if m.on == lib && m.fstype == "nullfs" && m.from == SYSTEM_LIB)
}

/// The dirs of `made` at or above `gone`, minus any still above a `mounted` path; deepest first.
fn dirs_to_remove(made: &[String], gone: &str, mounted: &[&str]) -> Vec<String> {
    let within = |p: &str, d: &str| p == d || p.strip_prefix(d).is_some_and(|r| r.starts_with('/'));
    let mut v: Vec<String> = made.iter().filter(|d| within(gone, d) && !mounted.iter().any(|m| within(m, d))).cloned().collect();
    v.sort_by_key(|d| std::cmp::Reverse(d.len()));
    v
}

/// SMP unmount_unreachable_usb_layer: unmount("FSID:<a>:<b>", MNT_BYFSID); selects only that mount.
fn unmount_fsid(fsid: &libc::fsid_t) -> io::Result<()> {
    let ids: [i32; 2] = unsafe { std::mem::transmute_copy(fsid) };
    sys::unmount(&format!("FSID:{}:{}", ids[0], ids[1]), libc::MNT_BYFSID)
}

/// Unmounts our mount at `path`: by path while it is on top there, else by its fsid.
fn unmount_at(path: &str, fsid: &libc::fsid_t) -> io::Result<()> {
    match top_mount(path) {
        Ok(t) if t.on == path && same_fsid(&t.fsid, fsid) => sys::unmount(path, 0),
        _ => unmount_fsid(fsid),
    }
}

/// The mounted /mnt/usbN and /mnt/extN with the fsid of their top (newest) mount; a replug changes it.
/// None: the mount table could not be read.
fn drive_volumes() -> Option<Vec<(String, libc::fsid_t)>> {
    let mut v: Vec<(String, libc::fsid_t)> = Vec::new();
    for t in try_mounts()?.into_iter().filter(|t| crate::storage::ejectable(&t.on) || t.on == "/mnt/ext1") {
        v.retain(|(a, _)| *a != t.on);
        v.push((t.on, t.fsid));
    }
    Some(v)
}

/// <sandbox> of its <sandbox>/<x>/common/lib.
fn sandbox_dir(lib: &str) -> String {
    lib.rsplitn(4, '/').last().unwrap_or(lib).to_string()
}

fn kev(ident: usize, filter: i16, flags: u16, fflags: u32) -> libc::kevent {
    let mut k: libc::kevent = unsafe { std::mem::zeroed() };
    k.ident = ident;
    k.filter = filter;
    k.flags = flags;
    k.fflags = fflags;
    k
}

fn kevent_add(kq: i32, k: libc::kevent) -> io::Result<()> {
    if unsafe { libc::kevent(kq, &k, 1, std::ptr::null_mut(), 0, std::ptr::null()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn alive(pid: libc::pid_t) -> bool {
    unsafe { libc::kill(pid, 0) == 0 || errno() == libc::EPERM }
}

struct Watcher {
    kq: i32,
    titles: Arc<Mutex<HashSet<String>>>,
    /// Title ids with a live session; the scan loop pauses while it is non-empty.
    running: Arc<Mutex<HashSet<String>>>,
    /// Entries of /mnt/sandbox at the last listing.
    known: HashSet<String>,
    /// Keyed by sandbox dir name ("PPSA00000_000").
    sessions: HashMap<String, Session>,
    rests: Vec<Rest>,
    /// SysCore descendants that exec'd without a title id yet: (pid, give-up time).
    pending: Vec<(libc::pid_t, u64)>,
    /// now_ms of the next drive alias sync (poll_drives).
    next_sync: u64,
}

/// Blocking. Overlays the cache fakelib for launches of `titles`; keeps `running` = live sessions.
pub fn watch(titles: Arc<Mutex<HashSet<String>>>, running: Arc<Mutex<HashSet<String>>>) {
    let kq = unsafe { libc::kqueue() };
    if kq < 0 {
        tlog!("kqueue failed: {}", io::Error::last_os_error());
        return;
    }
    match find_pid("SceSysCore.elf") {
        Some(pid) => {
            let fl = (libc::NOTE_FORK | libc::NOTE_EXEC | libc::NOTE_TRACK) as u32;
            let k = kev(pid as usize, libc::EVFILT_PROC, libc::EV_ADD | libc::EV_ENABLE | libc::EV_CLEAR, fl);
            match kevent_add(kq, k) {
                Ok(()) => tlog!("watching SceSysCore pid={pid} (NOTE_FORK|NOTE_EXEC|NOTE_TRACK)"),
                Err(e) => tlog!("SceSysCore pid={pid} proc watch failed: {e}"),
            }
        }
        None => tlog!("SceSysCore.elf not found; no exec fallback"),
    }
    let root = CString::new(SANDBOX_ROOT).unwrap();
    let fd = unsafe { libc::open(root.as_ptr(), libc::O_RDONLY) };
    let fl = (libc::NOTE_WRITE | libc::NOTE_DELETE | libc::NOTE_RENAME | libc::NOTE_REVOKE) as u32;
    let vnode_ok = fd >= 0
        && kevent_add(kq, kev(fd as usize, libc::EVFILT_VNODE, libc::EV_ADD | libc::EV_ENABLE | libc::EV_CLEAR, fl))
            .map_err(|e| tlog!("{SANDBOX_ROOT} vnode watch failed: {e}"))
            .is_ok();
    if fd < 0 {
        tlog!("open {SANDBOX_ROOT} failed: {}", io::Error::last_os_error());
    }
    // prepare_sleep's wake-up; without it the loop polls every RETRY_MS.
    let user_ok = kevent_add(kq, kev(WAKE_ID, libc::EVFILT_USER, libc::EV_ADD | libc::EV_CLEAR, 0))
        .map_err(|e| tlog!("EVFILT_USER wake-up failed: {e}; polling every {RETRY_MS} ms"))
        .is_ok();
    WAKE_KQ.store(if user_ok { kq } else { -1 }, Ordering::SeqCst);
    tlog!("watching {SANDBOX_ROOT} ({})", if vnode_ok { "EVFILT_VNODE" } else { "polling every 250 ms" });
    let known = list(SANDBOX_ROOT).unwrap_or_default().into_iter().collect();
    let mut w = Watcher { kq, titles, running, known, sessions: HashMap::new(), rests: Vec::new(), pending: Vec::new(), next_sync: 0 };
    w.adopt();
    w.poll_cleanups();
    w.publish();
    let mut events: [libc::kevent; 16] = unsafe { std::mem::zeroed() };
    loop {
        let now = now_ms();
        let asleep = SLEEP_REQ.lock().unwrap().as_ref().is_some_and(|r| r.left.as_ref().is_none_or(|l| !l.is_empty()));
        let mut wait: Option<u64> = (!vnode_ok || !user_ok || asleep).then_some(RETRY_MS);
        if !w.pending.is_empty() || w.sessions.values().any(|s| s.backport.is_some()) {
            wait = Some(wait.map_or(PENDING_POLL_MS, |x| x.min(PENDING_POLL_MS)));
        }
        if w.sessions.values().any(|s| s.ready.is_some()) {
            wait = Some(wait.map_or(READY_POLL_MS, |x| x.min(READY_POLL_MS)));
        }
        if w.sessions.values().any(Session::live) {
            let d = w.next_sync.saturating_sub(now);
            wait = Some(wait.map_or(d, |x| x.min(d)));
        }
        for s in w.sessions.values() {
            if s.kstuff {
                let d = (s.seen + PENDING_TIMEOUT_MS).saturating_sub(now);
                wait = Some(wait.map_or(d, |x| x.min(d)));
            }
            if let Some((_, next)) = s.cleanup {
                let d = next.saturating_sub(now);
                wait = Some(wait.map_or(d, |x| x.min(d)));
            }
        }
        for r in &w.rests {
            let d = r.next.saturating_sub(now);
            wait = Some(wait.map_or(d, |x| x.min(d)));
        }
        let ts = wait.map(|ms| libc::timespec { tv_sec: (ms / 1000) as _, tv_nsec: ((ms % 1000) * 1_000_000) as _ });
        let tsp = ts.as_ref().map_or(std::ptr::null(), |t| t as *const _);
        let n = unsafe { libc::kevent(kq, std::ptr::null(), 0, events.as_mut_ptr(), events.len() as i32, tsp) };
        if n < 0 {
            if errno() == libc::EINTR {
                continue;
            }
            tlog!("kevent wait failed: {}; launch watcher restarts", io::Error::last_os_error());
            WAKE_KQ.store(-1, Ordering::SeqCst);
            unsafe {
                if fd >= 0 {
                    libc::close(fd);
                }
                libc::close(kq);
            }
            return;
        }
        // The sandbox dir is the earlier signal: handle it before execs from the same batch.
        let events = &events[..n as usize];
        if !vnode_ok || events.iter().any(|e| e.filter == libc::EVFILT_VNODE) {
            w.on_sandbox_change();
        }
        for e in events {
            if e.filter == libc::EVFILT_PROC {
                let pid = e.ident as libc::pid_t;
                if e.fflags & libc::NOTE_TRACKERR as u32 != 0 {
                    tlog!("NOTE_TRACKERR pid={pid}");
                }
                if e.fflags & libc::NOTE_EXEC as u32 != 0 {
                    w.on_exec(pid);
                }
                if e.fflags & libc::NOTE_EXIT as u32 != 0 {
                    w.on_exit(pid, e.data as i32);
                }
            }
        }
        w.poll_ready();
        w.poll_pending();
        w.poll_redirects();
        w.poll_drives();
        w.poll_kstuff();
        w.poll_cleanups();
        w.poll_rests();
        w.publish();
        w.poll_sleep();
    }
}

/// Titles whose session ended since `soft::queue_sizes` last took them.
pub static EXITED: Mutex<Vec<String>> = Mutex::new(Vec::new());

impl Watcher {
    fn titles(&self) -> HashSet<String> {
        self.titles.lock().unwrap().clone()
    }

    /// running = the title ids of the live sessions (a session ends after its cleanup; a stale one
    /// stays out).
    fn publish(&self) {
        let now: HashSet<String> = self.sessions.values().filter(|s| !s.stale()).map(|s| s.tid.clone()).collect();
        let mut r = self.running.lock().unwrap();
        // A session that ended wrote into its cache: its size is walked again (`soft::queue_sizes`).
        EXITED.lock().unwrap().extend(r.difference(&now).cloned());
        if *r != now {
            tlog!("running: {:?}", now);
            *r = now;
        }
    }

    /// At start and after a watcher restart: takes over the sandboxes holding our layers or mounts
    /// from a previous copy or watcher, so their NOTE_EXIT still unmounts them.
    fn adopt(&mut self) {
        let names: Vec<String> = self.known.iter().cloned().collect();
        let titles = self.titles();
        let mut all = None;
        for name in names {
            let Some(tid) = sandbox_tid(&name).map(str::to_string) else { continue };
            let Some(lib) = find_lib(&name) else { continue };
            let all = all.get_or_insert_with(all_mounts);
            let ours = our_srcs(&tid);
            let mut s = Session::new(&tid);
            s.srcs.clear();
            // ponytail: no new redirects after a restart; the ones nsfs.rs still records are released.
            s.backport = None;
            // Adopted mid-game: its exec is not seen, so no kstuff verdict.
            s.kstuff = false;
            s.redirected = nsfs::has(&name).then(|| name.clone());
            for m in all.iter().filter(|m| m.on == lib) {
                if let Some(src) = ours.iter().find(|x| is_our_overlay(m, x)) {
                    s.layers.push(m.fsid);
                    s.srcs.push(src.clone());
                    s.overlaid = true;
                }
            }
            // Ours only: from == the alias itself (ShellCore's own /data is from /user/data).
            let root = format!("{SANDBOX_ROOT}/{name}");
            for from in crate::storage::mount_points() {
                let path = format!("{root}{from}");
                for m in all.iter().filter(|m| m.on == path && m.fstype == "nullfs" && m.from == from) {
                    s.data.push((path.clone(), m.fsid));
                }
            }
            // The fonts and /app0/kraken too: left behind they hang the sandbox teardown like /data.
            let path = format!("{root}{FONTS}");
            for m in all.iter().filter(|m| m.on == path && m.fstype == "nullfs" && m.from == FONTS) {
                s.data.push((path.clone(), m.fsid));
            }
            // Our writable /app0 before /app0/kraken (data unmounts last-in first). Not for an
            // installed title: its /app0 can be the system's own rw nullfs. Nor for any other /app0
            // that is writable without us (`our_app0`), as a homebrew folder's is.
            let (path, from) = (format!("{root}/app0"), format!("/system_ex/app/{tid}"));
            if titles.contains(&tid) && !matches!(crate::cache::stamp_kind(&tid).as_deref(), Some(crate::cache::STAMP_INSTALLED | crate::cache::STAMP_PS4PKG)) {
                for fsid in our_app0(all, &path, &from) {
                    s.data.push((path.clone(), fsid));
                }
            }
            let pkg_dir = crate::cache::pkg_source(&tid)
                .and_then(|p| std::path::Path::new(&p).parent().and_then(|d| d.to_str()).map(str::to_string));
            if let Some(from) = pkg_dir {
                let path = format!("{root}/app0/{}", crate::cache::PKG_MOUNT_DIR);
                for m in all.iter().filter(|m| m.on == path && m.fstype == "nullfs" && m.from == from) {
                    s.data.push((path.clone(), m.fsid));
                }
            }
            // No overlay: still ours with our sandbox mounts in it, or a title of ours running in it.
            if s.layers.is_empty() && s.data.is_empty() && s.redirected.is_none()
                && !(titles.contains(&tid) && find_title_pid(&tid).is_some())
            {
                continue;
            }
            s.lib = Some(lib.clone());
            // ponytail: only the first process of the title is adopted; a second one is not waited for.
            match find_title_pid(&tid) {
                Some(pid) => {
                    let k = kev(pid as usize, libc::EVFILT_PROC, libc::EV_ADD | libc::EV_ENABLE | libc::EV_CLEAR, libc::NOTE_EXIT as u32);
                    match kevent_add(self.kq, k) {
                        Ok(()) => s.pids.push(pid),
                        Err(e) => {
                            tlog!("{tid} adopted exit watch pid={pid} failed: {e}; cleaning up");
                            s.cleanup = Some((now_ms() + CLEANUP_TIMEOUT_MS, 0));
                        }
                    }
                }
                None if std::path::Path::new(&root).is_dir() && s.data.is_empty() => {
                    // ponytail: a game still starting is missed; its layers stay until the sandbox
                    // dir goes. A stale dir keeps the scan paused.
                    tlog!("{tid} adopted {name}: no game process found; keeping until the sandbox goes");
                }
                None if std::path::Path::new(&root).is_dir() => {
                    // The game exited while no watcher ran: our mounts hang the teardown, so the dir
                    // never goes. Exit cleanup after the grace (poll_cleanups).
                    tlog!("{tid} adopted {name}: no game process found, {} sandbox mount(s) left; cleaning up", s.data.len());
                    let now = now_ms();
                    s.no_pid = true;
                    s.grace = Some(now + EXIT_GRACE_MS);
                    s.cleanup = Some((now + EXIT_GRACE_MS + CLEANUP_TIMEOUT_MS, now + RETRY_MS));
                }
                None => {
                    tlog!("{tid} adopted {name}: sandbox dir gone; cleaning up");
                    s.cleanup = Some((now_ms() + CLEANUP_TIMEOUT_MS, 0));
                }
            }
            tlog!("{tid} adopted {name}: {} layer(s), {} data mount(s) on {lib}, pids={:?}",
                s.layers.len(), s.data.len(), s.pids);
            self.sessions.insert(name, s);
        }
    }

    /// New "<TID>_<n>" of ours -> fast path; a vanished one -> unmount its overlay.
    fn on_sandbox_change(&mut self) {
        let Ok(names) = list(SANDBOX_ROOT) else { return };
        let names: HashSet<String> = names.into_iter().collect();
        let titles = self.titles();
        let new: Vec<String> = names.difference(&self.known).cloned().collect();
        let gone: Vec<String> = self.known.difference(&names).cloned().collect();
        self.known = names;
        for name in gone {
            if let Some(s) = self.sessions.get_mut(&name) {
                tlog!("{} sandbox gone: {name}", s.tid);
                if std::mem::take(&mut s.kstuff) {
                    kstuff_no_exec(&s.tid, "sandbox gone without exec");
                }
                s.grace = None;
                s.backport = None;
                s.ready = None;
                s.cleanup.get_or_insert((now_ms() + CLEANUP_TIMEOUT_MS, 0));
            }
        }
        for name in new {
            if let Some(tid) = sandbox_title(&name, &titles) {
                self.fast_mount(&name, &tid);
            }
        }
    }

    /// Strategy 1: a session on the fast path (Session::ready_step, up to READY_WAIT_MS).
    fn fast_mount(&mut self, name: &str, tid: &str) {
        tlog!("{tid} sandbox seen: {SANDBOX_ROOT}/{name}");
        // Pause the scan before the first mount (a queued purge could run before publish).
        self.running.lock().unwrap().insert(tid.to_string());
        if let Some(mut old) = self.sessions.remove(name) {
            tlog!("{tid} stale session on {name}, unmounting it first");
            old.recheck_exits();
            old.unmount_pass();
        }
        let mut s = Session::new(tid);
        s.ready = Some((s.seen, false));
        if s.ready_step(name) {
            self.sessions.insert(name.to_string(), s);
        }
    }

    /// The fast paths still waiting for common/lib (or an installed title's nsfs /app0).
    fn poll_ready(&mut self) {
        let mut gone = Vec::new();
        for (name, s) in self.sessions.iter_mut().filter(|(_, s)| s.ready.is_some()) {
            if !s.ready_step(name) {
                gone.push(name.clone());
            }
        }
        for name in gone {
            self.sessions.remove(&name);
        }
    }

    /// Every DRIVE_SYNC_MS, live sessions: a pid gone without NOTE_EXIT ends like on_exit, and the
    /// sandbox drive aliases follow the plugged drives.
    fn poll_drives(&mut self) {
        let now = now_ms();
        if now < self.next_sync {
            return;
        }
        self.next_sync = now + DRIVE_SYNC_MS;
        let dead: Vec<libc::pid_t> = self.sessions.values().filter(|s| s.live())
            .filter_map(|s| s.pids.iter().copied().find(|&p| !alive(p))).collect();
        for pid in dead {
            // ponytail: the real status is unknown (no NOTE_EXIT); logged as exited with 0.
            self.on_exit(pid, 0);
        }
        if !self.sessions.values().any(|s| s.live() && s.drives.is_some()) {
            return;
        }
        // A failed read is not "every drive gone": the aliases stay until the next tick.
        let Some(volumes) = drive_volumes() else { return };
        for s in self.sessions.values_mut().filter(|s| s.live()) {
            s.sync_drives(&volumes);
        }
    }

    fn on_exec(&mut self, pid: libc::pid_t) {
        if self.pending.iter().any(|p| p.0 == pid) {
            return;
        }
        match title_of(pid) {
            Some(tid) => {
                if self.titles().contains(&tid) {
                    self.attach(pid, &tid);
                }
            }
            None if alive(pid) && self.pending.len() < PENDING_MAX => {
                self.pending.push((pid, now_ms() + PENDING_TIMEOUT_MS));
            }
            None => {}
        }
    }

    /// SMP: exec pids whose title id was not known yet are repolled until they get one.
    fn poll_pending(&mut self) {
        let now = now_ms();
        let mut found = Vec::new();
        self.pending.retain(|&(pid, deadline)| match title_of(pid) {
            Some(tid) => {
                found.push((pid, tid));
                false
            }
            None => now < deadline && alive(pid),
        });
        let titles = self.titles();
        for (pid, tid) in found {
            if titles.contains(&tid) {
                self.attach(pid, &tid);
            }
        }
    }

    /// Backport redirects still waiting for an nsfs /app0: retried until the exec, given up
    /// PENDING_TIMEOUT_MS after the sandbox was seen.
    fn poll_redirects(&mut self) {
        let now = now_ms();
        for (name, s) in self.sessions.iter_mut().filter(|(_, s)| s.backport.is_some() && s.ready.is_none()) {
            if now.saturating_sub(s.seen) >= PENDING_TIMEOUT_MS {
                tlog!("{} no nsfs /app0 and no exec {PENDING_TIMEOUT_MS} ms after sandbox seen; no backport redirects: {name}", s.tid);
                s.backport = None;
                continue;
            }
            s.redirect(name, "poll");
        }
    }

    /// Fake-signed launches with no exec PENDING_TIMEOUT_MS after the session started: kstuff_no_exec.
    fn poll_kstuff(&mut self) {
        let now = now_ms();
        for s in self.sessions.values_mut().filter(|s| s.kstuff && now.saturating_sub(s.seen) >= PENDING_TIMEOUT_MS) {
            s.kstuff = false;
            kstuff_no_exec(&s.tid, &format!("no exec {PENDING_TIMEOUT_MS} ms after sandbox seen"));
        }
    }

    /// Strategy 2 (SMP sm_fakelib_game_on_exec): an exec of our title. Mounts what is missing and
    /// watches the pid for NOTE_EXIT.
    fn attach(&mut self, pid: libc::pid_t, tid: &str) {
        let name = match self.sessions.iter().find(|(_, s)| s.pids.contains(&pid)) {
            Some((name, _)) => name.clone(),
            None => match resolve_sandbox(tid, &self.sessions.iter().filter(|(_, s)| s.stale()).map(|(n, _)| n.as_str()).collect()) {
                Ok(name) => name,
                Err(e) => {
                    tlog!("{tid} exec pid={pid}: no sandbox ({e})");
                    return;
                }
            },
        };
        let s = self.sessions.entry(name.clone()).or_insert_with(|| Session::new(tid));
        if std::mem::take(&mut s.kstuff) {
            kstuff_started(tid);
        }
        // The last chance for the backport redirects: the eboot.bin is loaded by now (logged).
        s.redirect(&name, "exec");
        if s.lib.is_none() {
            s.lib = find_lib(&name);
        }
        // The exec pass takes over a fast path still waiting, once common/lib is there.
        if s.lib.is_some() {
            s.ready = None;
        }
        let top = s.top_layer();
        s.overlaid |= top.is_some();
        let on_top = top.is_some_and(|i| i + 1 == s.srcs.len());
        tlog!("{tid} exec pid={pid} sandbox={name}: overlay {}", if on_top { "already there" } else { "MISSING" });
        s.grace = None;
        s.no_pid = false;
        s.kept = false;
        if s.cleanup.take().is_some() {
            tlog!("{tid} pending cleanup cancelled by exec");
        }
        match s.lib.clone() {
            None => tlog!("{tid} exec pid={pid}: no <x>/common/lib in {name}"),
            // A reused session: the exit took /data and the USB mounts (mount_dir keeps what is left).
            Some(lib) if on_top => s.mount_data(&lib),
            Some(lib) if s.srcs.is_empty() => s.mount_bare(&lib),
            // A failed overlay still gets /data and /app0/kraken: without them ng cannot open the .pkg.
            Some(lib) if top.is_some() => {
                if !s.mount(top.map_or(0, |i| i + 1), "exec fallback") {
                    s.mount_data(&lib);
                }
            }
            Some(lib) => match top_mount(&lib) {
                Ok(t) if t.on == lib && t.fstype == "unionfs" => {
                    tlog!("{tid} common/lib occupied by unionfs from {}; not mounting", t.from)
                }
                _ => {
                    if !s.mount(0, "exec fallback") {
                        s.mount_data(&lib);
                    }
                }
            },
        }
        if !s.pids.contains(&pid) {
            // SMP register_game_exit_watch: EV_ADD replaces the tracked knote's fflags.
            let k = kev(pid as usize, libc::EVFILT_PROC, libc::EV_ADD | libc::EV_ENABLE | libc::EV_CLEAR, libc::NOTE_EXIT as u32);
            if let Err(e) = kevent_add(self.kq, k) {
                tlog!("{tid} exit watch pid={pid} failed: {e}");
            }
            // Gone before the watch (ESRCH, e.g. an adopted-grace pid): no NOTE_EXIT will come.
            if alive(pid) {
                s.pids.push(pid);
            } else if s.pids.is_empty() {
                tlog!("{tid} pid={pid} already exited; cleaning up: {name}");
                s.cleanup = Some((now_ms() + CLEANUP_TIMEOUT_MS, 0));
            }
            // Restore snd0info shortly after launch in case ShellCore rewrote it on startup.
            crate::register::spawn_snd0info(&tid, 1500);
        }
    }

    /// Strategy 3: the title's last process exited, unmount so ShellCore can tear the sandbox down.
    fn on_exit(&mut self, pid: libc::pid_t, status: i32) {
        self.pending.retain(|p| p.0 != pid);
        let now = now_ms();
        let status = crate::crash::exit_status(status);
        for (name, s) in self.sessions.iter_mut().filter(|(_, s)| s.pids.contains(&pid)) {
            tlog!("{} exit pid={pid} sandbox={name}: {status}", s.tid);
            if !crate::crash::check(&s.tid, pid, &status, "at exit") {
                s.exits.push((pid, status.clone(), now));
            }
            // alive() also drops a pid whose NOTE_EXIT was missed.
            s.pids.retain(|&p| p != pid && alive(p));
            if !s.pids.is_empty() {
                tlog!("{} still running pids={:?}; session kept: {name}", s.tid, s.pids);
                continue;
            }
            // snd0info now, not after EXIT_GRACE_MS.
            crate::register::spawn_snd0info(&s.tid, 200);
            // Our nullfs mounts in the sandbox hang ShellCore's teardown (the console powers off):
            // they go now, never later. Only the overlay waits; an exec gets them back (attach).
            let wait = match s.unmount_data() {
                None => EXIT_GRACE_MS,
                Some(code) => {
                    tlog!("{} sandbox mount busy on exit errno={code}; cleaning up now: {name}", s.tid);
                    0
                }
            };
            s.grace = (wait > 0).then_some(now + wait);
            s.cleanup.get_or_insert((now + wait + CLEANUP_TIMEOUT_MS, now + wait.min(RETRY_MS)));
        }
    }

    /// prepare_sleep's request: once, SIGKILL to the USB-backed games; every pass, the sandbox
    /// aliases out. `left`: a killed title until its session ends, a session with a busy alias.
    fn poll_sleep(&mut self) {
        let mut g = SLEEP_REQ.lock().unwrap();
        let Some(req) = g.as_mut() else { return };
        if req.left.as_ref().is_some_and(Vec::is_empty) {
            return;
        }
        let first = req.killed.is_none();
        let killed = req.killed.get_or_insert_with(|| {
            let table = crate::web::mount_table().unwrap_or_else(|e| {
                tlog!("rest mode: mount table failed ({e}); no game stopped");
                Vec::new()
            });
            let images = crate::image::mounts();
            let mut v = Vec::new();
            for (name, s) in self.sessions.iter().filter(|(_, s)| !s.pids.is_empty()) {
                if !crate::storage::usb_backed(&s.tid, &table, &images) {
                    continue;
                }
                for &pid in &s.pids {
                    let r = unsafe { libc::kill(pid, libc::SIGKILL) };
                    tlog!("{} rest mode: USB-backed game pid={pid} {}: {name}", s.tid,
                        if r == 0 { "killed".to_string() } else { format!("kill FAILED ({})", io::Error::last_os_error()) });
                }
                v.push(name.clone());
            }
            v
        });
        let mut left: Vec<String> = killed.iter().filter_map(|n| self.sessions.get(n)).map(|s| s.tid.clone()).collect();
        for s in self.sessions.values_mut() {
            if !s.unmount_drives(first) {
                left.push(s.tid.clone());
            }
        }
        left.sort();
        left.dedup();
        req.left = Some(left);
        SLEEP_DONE.notify_all();
    }

    /// SMP schedule_fakelib_cleanup: EBUSY retried every RETRY_MS for CLEANUP_TIMEOUT_MS, then the
    /// session is kept and retried every KEPT_RETRY_MS. Never MNT_FORCE. Dropped once all is gone.
    fn poll_cleanups(&mut self) {
        let now = now_ms();
        let mut done = Vec::new();
        let mut started = Vec::new();
        for (name, s) in self.sessions.iter_mut() {
            let Some((mut deadline, next)) = s.cleanup else { continue };
            if now < next {
                continue;
            }
            if let Some(end) = s.grace {
                // Adopted with no pid: a game still starting gets the grace to show up (attach cancels
                // the cleanup). ponytail: one that takes longer loses its sandbox mounts.
                if s.no_pid && now < end {
                    if let Some(pid) = find_title_pid(&s.tid) {
                        started.push((pid, s.tid.clone()));
                    }
                    s.cleanup = Some((deadline, now + RETRY_MS));
                    continue;
                }
                // A real exit: ShellCore's teardown takes our overlay with common/lib. A spawn keeps it.
                if now < end && s.top_layer().is_some() {
                    s.cleanup = Some((deadline, now + RETRY_MS));
                    continue;
                }
                tlog!("{} no exec after exit ({}); cleaning up: {name}", s.tid,
                    if now < end { "overlay taken down" } else { "wait over" });
                s.grace = None;
                deadline = now + CLEANUP_TIMEOUT_MS;
            }
            let first = deadline.saturating_sub(now) + RETRY_MS > CLEANUP_TIMEOUT_MS;
            match s.unmount_pass() {
                None => {
                    tlog!("{} cleanup done: {name}", s.tid);
                    done.push(name.clone());
                }
                // Gone layers answer ENOENT/EINVAL, so a kept session ends once they are gone.
                Some(_) if s.kept => {
                    s.no_game = find_title_pid(&s.tid).is_none();
                    s.cleanup = Some((deadline, now + KEPT_RETRY_MS));
                }
                Some(libc::EBUSY) if now < deadline => {
                    if first {
                        tlog!("{} overlay busy, retrying for {} ms: {name}", s.tid, CLEANUP_TIMEOUT_MS);
                    }
                    s.cleanup = Some((deadline, now + RETRY_MS));
                }
                Some(code) => {
                    let pid = find_title_pid(&s.tid);
                    tlog!("{} cleanup FAILED errno={code}; {} layer(s), {} sandbox mount(s) left on {:?}, title pid {:?}; session kept, retried every {KEPT_RETRY_MS} ms: {name}",
                        s.tid, s.layers.len(), s.data.len(), s.lib, pid);
                    s.log_holders();
                    s.kept = true;
                    s.no_game = pid.is_none();
                    s.cleanup = Some((deadline, now + KEPT_RETRY_MS));
                    if s.stale() {
                        tlog!("{} game gone, only sandbox nullfs left: no longer running (scan, launch and quit go on); unmount retried every {KEPT_RETRY_MS} ms: {name}", s.tid);
                    }
                }
            }
        }
        for (pid, tid) in started {
            tlog!("{tid} adopted session: game pid={pid} found; watching it");
            self.attach(pid, &tid);
        }
        for name in done {
            if let Some(s) = self.sessions.remove(&name) {
                s.recheck_exits();
                if let Some(lib) = s.lib.filter(|_| s.overlaid) {
                    self.rests.retain(|r| r.name != name);
                    self.rests.push(Rest { name, tid: s.tid.clone(), lib, next: now + REST_WAIT_MS, tries: 0, seen: false });
                }
                // SMP sm_game_lifecycle.c: the system rewrites snd0info while a title runs. Own
                // thread: a busy app.db must not hold the watcher.
                crate::register::spawn_snd0info(&s.tid, 0);
            }
        }
    }

    /// ShellCore unmounts common/lib once at an exit: that takes our overlay, and its own nullfs
    /// below stays until the console restarts, with the sandbox dir, which SMP and other tools read
    /// as a running game. It goes here, after the teardown: only as the sandbox's last mount in two
    /// looks in a row, with no process of the title, never forced; then the empty dirs.
    fn poll_rests(&mut self) {
        let now = now_ms();
        let Watcher { rests, sessions, .. } = self;
        if rests.iter().all(|r| now < r.next) {
            return;
        }
        rests.retain_mut(|r| {
            // A new launch in this sandbox: the end of its session brings it back here.
            if sessions.contains_key(&r.name) {
                return false;
            }
            if now < r.next {
                return true;
            }
            r.next = now + REST_WAIT_MS;
            // Started again, in a sandbox of its own: no try is used up while it runs.
            if sessions.values().any(|s| s.tid == r.tid) || find_title_pid(&r.tid).is_some() {
                r.seen = false;
                return true;
            }
            r.tries += 1;
            let root = format!("{SANDBOX_ROOT}/{}", r.name);
            let Some(all) = try_mounts() else {
                r.seen = false;
                return r.tries < REST_TRIES;
            };
            let left = mounts_in(&all, &root);
            if left.is_empty() {
                return false;
            }
            let only = only_system_lib(&left, &r.lib);
            if only && !r.seen {
                r.seen = true;
                return true;
            }
            r.seen = only;
            let why = if !only {
                format!("{} mount(s) left, {} on {}", left.len(), left[0].fstype, left[0].on)
            } else {
                match sys::unmount(&r.lib, 0) {
                    Ok(()) => {
                        tlog!("{} common/lib of the ended sandbox UNMOUNTED: {}", r.tid, r.lib);
                        // <sandbox>/<x>/common/lib up to <sandbox>.
                        for d in std::path::Path::new(&r.lib).ancestors().take(4) {
                            if let Err(e) = std::fs::remove_dir(d) {
                                tlog!("{} sandbox dir kept ({e}): {}", r.tid, d.display());
                                break;
                            }
                        }
                        return false;
                    }
                    Err(e) => format!("unmount failed: {e}"),
                }
            };
            if r.tries < REST_TRIES {
                return true;
            }
            tlog!("{} ended sandbox kept ({why}): {root}", r.tid);
            false
        });
    }
}
