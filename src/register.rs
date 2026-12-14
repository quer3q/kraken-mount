//! Registers a mounted game on the home screen. Port of ShadowMountPlus mount_and_install (sm_install.c).
//! SMP's mount.lnk is skipped: only its own cleanup reads it.

use crate::sys::nmount;
use std::collections::HashSet;
use std::ffi::{c_char, c_void, CStr, CString};
use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime};

const APP_BASE: &str = "/user/app";
const SYSTEM_EX_APP: &str = "/system_ex/app";
const APPMETA_BASE: &str = "/user/appmeta";
const TROPHY_BASE: &str = "/system_data/priv/appmeta";
/// The system's title list (SMP APP_DB_PATH).
const APP_DB: &str = "/system_data/priv/mms/app.db";
const APP_INST_UTIL: &str = "/system/common/lib/libSceAppInstUtil.sprx";
/// sceAppInstUtilAppInstallTitleDir: the title is already in app.db (SMP logs "Restored").
const ALREADY_INSTALLED: u32 = 0x8099_0002;

fn err(msg: String) -> io::Error {
    io::Error::new(ErrorKind::Other, msg)
}

fn ctx<T>(r: io::Result<T>, what: impl FnOnce() -> String) -> io::Result<T> {
    r.map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", what())))
}

/// SMP copy_param_json_rewrite: the first `upgradable` becomes `standard` (applicationDrmType),
/// so the system does not treat the title as an upgradable (disc/patch) app. True when patched.
fn patch_param_json(buf: &mut Vec<u8>) -> bool {
    const FROM: &[u8] = b"upgradable";
    let Some(i) = buf.windows(FROM.len()).position(|w| w == FROM) else { return false };
    buf.splice(i..i + FROM.len(), b"standard".iter().copied());
    true
}

/// One staged file: overwritten, then 0666 (a 0600 game file would be unreadable for trophy/save services).
/// param.json copies get patch_param_json.
fn copy_file(title_id: &str, src: &Path, dst: &Path) -> io::Result<()> {
    // Written beside dst and renamed, so a cut-off copy is never taken for a staged file.
    let mut name = dst.file_name().unwrap_or_default().to_os_string();
    name.push(".krkn-tmp");
    let tmp = dst.with_file_name(name);
    let r = copy_file_to(title_id, src, &tmp, dst).and_then(|()| fs::rename(&tmp, dst));
    if r.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    r
}

fn copy_file_to(title_id: &str, src: &Path, tmp: &Path, dst: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if src.file_name().is_some_and(|n| n.eq_ignore_ascii_case("param.json")) {
        let mut buf = crate::scan::read_capped(src, 1 << 20)?;
        let patched = patch_param_json(&mut buf);
        fs::write(tmp, &buf)?;
        if patched {
            log!("{title_id}: param.json patched: {}", dst.display());
        }
    } else {
        // 1 MiB chunks: fs::copy on FreeBSD uses an 8 KiB loop, ~80 MB of pic*.png/dds took 16-24 s per game.
        io::copy(&mut io::BufReader::with_capacity(1 << 20, fs::File::open(src)?), &mut fs::File::create(tmp)?)?;
    }
    fs::set_permissions(tmp, fs::Permissions::from_mode(0o666))
}

/// Recursive copy (SMP copy_sce_sys_dir): names lowercased, existing files overwritten. Of two
/// names that differ only in case, the lowercase one wins (the scan's exact lookup reads it).
fn copy_dir(title_id: &str, src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    let entries = fs::read_dir(src)?.collect::<io::Result<Vec<_>>>()?;
    // From the listing, not exists(): on a case-insensitive source (exFAT) ICON0.PNG answers for icon0.png.
    let names: HashSet<_> = entries.iter().map(|e| e.file_name()).collect();
    for e in entries {
        let lower = e.file_name().to_ascii_lowercase();
        if lower != e.file_name() && names.contains(&lower) {
            continue;
        }
        let (s, d) = (e.path(), dst.join(lower));
        if e.file_type()?.is_dir() {
            copy_dir(title_id, &s, &d)?;
        } else {
            copy_file(title_id, &s, &d)?;
        }
    }
    Ok(())
}

fn is_appmeta_file(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n == "param.json"
        || n == "param.sfo"
        || n.ends_with(".png")
        || n.ends_with(".dds")
        || n.ends_with(".at9")
}

/// Top-level param.json, param.sfo, *.png, *.dds, *.at9 from sce_sys into /user/appmeta/<TID>,
/// names lowercased (SMP copy_sce_sys_to_appmeta).
fn copy_appmeta(title_id: &str, src_sce_sys: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    let entries = fs::read_dir(src_sce_sys)?.collect::<io::Result<Vec<_>>>()?;
    let names: HashSet<_> = entries.iter().map(|e| e.file_name()).collect();
    for e in entries {
        let name = e.file_name();
        let Some(name_str) = name.to_str() else { continue };
        let lower = name.to_ascii_lowercase();
        // Of two names that differ only in case, the lowercase one wins (as copy_dir).
        if !is_appmeta_file(name_str) || !e.file_type()?.is_file() || (lower != name && names.contains(&lower)) {
            continue;
        }
        copy_file(title_id, &e.path(), &dst.join(lower))?;
    }
    Ok(())
}

/// SMP update_trophy_metadata: copy npbind.dat and param.json to /system_data/priv/appmeta/<TID> if absent;
/// an existing one is kept but gets +0444 so the trophy service (other uid) can read it.
/// A CUSA title (ShadowMountPlus 03d93f8): npbind.dat, nptitle.dat and param.sfo from the sce_sys root, no trophy2/uds dirs.
fn update_trophy_metadata(title_id: &str, src_sce_sys: &Path) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let base = Path::new(TROPHY_BASE).join(title_id);
    let rels: &[&str] = if crate::scan::ps4(title_id) {
        fs::create_dir_all(&base)?;
        &["npbind.dat", "nptitle.dat", "param.sfo"]
    } else {
        fs::create_dir_all(base.join("trophy2"))?;
        fs::create_dir_all(base.join("uds"))?;
        &["trophy2/npbind.dat", "uds/npbind.dat", "param.json"]
    };
    for rel in rels.iter().copied() {
        let (s, d) = (crate::scan::ci_path(src_sce_sys, rel), base.join(rel));
        if !s.exists() {
            continue;
        }
        match fs::metadata(&d) {
            Err(_) => ctx(copy_file(title_id, &s, &d), || format!("copy {} -> {}", s.display(), d.display()))?,
            Ok(m) if m.is_file() && m.mode() & 0o444 != 0o444 => {
                let mode = fs::Permissions::from_mode((m.mode() & 0o7777) | 0o444);
                ctx(fs::set_permissions(&d, mode), || format!("chmod {}", d.display()))?;
            }
            Ok(_) => {}
        }
    }
    Ok(())
}

/// True when `a` and `b` are the same directory by inode (nullfs reports its own dev, FreeBSD null_getattr).
/// ponytail: an inode reused for a new cache dir would look current.
fn same_inode(a: &str, b: &str) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (fs::metadata(a), fs::metadata(b)) {
        (Ok(x), Ok(y)) => x.ino() == y.ino(),
        _ => false,
    }
}

/// The top mount at a path, from statfs.
pub(crate) struct Mnt {
    pub(crate) fstype: String,
    /// f_mntfromname, "<above>:" (unionfs upper dir) stripped.
    pub(crate) from: String,
    flags: u64,
    /// f_mntfromname filled its buffer (88 bytes on the FreeBSD 11 layout), so `from` may be cut.
    cut: bool,
    /// SMP sm_usb_filesystem_id: the 8-byte fsid as one u64.
    pub(crate) fsid: u64,
}

