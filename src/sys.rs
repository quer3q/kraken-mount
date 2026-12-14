//! Thin wrappers over the PS5 kernel: mounts, toasts, app launch, and the log.

use std::ffi::CString;
use std::io::{self, Write};

pub const LOG_PATH: &str = "/data/krakenmount/kraken.log";

/// Prints a line to stdout and appends it to /data/krakenmount/kraken.log.
#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => {
        $crate::sys::log_line(&format!($($arg)*))
    };
}

/// kraken.log starts over once it passes this size (no kept copy).
const LOG_MAX: u64 = 1 << 20;
/// Settings `log` (false: stdout only). True until the first config load, so start-up is logged.
pub static LOG_FILE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Milliseconds since boot (CLOCK_MONOTONIC).
pub fn uptime_ms() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64 * 1000 + ts.tv_nsec as u64 / 1_000_000
}

/// `2026-11-19 20:51:03Z [<ms since boot>] `.
fn stamp() -> String {
    let now = unsafe { libc::time(std::ptr::null_mut()) };
    format!("{} [{}] ", utc(now), uptime_ms())
}

/// Unix seconds as `2026-11-19 20:51:03Z`.
pub fn utc(secs: libc::time_t) -> String {
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::gmtime_r(&secs, &mut tm) }.is_null() {
        return "????-??-?? ??:??:??Z".to_string();
    }
    format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}Z", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday,
            tm.tm_hour, tm.tm_min, tm.tm_sec)
}

pub fn log_line(line: &str) {
    let line = stamp() + line;
    // Serialized, so two threads never rotate at once.
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let open = || std::fs::OpenOptions::new().create(true).append(true).open(LOG_PATH);
    let on = LOG_FILE.load(std::sync::atomic::Ordering::Relaxed);
    let mut f = if on { open() } else { Err(io::ErrorKind::Unsupported.into()) };
    if f.as_ref().is_ok_and(|f| f.metadata().is_ok_and(|m| m.len() > LOG_MAX)) {
        f = std::fs::File::create(LOG_PATH);
    }
    if let Ok(mut f) = f {
        let _ = writeln!(f, "{line}");
    }
    drop(guard);
    // stdout is elfldr's socket: once it hangs up, println! would panic (panic=abort ends the payload).
    let _ = writeln!(io::stdout().lock(), "{line}");
}

fn cstr(s: &str) -> io::Result<CString> {
    CString::new(s).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in string"))
}

/// nmount(2) with name/value pairs; an empty value is passed as "\0" (a flag such as "rw").
pub fn nmount(opts: &[(&str, &str)], flags: i32) -> io::Result<()> {
    let opts: Vec<(&str, Option<&str>)> = opts.iter().map(|&(k, v)| (k, Some(v))).collect();
    nmount_opt(&opts, flags)
}

/// nmount(2) like SMP's IOVEC_ENTRY: a None value is passed as (NULL, 0) ("notime", "fnodup"). The
/// kernel's `errmsg`, when given, is added to the error text (the raw errno is then only in the text).
pub fn nmount_opt(opts: &[(&str, Option<&str>)], flags: i32) -> io::Result<()> {
    let mut strings = Vec::with_capacity(opts.len() * 2 + 1);
    for (k, v) in opts {
        strings.push(Some(cstr(k)?));
        strings.push(v.map(cstr).transpose()?);
    }
    strings.push(Some(cstr("errmsg")?));
    let mut msg = [0u8; 256];
    let mut iov: Vec<libc::iovec> = strings
        .iter()
        .map(|s| match s {
            Some(s) => libc::iovec {
                iov_base: s.as_ptr() as *mut libc::c_void,
                iov_len: s.as_bytes_with_nul().len(),
            },
            None => libc::iovec { iov_base: std::ptr::null_mut(), iov_len: 0 },
        })
        .collect();
    iov.push(libc::iovec { iov_base: msg.as_mut_ptr() as *mut libc::c_void, iov_len: msg.len() });
    let rc = unsafe { libc::nmount(iov.as_mut_ptr(), iov.len() as libc::c_uint, flags) };
    if rc != 0 {
        let e = io::Error::last_os_error();
        let m = std::ffi::CStr::from_bytes_until_nul(&msg).map(|c| c.to_string_lossy().into_owned()).unwrap_or_default();
        return Err(if m.is_empty() { e } else { io::Error::new(e.kind(), format!("{e}: {m}")) });
    }
    Ok(())
}