impl Mnt {
    /// `from` is `want`, or a cut-off prefix of it.
    fn from_is(&self, want: &str) -> bool {
        self.from == want || (self.cut && !self.from.is_empty() && want.starts_with(&self.from))
    }
}

/// (mount point, layer) of one statfs entry.
/// Bounded reads (`c_field`): a name that fills its field has no NUL.
pub(crate) fn mnt_of(st: &libc::statfs) -> (String, Mnt) {
    let c = crate::launch::c_field;
    let cut = st.f_mntfromname.iter().position(|&b| b == 0).is_none_or(|n| n + 1 >= st.f_mntfromname.len());
    let from = c(&st.f_mntfromname);
    let from = from.strip_prefix("<above>:").unwrap_or(&from).to_string();
    let fsid = unsafe { std::mem::transmute::<libc::fsid_t, u64>(st.f_fsid) };
    (c(&st.f_mntonname), Mnt { fstype: c(&st.f_fstypename), from, flags: st.f_flags as u64, cut, fsid })
}

/// statfs of `path`: the mount holding it, as (mount point, layer).
fn statfs_of(path: &str) -> io::Result<(String, Mnt)> {
    let c = CString::new(path).map_err(|_| err(format!("NUL in {path}")))?;
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(mnt_of(&st))
}

/// The top mount exactly at `dst`, None if not a mount point. #145: statfs can fail on a mount point
/// (EPIPE/errno 0), so fall back to the mount table (getfsstat MNT_NOWAIT).
pub(crate) fn mount_source(dst: &str) -> io::Result<Option<Mnt>> {
    match statfs_of(dst) {
        Ok((on, m)) => Ok((on == dst).then_some(m)),
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)) => Err(e),
        Err(e) => layers(dst).map(|mut l| l.pop()).map_err(|t| err(format!("statfs {dst}: {e}; mount table: {t}"))),
    }
}

/// Every mount as (mount point, layer), oldest first: getfsstat walks the mount list in mount order.
pub(crate) fn mount_table() -> io::Result<Vec<(String, Mnt)>> {
    Ok(statfs_table()?.iter().map(mnt_of).collect())
}

/// The one mount-table reader: every mount's statfs, oldest first. Own buffer per call, so no lock
/// (~472 bytes per mount; the launch watcher reads it every drive sync).
pub(crate) fn statfs_table() -> io::Result<Vec<libc::statfs>> {
    // `extra`: room for mounts added between the two calls.
    for extra in [8, 32, 128, 512] {
        let n = unsafe { libc::getfsstat(ptr::null_mut(), 0, libc::MNT_NOWAIT) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut buf: Vec<libc::statfs> = vec![unsafe { std::mem::zeroed() }; n as usize + extra];
        let bytes = (buf.len() * std::mem::size_of::<libc::statfs>()) as libc::c_long;
        let n = unsafe { libc::getfsstat(buf.as_mut_ptr(), bytes, libc::MNT_NOWAIT) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        // A full buffer may be a cut table.
        if (n as usize) < buf.len() {
            buf.truncate(n as usize);
            return Ok(buf);
        }
    }
    Err(err("the mount table kept growing".into()))
}

/// The layers mounted at `dst`, oldest first.
fn layers(dst: &str) -> io::Result<Vec<Mnt>> {
    Ok(mount_table()?.into_iter().filter(|(on, _)| on == dst).map(|(_, m)| m).collect())
}

/// A layer Kraken Mount may take off /system_ex/app/<TID>: a nullfs or unionfs (SMP's controlled
/// top), never one of an installed copy (`.../user/app/...`, the system's own).
pub(crate) fn controlled(fstype: &str, from: &str) -> bool {
    matches!(fstype, "nullfs" | "unionfs") && !from.contains("/user/app/")
}

/// The top layer at `dst` when `controlled`, None when empty; Err (logged) for a foreign top, left alone.
fn removable_top(tid: &str, dst: &str) -> io::Result<Option<Mnt>> {
    let top = match mount_source(dst) {
        Ok(t) => t,
        Err(e) => {
            log!("{tid}: statfs {dst}: {e}; reading its layers from the mount table");
            ctx(layers(dst), || format!("mount table for {dst}"))?.pop()
        }
    };
    match top {
        Some(m) if !controlled(&m.fstype, &m.from) => {
            log!("{tid}: {dst} top is a {} of {}, not Kraken Mount's; stack left alone", m.fstype, m.from);
            Err(err(format!("{dst}: top is a {} of {}, not Kraken Mount's", m.fstype, m.from)))
        }
        t => Ok(t),
    }
}

/// Held across every unmount + mount of a /system_ex/app/<TID> stack and by the launch watcher mounting it
/// as /app0, so a launch never sees the gap. Lock order: after the scan's `work` lock; nothing under it.
static STACK_LOCK: Mutex<()> = Mutex::new(());

pub fn lock_stacks() -> MutexGuard<'static, ()> {
    STACK_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn has_eboot(dir: &str) -> bool {
    ["eboot.bin", "eboot2.bin"].iter().any(|n| Path::new(dir).join(n).is_file())
}

/// Start-up (SMP cleanup_duplicate_title_mounts): strips doubled layers of ours top-first, never MNT_FORCE;
/// the scan remounts what is missing. A foreign top or EBUSY (running game) leaves the stack.
/// `ours(tid, fstype, from)`: main's ownership rules.
pub fn reset_duplicate_layers(ours: impl Fn(&str, &str, &str) -> bool) {
    let mut stacks: std::collections::BTreeMap<String, Vec<Mnt>> = Default::default();
    match mount_table() {
        Ok(t) => t.into_iter().filter(|(on, _)| on.starts_with(&format!("{SYSTEM_EX_APP}/")))
            .for_each(|(on, m)| stacks.entry(on).or_default().push(m)),
        Err(e) => return log!("duplicate layers: mount table: {e}; not checked"),
    }
    for (dst, mut l) in stacks {
        let tid = &dst[SYSTEM_EX_APP.len() + 1..];
        let doubled = |l: &[Mnt]| {
            l.iter().enumerate().any(|(i, a)| ours(tid, &a.fstype, &a.from) && l[..i].iter().any(|b| b.fstype == a.fstype && b.from == a.from))
        };
        let _stack = lock_stacks();
        for _ in 0..8 {
            let Some(top) = l.last().filter(|_| doubled(&l)) else { break };
            if !ours(tid, &top.fstype, &top.from) {
                log!("{tid}: {dst} has duplicate layers, but its top is a {} of {}; left alone", top.fstype, top.from);
                break;
            }
            log!("{tid}: {dst} has duplicate layers ({}); unmounting the top {} of {}", l.len(), top.fstype, top.from);
            if let Err(e) = crate::sys::unmount(&dst, 0) {
                log!("{tid}: unmount {dst} ({}): {e}; left as it is", top.from);
                break;
            }
            l = match layers(&dst) {
                Ok(l) => l,
                Err(e) => {
                    log!("{tid}: duplicate layers: mount table: {e}; {dst} not checked again");
                    break;
                }
            };
        }
    }
}

/// Unmounts every layer at /system_ex/app/<TID>, newest first, never MNT_FORCE (EBUSY = running game).
/// A foreign top is an error; the system's layer stays. A statfs failure is a stale mount: unmount(2) goes by path.
pub fn unmount_title(tid: &str) -> io::Result<()> {
    let _stack = lock_stacks();
    let dst = format!("{SYSTEM_EX_APP}/{tid}");
    let system_top = || mount_source(&dst).ok().flatten().is_some_and(|m| m.from.contains("/user/app/"));
    for _ in 0..4 {
        if system_top() {
            return Ok(());
        }
        match removable_top(tid, &dst)? {
            None => return Ok(()),
            Some(m) => log!("{tid}: unmounting {dst} ({} of {})", m.fstype, m.from),
        }
        match crate::sys::unmount(&dst, 0) {
            Ok(()) => {}
            // EINVAL: no mount at that path (FreeBSD kern_unmount by path), e.g. dst is absent.
            Err(e) if e.raw_os_error() == Some(libc::EINVAL) => return Ok(()),
            Err(e) => return ctx(Err(e), || format!("unmount {dst}")),
        }
    }
    match mount_source(&dst) {
        Ok(None) => Ok(()),
        _ if system_top() => Ok(()),
        _ => Err(err(format!("{dst}: still mounted after 4 unmounts"))),
    }
}

/// The title ids whose /system_ex/app/<TID> top layer passes `ours(tid, fstype, from)`
/// (shutdown::release_all, with main's `ours` rules).
pub fn controlled_titles(ours: impl Fn(&str, &str, &str) -> bool) -> io::Result<Vec<String>> {
    let mut top = std::collections::BTreeMap::new();
    for (on, m) in mount_table()? {
        if let Some(tid) = on.strip_prefix(&format!("{SYSTEM_EX_APP}/")) {
            top.insert(tid.to_string(), m);
        }
    }
    Ok(top.into_iter().filter(|(t, m)| ours(t, &m.fstype, &m.from)).map(|(t, _)| t).collect())
}

/// SMP remount_system_ex: nmount(MNT_UPDATE) of /system_ex without MNT_RDONLY makes it writable.
/// ponytail: the device and options are SMP's (also etaHEN's, kstuff-lite's); no other layout is tried.
fn remount_system_ex() -> io::Result<()> {
    let opts = [
        ("from", Some("/dev/ssd0.system_ex")), ("fspath", Some("/system_ex")), ("fstype", Some("exfatfs")),
        ("large", Some("yes")), ("timezone", Some("static")), ("async", None), ("ignoreacl", None),
    ];
    crate::sys::nmount_opt(&opts, libc::MNT_UPDATE as i32)
}

/// SMP mount_title_nullfs: nmount(nullfs, `src` -> /system_ex/app/<TID>). Other nullfs/unionfs there is unmounted first;
/// a foreign top fails. `prepare_nullfs` runs before `lock_stacks` so slow USB I/O stays out of it. Ok(false): ours was current.
fn mount_title_nullfs(title_id: &str, src: &str, same: bool) -> io::Result<bool> {
    let dst = format!("{SYSTEM_EX_APP}/{title_id}");
    // ponytail: at most 4 stacked layers, then give up (SMP has a full stack reset).
    for _ in 0..4 {
        match removable_top(title_id, &dst)? {
            None => {
                ctx(nmount(&[("fstype", "nullfs"), ("from", src), ("fspath", &dst)], 0), || {
                    format!("nullfs {src} -> {dst}")
                })?;
                return Ok(true);
            }
            // Same source path is not enough: a rebuilt (deleted, recreated) cache dir leaves this
            // mount on the old inode, and ShellCore then sees an empty app (0x80940033).
            Some(m) if m.fstype == "nullfs" && m.from_is(src) && same => return Ok(false),
            Some(m) => {
                log!("{title_id}: {dst} is a {} of {} (not ours, or stale); unmounting it", m.fstype, m.from)
            }
        }
        // Never MNT_FORCE: EBUSY means a running game holds the stack; leave it alone.
        ctx(crate::sys::unmount(&dst, 0), || format!("unmount {dst} (title running?)"))?;
    }
    Err(err(format!("{dst}: still mounted after 4 unmounts")))
}

/// `mount_title_nullfs`'s checks, without the lock: `src` is a dir with its eboot, /system_ex/app/<TID>
/// exists (mkdir -p, /system_ex remounted read-write when needed). Ok(same inode as `src`).
fn prepare_nullfs(title_id: &str, src: &str) -> io::Result<bool> {
    let src_path = Path::new(src);
    if !src_path.is_dir() {
        return Err(err(format!("nullfs source {src} is not a directory")));
    }
    if !has_eboot(src) {
        return Err(err(format!("nullfs source {src} has no eboot.bin/eboot2.bin")));
    }
    let dst = format!("{SYSTEM_EX_APP}/{title_id}");
    // Recursive: SMP mkdirs /system_ex/app at start-up. Still EEXIST for a file or a dead mount.
    let mk = || fs::DirBuilder::new().mode(0o755).recursive(true).create(&dst);
    let made = match mk() {
        // /system_ex is read-only until a tool remounts it (etaHEN, SMP and kstuff-lite do at
        // start-up, elfldr does not). An existing title dir never gets here: mkdir says EEXIST first.
        Err(e) if e.raw_os_error() == Some(libc::EROFS) => {
            log!("{title_id}: mkdir {dst}: {e}; remounting /system_ex read-write");
            ctx(remount_system_ex(), || "remount /system_ex".to_string())?;
            mk()
        }
        r => r,
    };
    match made {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::AlreadyExists => match fs::metadata(&dst) {
            Ok(m) if !m.is_dir() => return Err(err(format!("mount target {dst} is not a directory"))),
            Ok(_) => {}
            // A dead nullfs over a removed USB folder; the loop below unmounts it.
            Err(e) => log!("{title_id}: stat {dst}: {e}; treating it as a stale mount"),
        },
        Err(e) => return ctx(Err(e), || format!("mkdir {dst}")),
    }
    Ok(same_inode(&dst, src))
}

/// SMP mount_backport_overlay: unionfs of the backport dir on top of the nullfs at
/// /system_ex/app/<TID> (copymode=transparent, noatime, fnodup; read-only if the nullfs is).
fn mount_backport_overlay(title_id: &str, backport: &Path) -> io::Result<()> {
    let src = backport.to_str().ok_or_else(|| err(format!("non-UTF-8 backport {}", backport.display())))?;
    if !backport.is_dir() {
        return Err(err(format!("backport {src} is not a directory")));
    }
    let dst = format!("{SYSTEM_EX_APP}/{title_id}");
    let Some(m) = ctx(mount_source(&dst), || format!("statfs {dst}"))? else {
        return Err(err(format!("{dst} is not mounted; no backport overlay")));
    };
    if m.fstype != "nullfs" {
        return Err(err(format!("{dst} is a {}, not our nullfs; no backport overlay", m.fstype)));
    }
    let flags = m.flags;
    let opts = [
        ("fstype", Some("unionfs")), ("from", Some(src)), ("fspath", Some(dst.as_str())),
        ("copymode", Some("transparent")), ("noatime", None), ("fnodup", None),
    ];
    let ro = if flags & libc::MNT_RDONLY as u64 != 0 { libc::MNT_RDONLY } else { 0 };
    ctx(crate::sys::nmount_opt(&opts, ro), || format!("unionfs {src} -> {dst}"))
}

type InstallTitleDir =
    unsafe extern "C" fn(title_id: *const c_char, path: *const c_char, reserved: *mut c_void) -> i32;
type UninstallTitle = unsafe extern "C" fn(title_id: *const c_char) -> i32;

extern "C" {
    fn sceUserServiceInitialize(params: *const c_void) -> i32;
    fn sceAppInstUtilInitialize() -> i32;
}

/// Once per process: the two service inits (SMP main.c).
static APP_INST_INIT: OnceLock<()> = OnceLock::new();
static INSTALL_FN: OnceLock<Result<InstallTitleDir, String>> = OnceLock::new();
static UNINSTALL_FN: OnceLock<Result<UninstallTitle, String>> = OnceLock::new();

fn dlerror_str() -> String {
    let e = unsafe { libc::dlerror() };
    if e.is_null() {
        "unknown".into()
    } else {
        unsafe { CStr::from_ptr(e) }.to_string_lossy().into_owned()
    }
}

fn resolve_symbol(nid: &[u8], name: &[u8], label: &str) -> Result<*mut c_void, String> {
    APP_INST_INIT.get_or_init(|| {
        let rc = unsafe { sceUserServiceInitialize(ptr::null()) };
        log!("sceUserServiceInitialize: {:#x}", rc as u32);
        let rc = {
            let _appinst = crate::install::AppInst::lock();
            unsafe { sceAppInstUtilInitialize() }
        };
        log!("sceAppInstUtilInitialize: {:#x}", rc as u32);
    });
    let lib = CString::new(APP_INST_UTIL).expect("no NUL");
    let h = unsafe { libc::dlopen(lib.as_ptr(), libc::RTLD_LAZY) };
    if h.is_null() {
        return Err(format!("dlopen {APP_INST_UTIL}: {}", dlerror_str()));
    }
    // NIDs: Wudg3Xe3heE = sceAppInstUtilAppInstallTitleDir, Sx4TTyrQccE = sceAppInstUtilAppUnInstall.
    // Resolved through the SDK module table first (dump-forge ps5/launcher.c; -1 = this process).
    extern "C" {
        fn kernel_dynlib_handle(pid: libc::pid_t, basename: *const c_char, handle: *mut u32) -> i32;
        fn kernel_dynlib_resolve(pid: libc::pid_t, handle: u32, nid: *const c_char) -> isize;
    }
    let mut handle = 0u32;
    let rc = unsafe { kernel_dynlib_handle(-1, b"libSceAppInstUtil.sprx\0".as_ptr() as *const c_char, &mut handle) };
    let addr = if rc == 0 {
        unsafe { kernel_dynlib_resolve(-1, handle, nid.as_ptr() as *const c_char) }
    } else {
        0
    };
    log!("kernel_dynlib_handle: {rc:#x} handle={handle:#x} resolve={addr:#x}");
    if addr != 0 {
        return Ok(addr as *mut c_void);
    }
    let mut f = ptr::null_mut();
    for (handle, sym) in [
        (h, nid),
        (libc::RTLD_DEFAULT, nid),
        (h, name),
    ] {
        f = unsafe { libc::dlsym(handle, sym.as_ptr() as *const c_char) };
        if !f.is_null() {
            break;
        }
    }
    if f.is_null() {
        return Err(format!("dlsym {label}: {}", dlerror_str()));
    }
    Ok(f)
}

fn resolve_install() -> Result<InstallTitleDir, String> {
    let f = resolve_symbol(b"Wudg3Xe3heE\0", b"sceAppInstUtilAppInstallTitleDir\0", "sceAppInstUtilAppInstallTitleDir")?;
    Ok(unsafe { std::mem::transmute::<*mut c_void, InstallTitleDir>(f) })
}

fn resolve_uninstall() -> Result<UninstallTitle, String> {
    let f = resolve_symbol(b"Sx4TTyrQccE\0", b"sceAppInstUtilAppUnInstall\0", "sceAppInstUtilAppUnInstall")?;
    Ok(unsafe { std::mem::transmute::<*mut c_void, UninstallTitle>(f) })
}

pub fn uninstall(tid: &str) -> io::Result<()> {
    let f = UNINSTALL_FN.get_or_init(resolve_uninstall).as_ref().map_err(|e| err(e.clone()))?;
    let title_id = CString::new(tid).map_err(|_| err(format!("NUL in {tid}")))?;
    let rc = {
        let _appinst = crate::install::AppInst::lock();
        (unsafe { f(title_id.as_ptr()) }) as u32
    };
    invalidate_title_ids();
    if rc == 0 { Ok(()) } else { Err(err(format!("sceAppInstUtilAppUnInstall({tid}): {rc:#x}"))) }
}

/// After an uninstall the title must count as unregistered: the byte-search fallback can still see a deleted row,
/// so the staged /user/app/<TID>/sce_sys/param.json is removed.
pub fn forget(tid: &str) {
    for f in ["param.json", "param.sfo"] {
        let p = Path::new(APP_BASE).join(tid).join("sce_sys").join(f);
        match fs::remove_file(&p) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => log!("{tid}: remove {}: {e}", p.display()),
            _ => {}
        }
    }
}

/// Below FW 6.00 sceAppInstUtilAppInstallAll made the system check its whole app database and flag it as corrupted
/// (ps4mount issues #11 on 5.50 and #13 on 4.50, its `fw_reg_mode`; kraken-mount #162 with PS4 fake installs on 4.50
/// and 5.50). There no InstallAll is made: staged titles go through `install_title_dir` one by one, and where that
/// does not resolve they are not registered. The firmware is read once and logged.
pub fn install_all_unsafe() -> bool {
    extern "C" {
        fn kernel_get_fw_version() -> u32;
    }
    static BELOW_6: OnceLock<bool> = OnceLock::new();
    *BELOW_6.get_or_init(|| {
        // BCD: 0x05500000 is 5.50.
        let raw = unsafe { kernel_get_fw_version() };
        let (major, minor) = ((raw >> 28 & 0xf) * 10 + (raw >> 24 & 0xf), (raw >> 20 & 0xf) * 10 + (raw >> 16 & 0xf));
        let below = major < 6;
        log!("register: firmware {major}.{minor:02} ({raw:#010x}){}", if below { ": below 6.00, no InstallAll" } else { "" });
        below
    })
}

/// sceAppInstUtilAppInstallTitleDir(tid, "/user/app/", NULL); 0 and 0x80990002 are success.
pub fn install_title_dir(title_id: &str) -> io::Result<()> {
    let f = *INSTALL_FN.get_or_init(resolve_install).as_ref().map_err(|e| err(e.clone()))?;
    let tid = CString::new(title_id).map_err(|_| err(format!("NUL in {title_id}")))?;
    let base = CString::new(format!("{APP_BASE}/")).expect("no NUL");
    let rc = {
        let _appinst = crate::install::AppInst::lock();
        (unsafe { f(tid.as_ptr(), base.as_ptr(), ptr::null_mut()) }) as u32
    };
    invalidate_title_ids();
    if rc == 0 || rc == ALREADY_INSTALLED {
        return Ok(());
    }
    Err(err(format!("sceAppInstUtilAppInstallTitleDir({title_id}): {rc:#x}")))
}

/// dump-forge's last resort when InstallTitleDir does not resolve (FW 12+): registers every folder under /user/app
/// (~20 s), so one call covers a scan pass. get_or_init runs the AppInstUtil init.
pub fn install_all(title_ids: &[String]) -> io::Result<()> {
    extern "C" {
        fn sceAppInstUtilAppInstallAll(reserved: *mut c_void) -> i32;
    }
    if install_all_unsafe() {
        return Err(err("sceAppInstUtilAppInstallAll is not used below firmware 6.00".into()));
    }
    let why = INSTALL_FN.get_or_init(resolve_install).as_ref().err().cloned().unwrap_or_default();
    // Taken before the call so a tile staged meanwhile waits for the next pass.
    // ponytail: taken even on failure, so a failing call does not repeat (~20 s) every pass.
    let tile = TILE_STAGED.lock().unwrap().take();
    let t = std::time::Instant::now();
    let rc = {
        let _appinst = crate::install::AppInst::lock();
        (unsafe { sceAppInstUtilAppInstallAll(ptr::null_mut()) }) as u32
    };
    invalidate_title_ids();
    let ms = t.elapsed().as_millis();
    let ids: Vec<&str> = title_ids.iter().map(String::as_str).chain(tile.as_ref().map(|_| TILE_ID)).collect();
    log!("{}: {why}; sceAppInstUtilAppInstallAll: {rc:#x} ({ms} ms)", ids.join(", "));
    if rc != 0 {
        return Err(err(format!("sceAppInstUtilAppInstallAll: {rc:#x}")));
    }
    if let Some(hash) = tile {
        match fs::write(TILE_MARKER, format!("{hash}\n")) {
            Ok(()) => log!("tile {TILE_ID}: registered"),
            Err(e) => log!("tile {TILE_ID}: registered, but write {TILE_MARKER} failed: {e}"),
        }
    }
    for tid in title_ids {
        spawn_snd0info(tid, 200);
    }
    Ok(())
}

/// SMP mount_and_install: stage `sce_sys` into /user/app/<TID> and /user/appmeta/<TID>, trophy metadata, nullfs
/// `app0` at /system_ex/app/<TID>, optional backport unionfs, then register.
/// Ok(false): staged and mounted, waiting for the pass's `install_all`.
pub fn register(title_id: &str, app0: &Path, sce_sys: &Path, backport: Option<&Path>) -> io::Result<bool> {
    ctx(register_inner(title_id, app0, sce_sys, backport), || format!("register {title_id} ({})", app0.display()))
}

fn register_inner(title_id: &str, app0: &Path, sce_sys: &Path, backport: Option<&Path>) -> io::Result<bool> {
    let app_dir = Path::new(APP_BASE).join(title_id);
    let user_sce_sys = app_dir.join("sce_sys");
    ctx(copy_dir(title_id, sce_sys, &user_sce_sys), || {
        format!("copy {} -> {}", sce_sys.display(), user_sce_sys.display())
    })?;
    // The staged copy: its names are lowercase (SMP copies the icon from there too).
    let (icon_src, icon_dst) = (user_sce_sys.join("icon0.png"), app_dir.join("icon0.png"));
    ctx(copy_file(title_id, &icon_src, &icon_dst), || {
        format!("copy {} -> {}", icon_src.display(), icon_dst.display())
    })?;
    let appmeta = Path::new(APPMETA_BASE).join(title_id);
    ctx(copy_appmeta(title_id, sce_sys, &appmeta), || format!("appmeta -> {}", appmeta.display()))?;
    ctx(update_trophy_metadata(title_id, sce_sys), || "trophy metadata".into())?;
    mount_inner(title_id, app0, backport, false)?;
    if INSTALL_FN.get_or_init(resolve_install).is_err() {
        return Ok(false);
    }
    install_title_dir(title_id)?;
    // ponytail: SMP's fixed 200 ms (sm_install.c) for the install's app.db row to land; a row
    // not there yet is caught by the next run's already-registered pass or the next game exit.
    spawn_snd0info(title_id, 200);
    Ok(true)
}

/// `set_snd0info` on its own thread after `delay_ms`, so a busy app.db (up to 3 s) does not hold
/// the caller (scan thread, launch watcher); APP_DB_LOCK still serializes the writes.
pub fn spawn_snd0info(title_id: &str, delay_ms: u64) {
    // No app.db write for a PS4 title: ps4mount reports outside app.db writes flagged the database.
    if crate::scan::ps4(title_id) {
        return;
    }
    let tid = title_id.to_string();
    if let Err(e) = std::thread::Builder::new().spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(delay_ms));
        set_snd0info(&tid);
    }) {
        log!("{title_id}: snd0info thread failed: {e}");
    }
}