pub fn unmount(path: &str, flags: i32) -> io::Result<()> {
    let p = cstr(path)?;
    if unsafe { libc::unmount(p.as_ptr(), flags) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The SDK / ShadowMountPlus notify_request: 45 reserved bytes, then the message (0xC30 total).
#[repr(C)]
struct NotifyRequest {
    unused: [u8; 45],
    message: [u8; 3075],
}
const _: () = assert!(std::mem::size_of::<NotifyRequest>() == 0xC30);

extern "C" {
    fn sceKernelSendNotificationRequest(
        device: i32,
        req: *mut NotifyRequest,
        size: usize,
        blocking: i32,
    ) -> i32;
}

/// The toast's icon (the tile's), where the notification overlay can read it.
const TOAST_ICON: &str = "/user/data/krakenmount/notify-icon.png";

extern "C" {
    fn sceNotificationSend(user_id: i32, logged_in: bool, payload: *const std::ffi::c_char) -> i32;
}

/// Writes the bundled icon to TOAST_ICON unless it is there already; false if it can't.
fn toast_icon() -> bool {
    // No bundle: an icon written earlier still serves.
    let Some(icon) = crate::bundled("icon0.png") else { return std::path::Path::new(TOAST_ICON).is_file() };
    if std::fs::read(TOAST_ICON).is_ok_and(|b| b == *icon) {
        return true;
    }
    let tmp = format!("{TOAST_ICON}.{}.tmp", std::process::id());
    std::fs::create_dir_all("/user/data/krakenmount").is_ok() && write_atomic(TOAST_ICON, &tmp, &icon, None, false).is_ok()
}

/// `bytes` into `tmp`, then a rename over `path` (`tmp` on the same file system): a cut write never leaves half a file.
/// `mode` is the file's mode (None: the create default 0666), `sync` an fsync before the rename. A failure removes `tmp`.
pub fn write_atomic(
    path: impl AsRef<std::path::Path>,
    tmp: impl AsRef<std::path::Path>,
    bytes: &[u8],
    mode: Option<u32>,
    sync: bool,
) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let (path, tmp) = (path.as_ref(), tmp.as_ref());
    let r = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode.unwrap_or(0o666))
        .open(tmp)
        // Set again: a leftover temp file keeps its old mode through open().
        .and_then(|f| match mode {
            Some(m) => f.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(m)).map(|()| f),
            None => Ok(f),
        })
        .and_then(|mut f| f.write_all(bytes).and_then(|()| if sync { f.sync_all() } else { Ok(()) }))
        .and_then(|()| std::fs::rename(tmp, path));
    if r.is_err() {
        let _ = std::fs::remove_file(tmp);
    }
    r
}

/// A Unix time as `2000-01-01T12:00:00.000Z` (Howard Hinnant's days-to-civil).
fn utc_time(secs: u64) -> String {
    let (days, rem) = (secs / 86_400, secs % 86_400);
    let z = days as i64 + 719_468;
    let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let (h, m, s) = (rem / 3600, rem / 60 % 60, rem % 60);
    format!("{year:04}-{month:02}-{day:02}T{h:02}:{m:02}:{s:02}.000Z")
}

/// SMP's toast shape (its TOASTS.md): InteractiveToastTemplateB with our icon, no action.
fn toast_json(msg: &str, now: u64) -> String {
    use std::sync::atomic::{AtomicU32, Ordering};
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let id = format!("{now}{:03}", SEQ.fetch_add(1, Ordering::Relaxed) % 1000);
    serde_json::json!({
        "rawData": {
            "viewTemplateType": "InteractiveToastTemplateB",
            "channelType": "ServiceFeedback",
            "bundleName": "kraken-mount",
            "useCaseId": "IDC",
            "soundEffect": "none",
            "toastOverwriteType": "No",
            "isImmediate": true,
            "priority": 100,
            "viewData": {
                "icon": { "type": "Url", "parameters": { "url": TOAST_ICON } },
                "message": { "body": msg },
                "subMessage": { "body": "Kraken Mount" },
            },
            "platformViews": {
                "previewDisabled": {
                    "viewData": {
                        "icon": { "type": "Predefined", "parameters": { "icon": "community" } },
                        "message": { "body": msg },
                    }
                }
            },
        },
        "createdDateTime": utc_time(now),
        "localNotificationId": id,
    })
    .to_string()
}