/// Ok when the title looks Kraken-staged; Err(path) when it shows a real install: /user/app/<TID>/app.pkg, an M.2 copy,
/// or no staged sce_sys/param.json. ponytail: layout heuristic, not an app.db lookup.
pub fn is_ours(title_id: &str) -> Result<(), PathBuf> {
    let app = Path::new("/user/app").join(title_id);
    if let Some(p) = crate::installed::copy_in(Path::new("/"), title_id) {
        return Err(p);
    }
    if !["param.json", "param.sfo"].iter().any(|f| app.join("sce_sys").join(f).is_file()) {
        return Err(app);
    }
    Ok(())
}

extern "C" {
    /// ps5/appdb.c: one statement with ?1 = `arg`; rows changed, or -1 with the error in `err`.
    fn km_sqlite_exec1(path: *const c_char, sql: *const c_char, arg: *const c_char, err: *mut c_char, errlen: usize) -> i32;
    /// ps5/appdb.c: tbl_contentinfo's distinct title ids as "TID,TID,..." in `buf`; the count, or -1.
    fn km_sqlite_title_ids(path: *const c_char, buf: *mut c_char, buflen: usize, err: *mut c_char, errlen: usize) -> i32;
}

/// The scan thread and the launch watcher both write app.db.
static APP_DB_LOCK: Mutex<()> = Mutex::new(());

const APP_DB_WAL: &str = "/system_data/priv/mms/app.db-wal";
/// ?1 = comma-joined title ids: one statement, one write transaction. ponytail: instr() scans tbl_contentinfo
/// (a few hundred rows); title ids never contain a comma.
const SND0_SQL: &str = "UPDATE tbl_contentinfo SET snd0info = '/user/appmeta/' || titleId || '/snd0.at9' \
    WHERE instr(',' || ?1 || ',', ',' || titleId || ',') > 0 \
    AND snd0info IS NOT '/user/appmeta/' || titleId || '/snd0.at9'";

type DbStamp = (Option<(SystemTime, u64)>, Option<(SystemTime, u64)>);
static LAST_APP_DB_STAMP: Mutex<Option<DbStamp>> = Mutex::new(None);
static SND0_SYNCING: AtomicBool = AtomicBool::new(false);

fn file_stamp(p: &str) -> Option<(SystemTime, u64)> {
    let m = fs::metadata(p).ok()?;
    Some((m.modified().ok()?, m.len()))
}

fn app_db_stamp() -> DbStamp {
    (file_stamp(APP_DB), file_stamp(APP_DB_WAL))
}

fn has_snd0(tid: &str) -> bool {
    Path::new(APPMETA_BASE).join(tid).join("snd0.at9").is_file()
}

/// One UPDATE for every title in `tids` with a snd0.at9. False when it failed (logged).
fn exec_snd0info(tids: &[&str]) -> bool {
    let ids = tids.iter().copied().filter(|t| has_snd0(t)).collect::<Vec<_>>().join(",");
    if ids.is_empty() {
        return true;
    }
    let (Ok(path), Ok(sql), Ok(arg)) = (CString::new(APP_DB), CString::new(SND0_SQL), CString::new(ids.as_str())) else {
        return false;
    };
    let mut msg = [0 as c_char; 256];
    let rows = {
        let _guard = APP_DB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        unsafe { km_sqlite_exec1(path.as_ptr(), sql.as_ptr(), arg.as_ptr(), msg.as_mut_ptr(), msg.len()) }
    };
    if rows > 0 {
        log!("{ids}: snd0info set ({rows} row(s))");
    } else if rows < 0 {
        let e = unsafe { CStr::from_ptr(msg.as_ptr()) }.to_string_lossy();
        log!("{ids}: snd0info update in {APP_DB} failed: {e}");
    }
    rows >= 0
}

/// SMP update_snd0info (sm_appdb.c): point app.db's snd0info at /user/appmeta/<TID>/snd0.at9 so
/// the home screen plays the title sound. Only when that file exists; errors are logged only.
pub fn set_snd0info(title_id: &str) {
    exec_snd0info(&[title_id]);
}