/// A system toast (sceNotificationSend to every user, else the old notify_request). Also logged.
pub fn notify(msg: &str) {
    log_line(msg);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    if toast_icon() {
        if let Ok(json) = CString::new(toast_json(msg, now)) {
            if unsafe { sceNotificationSend(0xFE, true, json.as_ptr()) } == 0 {
                return;
            }
        }
    }
    let mut req = NotifyRequest { unused: [0; 45], message: [0; 3075] };
    let n = msg.len().min(req.message.len() - 1);
    req.message[..n].copy_from_slice(&msg.as_bytes()[..n]);
    unsafe {
        sceKernelSendNotificationRequest(0, &mut req, std::mem::size_of::<NotifyRequest>(), 0);
    }
}

/// kstuff answers its KEKCALL_CHECK probe (SMP sm_kstuff_is_loaded, ps5-kstuff's contract):
/// syscall 0xffffffff00000027 with zero arguments returns 0 with carry clear.
pub fn kstuff_loaded() -> bool {
    let (rax, carry) = kstuff_probe();
    !carry && rax == 0
}

/// The KEKCALL_CHECK probe's raw answer: (rax, carry). Some kstuff builds never answer it.
pub fn kstuff_probe() -> (u64, bool) {
    let (result, err): (u64, u8);
    // SAFETY: the same register contract as SMP's probe; it reads and writes no memory of ours.
    unsafe {
        std::arch::asm!(
            "syscall",
            "setc {err}",
            err = out(reg_byte) err,
            inlateout("rax") 0xffff_ffff_0000_0027u64 => result,
            in("rdi") 0u64, in("rsi") 0u64,
            // FreeBSD amd64 returns td_retval[1] in rdx (cpu_set_syscall_retval): clobbered.
            inout("rdx") 0u64 => _,
            inout("r10") 0u64 => _, inout("r8") 0u64 => _, inout("r9") 0u64 => _,
            out("rcx") _, out("r11") _,
            options(nostack),
        );
    }
    (result, err != 0)
}

/// libSystemService's app launch context (CheatRunner's app_launch_ctx_t).
#[repr(C)]
struct LaunchCtx {
    size: u32,
    user_id: i32,
    app_opt: u32,
    crash_report: u64,
    check_flag: u32,
}

type LncLaunch = unsafe extern "C" fn(*const std::ffi::c_char, *const *const std::ffi::c_char, *mut LaunchCtx) -> i32;
type LncInit = unsafe extern "C" fn() -> i32;
type LncKill = unsafe extern "C" fn(u32) -> i32;

extern "C" {
    fn sceUserServiceInitialize(params: *const std::ffi::c_void) -> i32;
    fn sceUserServiceGetForegroundUser(user_id: *mut i32) -> i32;
    fn sceSystemServiceLaunchApp(
        title_id: *const std::ffi::c_char,
        argv: *const *const std::ffi::c_char,
        ctx: *mut LaunchCtx,
    ) -> i32;
    fn kernel_dynlib_handle(pid: libc::pid_t, basename: *const std::ffi::c_char, handle: *mut u32) -> i32;
    fn kernel_dynlib_resolve(pid: libc::pid_t, handle: u32, nid: *const std::ffi::c_char) -> isize;
}

/// Submitted, or 0x80940005, which LncUtil returns for titles it starts anyway (CheatRunner cr_launch.c).
pub fn launch_taken(rc: i32) -> bool {
    rc >= 0 || rc as u32 == 0x8094_0005
}