/// When app.db or its WAL changed since the last good sync, one background UPDATE for registered titles
/// (installed games skipped). A failed sync keeps the old stamp, so the next pass retries.
pub fn sync_snd0info_if_changed(tids: &HashSet<String>) {
    let stamp = app_db_stamp();
    if *LAST_APP_DB_STAMP.lock().unwrap_or_else(|e| e.into_inner()) == Some(stamp) {
        return;
    }
    if SND0_SYNCING.swap(true, Ordering::SeqCst) {
        return;
    }
    let list: Vec<String> =
        tids.iter().filter(|t| has_snd0(t) && !crate::scan::ps4(t) && !crate::installed::is_installed(t)).cloned().collect();
    if let Err(e) = std::thread::Builder::new().spawn(move || {
        let refs: Vec<&str> = list.iter().map(String::as_str).collect();
        if exec_snd0info(&refs) {
            *LAST_APP_DB_STAMP.lock().unwrap_or_else(|e| e.into_inner()) = Some(app_db_stamp());
        }
        SND0_SYNCING.store(false, Ordering::SeqCst);
    }) {
        log!("snd0info sync thread failed: {e}");
        SND0_SYNCING.store(false, Ordering::SeqCst);
    }
}

/// app.db's title ids (`db_title_ids`) with when they were read and app.db's stamp then; None = the query failed.
type TitleIds = Option<Arc<HashSet<String>>>;
static TITLE_IDS: Mutex<Option<(Instant, DbStamp, TitleIds)>> = Mutex::new(None);
/// Bumped by invalidate_title_ids: a query started before it does not store its result.
static TITLE_IDS_GEN: AtomicU64 = AtomicU64::new(0);
/// Log once until it works again (the query, the fallback's read): /api/state polls often. Two
/// flags: the fallback runs only after the query failed, so one flag would hide the read error.
static QUERY_FAILED: AtomicBool = AtomicBool::new(false);
static DB_READ_FAILED: AtomicBool = AtomicBool::new(false);

/// Drops the cached title ids: called where Kraken Mount itself changes app.db's rows.
fn invalidate_title_ids() {
    let mut cache = TITLE_IDS.lock().unwrap_or_else(|e| e.into_inner());
    TITLE_IDS_GEN.fetch_add(1, Ordering::SeqCst);
    *cache = None;
}

/// The ps5/appdb.c query, reused while app.db and its WAL keep their (mtime, len) (60 s at most; a failed
/// query 2 s), so /api/state polls stat two files instead of opening app.db; run outside the lock (may wait
/// 250 ms). None on failure: callers fall back to the byte search. Stamped before the query: a write during
/// it is seen at the next call. ponytail: a write that keeps both mtime and len is seen within 60 s.
fn db_title_ids() -> TitleIds {
    let stamp = app_db_stamp();
    let gen = {
        let cache = TITLE_IDS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, st, ids)) = cache.as_ref() {
            let age = if ids.is_some() { 60 } else { 2 };
            if *st == stamp && at.elapsed() < Duration::from_secs(age) {
                return ids.clone();
            }
        }
        TITLE_IDS_GEN.load(Ordering::SeqCst)
    };
    let ids = query_title_ids();
    let mut cache = TITLE_IDS.lock().unwrap_or_else(|e| e.into_inner());
    if TITLE_IDS_GEN.load(Ordering::SeqCst) == gen {
        *cache = Some((Instant::now(), stamp, ids.clone()));
    }
    ids
}

fn query_title_ids() -> TitleIds {
    let path = CString::new(APP_DB).ok()?;
    // 10 bytes per title ("TID,"): room for 25k rows.
    let mut buf = vec![0 as c_char; 256 * 1024];
    let mut msg = [0 as c_char; 256];
    let n = unsafe { km_sqlite_title_ids(path.as_ptr(), buf.as_mut_ptr(), buf.len(), msg.as_mut_ptr(), msg.len()) };
    if n < 0 {
        if !QUERY_FAILED.swap(true, Ordering::Relaxed) {
            let e = unsafe { CStr::from_ptr(msg.as_ptr()) }.to_string_lossy();
            log!("query {APP_DB} failed: {e}; searching its bytes instead");
        }
        return None;
    }
    QUERY_FAILED.store(false, Ordering::Relaxed);
    let list = unsafe { CStr::from_ptr(buf.as_ptr()) }.to_string_lossy();
    Some(Arc::new(list.split(',').filter(|t| !t.is_empty()).map(str::to_string).collect()))
}

/// True when the title is on the home screen: staged param.json files plus its id in app.db tbl_contentinfo (SMP: app.db + is_installed).
/// Query failure falls back to a byte search of app.db (ponytail: a deleted row in a free page reads as registered).
pub fn is_registered(title_id: &str) -> bool {
    staged(title_id) && in_app_db(title_id)
}

/// `is_registered` without the staged files: a PS4 fake install (ps4fake.rs) has none.
pub fn in_app_db(title_id: &str) -> bool {
    app_db_has(title_id).unwrap_or_else(|e| {
        log!("{title_id}: {e}; read as not in app.db");
        false
    })
}

/// `in_app_db`, but an unreadable app.db (query and byte read both failed) is an Err, not "absent".
pub fn app_db_has(title_id: &str) -> io::Result<bool> {
    if let Some(ids) = db_title_ids() {
        return Ok(ids.contains(title_id));
    }
    let db = fs::read(APP_DB).map_err(|e| io::Error::new(e.kind(), format!("read {APP_DB}: {e}")))?;
    Ok(db.windows(title_id.len()).any(|w| w == title_id.as_bytes()))
}

/// The two staged files of a registration (/user/app/<TID>/sce_sys/param.json and
/// /user/appmeta/<TID>/param.json): two stats, cheap enough for every scan pass.
pub fn staged(title_id: &str) -> bool {
    let has = |d: PathBuf| ["param.json", "param.sfo"].iter().any(|f| d.join(f).is_file());
    has(Path::new(APP_BASE).join(title_id).join("sce_sys")) && has(Path::new(APPMETA_BASE).join(title_id))
}

/// is_registered for many titles, in `tids` order, one (cached) app.db query.
/// ponytail: the fallback reads app.db on every call (a few MB at most).
pub fn registered(tids: &[&str]) -> Vec<bool> {
    let staged: Vec<bool> = tids.iter().map(|t| staged(t)).collect();
    if !staged.contains(&true) {
        return staged;
    }
    if let Some(ids) = db_title_ids() {
        return tids.iter().zip(staged).map(|(t, s)| s && ids.contains(*t)).collect();
    }
    let db = match fs::read(APP_DB) {
        Ok(db) => db,
        Err(e) => {
            if !DB_READ_FAILED.swap(true, Ordering::Relaxed) {
                log!("read {APP_DB}: {e}; titles shown as not registered");
            }
            return vec![false; tids.len()];
        }
    };
    DB_READ_FAILED.store(false, Ordering::Relaxed);
    let wanted: HashSet<&[u8]> = tids.iter().zip(&staged).filter(|(_, s)| **s).map(|(t, _)| t.as_bytes()).collect();
    // Every TID-shaped 9-byte run of app.db (a TID is 9 bytes, crate::scan::valid_tid).
    let mut found: HashSet<&[u8]> = HashSet::new();
    for w in db.windows(9) {
        if w[0].is_ascii_uppercase() && wanted.contains(w) {
            found.insert(w);
        }
    }
    tids.iter().zip(staged).map(|(t, s)| s && found.contains(t.as_bytes())).collect()
}

/// Only the nullfs `app0` -> /system_ex/app/<TID> (+ backport unionfs) of `register`, for a
/// title already registered; a no-op when it is mounted (it is gone after a reboot).
pub fn mount(title_id: &str, app0: &Path, backport: Option<&Path>) -> io::Result<()> {
    ctx(mount_inner(title_id, app0, backport, true), || format!("mount {title_id} ({})", app0.display()))
}

/// Takes our cache nullfs off the top of /system_ex/app/<TID> (an installed title run through ng), never
/// MNT_FORCE and never a layer below it; Ok when ours is not on top (nothing of ours to take).
/// Ok(true) when ours was on top and is now off.
pub fn drop_cache_layer(title_id: &str) -> io::Result<bool> {
    let _stack = lock_stacks();
    let dst = format!("{SYSTEM_EX_APP}/{title_id}");
    let cache = crate::cache::dir(title_id);
    match mount_source(&dst) {
        Ok(Some(m)) if m.fstype == "nullfs" && Path::new(&m.from).starts_with(&cache) => {
            ctx(crate::sys::unmount(&dst, 0), || format!("unmount {dst}")).map(|()| true)
        }
        Ok(_) => Ok(false),
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)) => Ok(false),
        Err(e) => Err(e),
    }
}

/// `mount` for an installed title run through ng: our cache nullfs at /system_ex/app/<TID>, registration untouched.
/// The system's layer is never unmounted (main's drop_old_mount takes ours off when ng is off); an unreadable mount point is refused.
pub fn mount_over_install(title_id: &str, app0: &Path) -> io::Result<()> {
    let dst = format!("{SYSTEM_EX_APP}/{title_id}");
    let src = app0.to_str().ok_or_else(|| err(format!("non-UTF-8 path {}", app0.display())))?;
    let same = ctx(prepare_nullfs(title_id, src), || format!("mount {title_id} ({src})"))?;
    let _stack = lock_stacks();
    // The lock is held: `mount` would take it again.
    let mount = || ctx(mount_locked(title_id, src, None, same), || format!("mount {title_id} ({src})"));
    match mount_source(&dst) {
        // Nothing mounted there (or no mount point yet): the usual mount (mkdir, /system_ex remount).
        Ok(None) => mount(),
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)) => mount(),
        Err(e) => Err(err(format!("statfs {dst}: {e}; not mounted"))),
        Ok(Some(m)) if m.fstype == "nullfs" && m.from_is(src) && same => Ok(()),
        Ok(Some(m)) => {
            // Ours on an old inode (a rebuilt cache): off first, never MNT_FORCE. Anything else stays below.
            if m.fstype == "nullfs" && m.from_is(src) {
                log!("{title_id}: {dst} is a stale nullfs of {}; unmounting it", m.from);
                ctx(crate::sys::unmount(&dst, 0), || format!("unmount {dst}"))?;
                if mount_source(&dst).ok().flatten().is_none() {
                    return mount();
                }
            }
            refuse_stopping(title_id)?;
            ctx(crate::sys::nmount(&[("fstype", "nullfs"), ("from", src), ("fspath", &dst)], 0), || {
                format!("nullfs {src} -> {dst} (over the system's layer)")
            })?;
            check_eboot(title_id, &dst, src, 1)
        }
    }
}

/// `mount` for a moved folder game: the whole stack is redone, as the nullfs under a current backport overlay shows the old folder. Never MNT_FORCE.
pub fn remount(title_id: &str, app0: &Path, backport: Option<&Path>) -> io::Result<()> {
    ctx(mount_inner(title_id, app0, backport, false), || format!("remount {title_id} ({})", app0.display()))
}

/// The stack at /system_ex/app/<TID> without its backport unionfs, before the backport is deleted:
/// redone on `app0` alone when something is mounted there. Never MNT_FORCE: busy = EBUSY.
pub fn drop_backport(title_id: &str, app0: &Path) -> io::Result<()> {
    match mount_source(&format!("{SYSTEM_EX_APP}/{title_id}")) {
        Ok(None) => Ok(()),
        // Never registered (no mount point yet): no stack to redo. A stale stack (its drive gone)
        // answers ENOENT too, but its name is still listed in /system_ex/app.
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR))
            && fs::read_dir(SYSTEM_EX_APP)
                .and_then(|d| d.map(|x| x.map(|x| x.file_name())).collect::<io::Result<Vec<_>>>())
                .is_ok_and(|names| !names.iter().any(|n| n == title_id)) => Ok(()),
        Err(e) => Err(e),
        Ok(Some(_)) => remount(title_id, app0, None),
    }
}

/// SMP: after the mount, eboot.bin (or eboot2.bin) must be reachable through `dst`; else the
/// `mounted` layers this call put there come off again (top first, never MNT_FORCE) and it fails.
fn check_eboot(title_id: &str, dst: &str, src: &str, mounted: usize) -> io::Result<()> {
    if has_eboot(dst) {
        return Ok(());
    }
    log!("{title_id}: no eboot.bin/eboot2.bin through {dst} (source {src}); rolling back {mounted} layer(s)");
    for _ in 0..mounted {
        if let Err(e) = crate::sys::unmount(dst, 0) {
            log!("{title_id}: rollback: unmount {dst}: {e}");
            break;
        }
    }
    Err(err(format!("{dst}: no eboot.bin/eboot2.bin after mounting {src}; rolled back")))
}

/// SMP BACKPORT_OVERLAY_ACTIVE plus the nullfs below checked: unionfs of `backport` over our nullfs of `src`, `src` has its eboot,
/// and src's filesystem is older than that nullfs (a replugged USB leaves the nullfs on the dead mount).
fn backport_active(title_id: &str, dst: &str, src: &str, backport: &str) -> bool {
    // One statfs first: the whole table only when the top is that backport's unionfs.
    if !mount_source(dst).ok().flatten().is_some_and(|m| m.fstype == "unionfs" && m.from_is(backport)) {
        return false;
    }
    let Ok(table) = mount_table() else { return false };
    let at: Vec<usize> = (0..table.len()).filter(|&i| table[i].0 == dst).collect();
    let [.., lower, top] = at[..] else { return false };
    let (low, up) = (&table[lower].1, &table[top].1);
    if up.fstype != "unionfs" || !up.from_is(backport) {
        return false;
    }
    let home = statfs_of(src).ok().map(|(on, _)| on);
    let live = low.fstype == "nullfs" && low.from_is(src) && has_eboot(src)
        && home.is_some_and(|h| table.iter().rposition(|(on, _)| *on == h).is_some_and(|i| i < lower));
    if !live {
        log!("{title_id}: {dst}: the layer under the backport ({} of {}) is not a live nullfs of {src}; remounting", low.fstype, low.from);
    }
    live
}

/// `keep_active`: keep a live overlay of the same backport. A full register remounts the stack (a recreated game folder
/// leaves the old lower nullfs). Checks run first, then `lock_stacks` for unmount + mount + eboot check.
fn mount_inner(title_id: &str, app0: &Path, backport: Option<&Path>, keep_active: bool) -> io::Result<()> {
    let src = app0.to_str().ok_or_else(|| err(format!("non-UTF-8 path {}", app0.display())))?;
    let dst = format!("{SYSTEM_EX_APP}/{title_id}");
    // Only folder sources get a backport; only the fresh-cache path (keep_active) keeps the overlay.
    if keep_active && backport.and_then(|b| b.to_str()).is_some_and(|b| backport_active(title_id, &dst, src, b)) {
        return Ok(());
    }
    let same = prepare_nullfs(title_id, src)?;
    let _stack = lock_stacks();
    mount_locked(title_id, src, backport, same)
}