/// A libSceSystemService export by NID; None when the module or symbol is not there.
fn system_service_fn(nid: &[u8]) -> Option<*mut std::ffi::c_void> {
    let mut handle = 0u32;
    let rc = unsafe { kernel_dynlib_handle(-1, b"libSceSystemService.sprx\0".as_ptr() as *const _, &mut handle) };
    if rc != 0 {
        return None;
    }
    let addr = unsafe { kernel_dynlib_resolve(-1, handle, nid.as_ptr() as *const _) };
    (addr != 0).then_some(addr as *mut std::ffi::c_void)
}

static LNC: std::sync::OnceLock<Option<LncLaunch>> = std::sync::OnceLock::new();

/// sceLncUtilLaunchApp, after one sceLncUtilInitialize per run (close_app needs it too).
fn lnc_launch() -> Option<LncLaunch> {
    // f-Q8Nd33FBc = sceLncUtilInitialize, +nRJUD-7qCk = sceLncUtilLaunchApp.
    *LNC.get_or_init(|| {
        unsafe { sceUserServiceInitialize(std::ptr::null()) };
        if let Some(init) = system_service_fn(b"f-Q8Nd33FBc\0") {
            let rc = unsafe { std::mem::transmute::<*mut std::ffi::c_void, LncInit>(init)() };
            crate::log!("sceLncUtilInitialize: {:#x}", rc as u32);
        }
        system_service_fn(b"+nRJUD-7qCk\0").map(|f| unsafe { std::mem::transmute::<*mut std::ffi::c_void, LncLaunch>(f) })
    })
}

/// Closes the running game: sceLncUtilKillApp on its app id, SIGKILL when refused; the watcher sees
/// the exit. (sceSystemServiceGetAppIdOfBigApp does not resolve by NID on the test firmware.)
pub fn close_app(title_id: &str) -> Result<(), String> {
    let (pid, app) = crate::launch::game_app(title_id).ok_or("the game's process is not found")?;
    lnc_launch();
    // SZ2uH5Abws8 = sceLncUtilKillApp.
    if let Some(kill) = system_service_fn(b"SZ2uH5Abws8\0") {
        let rc = unsafe { std::mem::transmute::<*mut std::ffi::c_void, LncKill>(kill)(app) };
        crate::log!("{title_id}: sceLncUtilKillApp({app:#x}) pid={pid}: {:#x}", rc as u32);
        if rc == 0 {
            return Ok(());
        }
    }
    if unsafe { libc::kill(pid, libc::SIGKILL) } != 0 {
        let e = std::io::Error::last_os_error();
        crate::log!("{title_id}: SIGKILL pid={pid}: {e}");
        return Err(format!("close failed: {e}"));
    }
    crate::log!("{title_id}: SIGKILL pid={pid}");
    Ok(())
}

/// Starts a title for the foreground user: LncUtil, then SystemService (it often refuses non-store titles).
pub fn launch_app(title_id: &str) -> Result<(), String> {
    let tid = CString::new(title_id).map_err(|_| "bad title id".to_string())?;
    let lnc = lnc_launch();
    let mut user = -1;
    let have_user = unsafe { sceUserServiceGetForegroundUser(&mut user) } == 0 && user != -1;
    let mut ctx = LaunchCtx { size: std::mem::size_of::<LaunchCtx>() as u32, user_id: user, app_opt: 0, crash_report: 0, check_flag: 0 };
    let ctx_ptr = if have_user { &mut ctx as *mut LaunchCtx } else { std::ptr::null_mut() };
    if let Some(f) = lnc {
        let rc = unsafe { f(tid.as_ptr(), std::ptr::null(), ctx_ptr) };
        crate::log!("{title_id}: sceLncUtilLaunchApp: {:#x}", rc as u32);
        if launch_taken(rc) {
            return Ok(());
        }
    }
    let rc = unsafe { sceSystemServiceLaunchApp(tid.as_ptr(), std::ptr::null(), ctx_ptr) };
    crate::log!("{title_id}: sceSystemServiceLaunchApp: {:#x}", rc as u32);
    if rc >= 0 {
        Ok(())
    } else {
        Err(format!("launch failed ({:#x})", rc as u32))
    }
}