/// After release_all (Stop, shutdown) nothing is mounted again; checked under `lock_stacks`.
fn refuse_stopping(title_id: &str) -> io::Result<()> {
    if crate::shutdown::stopping() {
        return Err(err(format!("{title_id}: Kraken Mount is stopping or in rest mode; not mounted")));
    }
    Ok(())
}

/// `mount_inner` under `lock_stacks`: the nullfs, the backport unionfs, the eboot check.
fn mount_locked(title_id: &str, src: &str, backport: Option<&Path>, same: bool) -> io::Result<()> {
    refuse_stopping(title_id)?;
    let dst = format!("{SYSTEM_EX_APP}/{title_id}");
    let mut mounted = usize::from(mount_title_nullfs(title_id, src, same)?);
    if let Some(backport) = backport {
        mount_backport_overlay(title_id, backport)?;
        mounted += 1;
    }
    if mounted == 0 {
        return Ok(());
    }
    check_eboot(title_id, &dst, src, mounted)
}

/// The home-screen tile: /user/app/KRKN00001/sce_sys/{param.json,icon0.png}, a web shortcut whose deeplinkUri opens the web UI
/// (shape from dump-forge tile.rs). Only sce_sys, as dump-forge does.
const TILE_ID: &str = "KRKN00001";
/// "pending" while not yet registered, else the param.json hash of the last successful registration.
const TILE_MARKER: &str = "/data/krakenmount/tile.ok";
/// FW 12+ (no TitleDir): the param.json hash of a tile staged in /user/app, waiting for the scan
/// pass's `install_all` (InstallAll registers it with every other /user/app folder).
static TILE_STAGED: Mutex<Option<String>> = Mutex::new(None);

/// A staged tile waits for `install_all`: the scan pass calls it even with no game staged.
pub fn tile_staged() -> bool {
    TILE_STAGED.lock().unwrap().is_some()
}

fn tile_param_json(port: u16) -> Vec<u8> {
    let param = serde_json::json!({
        "applicationCategoryType": 65536,
        "titleId": TILE_ID,
        "localizedParameters": {
            "defaultLanguage": "en-US",
            "en-US": { "titleName": "Kraken Mount" },
        },
        "deeplinkUri": format!("http://127.0.0.1:{port}/"),
    });
    (serde_json::to_string_pretty(&param).expect("json") + "\n").into_bytes()
}

/// FNV-1a 64, hex.
pub(crate) fn fnv1a(bytes: &[u8]) -> String {
    let h = bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| {
        (h ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3)
    });
    format!("{h:016x}")
}

/// Replaces `path` (temp file + rename) only when its bytes differ; true when written.
fn write_if_changed(path: &Path, bytes: &[u8]) -> io::Result<bool> {
    if fs::read(path).ok().as_deref() == Some(bytes) {
        return Ok(false);
    }
    let tmp = path.with_extension("krkn-tmp");
    let r = ctx(fs::write(&tmp, bytes), || format!("write {}", tmp.display()))
        .and_then(|()| ctx(fs::rename(&tmp, path), || format!("rename -> {}", path.display())));
    if r.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    r?;
    Ok(true)
}

/// Rows of the tile in app.db's tbl_contentinfo (SMP's title list table); None when app.db
/// cannot be queried (logged).
fn tile_in_app_db() -> Option<bool> {
    const SQL: &str = "SELECT COUNT(*) FROM tbl_contentinfo WHERE titleId = ?1";
    let (path, sql, tid) = (CString::new(APP_DB).ok()?, CString::new(SQL).ok()?, CString::new(TILE_ID).ok()?);
    let mut msg = [0 as c_char; 256];
    let _guard = APP_DB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let rows = unsafe { km_sqlite_exec1(path.as_ptr(), sql.as_ptr(), tid.as_ptr(), msg.as_mut_ptr(), msg.len()) };
    if rows < 0 {
        let e = unsafe { CStr::from_ptr(msg.as_ptr()) }.to_string_lossy();
        log!("tile {TILE_ID}: query {APP_DB} failed: {e}; trusting {TILE_MARKER}");
        return None;
    }
    Some(rows > 0)
}

/// True when app.db marks the title not uninstallable (`uninstallable = 0`). An unreadable app.db is an
/// error: the caller refuses (fail closed).
pub fn uninstall_blocked(tid: &str) -> io::Result<bool> {
    const SQL: &str = "SELECT COUNT(*) FROM tbl_contentinfo WHERE titleId = ?1 AND uninstallable = 0";
    let (path, sql, tid) = (CString::new(APP_DB).map_err(|e| err(e.to_string()))?, CString::new(SQL).map_err(|e| err(e.to_string()))?, CString::new(tid).map_err(|e| err(e.to_string()))?);
    let mut msg = [0 as c_char; 256];
    let _guard = APP_DB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let rows = unsafe { km_sqlite_exec1(path.as_ptr(), sql.as_ptr(), tid.as_ptr(), msg.as_mut_ptr(), msg.len()) };
    if rows < 0 {
        return Err(err(unsafe { CStr::from_ptr(msg.as_ptr()) }.to_string_lossy().into_owned()));
    }
    Ok(rows > 0)
}

/// Registers the tile when tile.ok lacks the current param.json hash, a file changed, or app.db
/// has no row for it (a wiped /data/krakenmount, or the system dropped it).
fn ensure_tile(port: u16) -> io::Result<String> {
    let app_dir = Path::new(APP_BASE).join(TILE_ID);
    let marker = fs::read_to_string(TILE_MARKER).ok().map(|s| s.trim().to_string());
    let sys = app_dir.join("sce_sys");
    ctx(fs::create_dir_all(&sys), || format!("mkdir {}", sys.display()))?;
    let param = tile_param_json(port);
    let hash = fnv1a(&param);
    let mut written = Vec::new();
    // No bundled icon (logged): the one on disk stays.
    let icon = crate::bundled("icon0.png");
    for (name, bytes) in [("param.json", Some(&param[..])), ("icon0.png", icon.as_deref())] {
        let Some(bytes) = bytes else { continue };
        if write_if_changed(&sys.join(name), bytes)? {
            written.push(name);
        }
    }
    // ponytail: app.db unreadable = trust the marker, so a FW 12+ start does not pay ~20 s for nothing.
    let in_db = tile_in_app_db();
    if written.is_empty() && marker.as_deref() == Some(hash.as_str()) && in_db != Some(false) {
        return Ok(format!("up to date (port {port})"));
    }
    if in_db == Some(false) {
        log!("tile {TILE_ID}: not in {APP_DB}; registering it");
    }
    ctx(fs::write(TILE_MARKER, "pending\n"), || format!("write {TILE_MARKER}"))?;
    if INSTALL_FN.get_or_init(resolve_install).is_err() {
        *TILE_STAGED.lock().unwrap() = Some(hash);
        return Ok(format!("staged for the next sceAppInstUtilAppInstallAll, wrote {written:?}"));
    }
    install_title_dir(TILE_ID)?;
    ctx(fs::write(TILE_MARKER, format!("{hash}\n")), || format!("write {TILE_MARKER}"))?;
    Ok(format!("registered, deeplink http://127.0.0.1:{port}/, wrote {written:?}"))
}

/// Installs or refreshes the home-screen tile for the web UI on `port`. Never fails the caller:
/// the outcome goes to the log, and a failed registration is retried on the next start.
pub fn register_tile(port: u16) {
    match ensure_tile(port) {
        Ok(what) => log!("tile {TILE_ID}: {what}"),
        Err(e) => log!("tile {TILE_ID}: not registered: {e}"),
    }
}
