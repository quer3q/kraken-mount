//! NTFS USB volumes through NTFS-3G (libntfs-3g, GPL-2.0-or-later, behind the `kntfs_` shim in
//! ps5/ntfs3g.c) over PS5-NTFS-BROWSER's raw-disk and partition code (vendor/ntfs-browser, GPL-3.0).
//! The volume manager is ours (rules ported from that project's vfs.c): `rescan` looks at the /dev/da*
//! nodes that back no mounted file system, mounts the NTFS partitions it finds, and drops the ones
//! whose node is gone. A volume is an `Arc<Vol>`: an eject or a release never frees one a Files job
//! or the install server still holds (the last Arc drops `kntfs_umount`).
use std::ffi::{CStr, CString};
use std::io;
use std::os::raw::{c_char, c_int, c_void};
use std::sync::{Arc, Mutex, MutexGuard};

use super::{Entry, Fs, ReadAt, WriteSeq};

#[derive(Clone, Debug, Default)]
pub struct Volume {
    pub id: String,
    pub label: String,
    pub total: u64,
    pub free: Option<u64>,
    pub writable: bool,
    pub dirty: bool,
    /// Why it can't be written, when it can't.
    pub reason: Option<String>,
}

// ---- the C side (ps5/ntfs3g.c over libntfs-3g; bdev and part from vendor/ntfs-browser) ----

#[repr(C)]
struct NtfsVol {
    _p: [u8; 0],
}
#[repr(C)]
struct NtfsFile {
    _p: [u8; 0],
}
#[repr(C)]
struct NtfsWfile {
    _p: [u8; 0],
}
#[repr(C)]
struct Bdev {
    _p: [u8; 0],
}
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct NtfsStat {
    inode: u64,
    size: u64,
    alloc: u64,
    crtime: i64,
    mtime: i64,
    atime: i64,
    attrs: u32,
    nlink: u32,
    is_dir: c_int,
}
#[repr(C)]
struct NtfsInfo {
    label: [c_char; 128],
    serial: u64,
    total_bytes: u64,
    cluster_size: u32,
    mft_record_size: u32,
    ver_major: u8,
    ver_minor: u8,
    dirty: c_int,
}
#[repr(C)]
struct Part {
    offset: u64,
    size: u64,
    index: c_int,
    scheme: [c_char; 8],
}
const PART_MAX: usize = 32;
type DirCb = extern "C" fn(*mut c_void, *const c_char, *const NtfsStat) -> c_int;

extern "C" {
    fn bdev_open(path: *const c_char) -> *mut Bdev;
    fn bdev_slice(parent: *mut Bdev, offset: u64, size: u64) -> *mut Bdev;
    fn bdev_close(b: *mut Bdev);
    fn part_scan(b: *mut Bdev, parts: *mut Part, max: c_int) -> c_int;
    fn part_is_ntfs(b: *mut Bdev) -> c_int;
    fn kntfs_mount(b: *mut Bdev, out: *mut *mut NtfsVol, err: *mut c_char, errlen: usize) -> c_int;
    fn kntfs_umount(v: *mut NtfsVol);
    fn kntfs_get_info(v: *mut NtfsVol, info: *mut NtfsInfo);
    fn kntfs_free_bytes(v: *mut NtfsVol, out: *mut u64) -> c_int;
    fn kntfs_lookup(v: *mut NtfsVol, path: *const c_char, inode: *mut u64) -> c_int;
    fn kntfs_stat(v: *mut NtfsVol, inode: u64, st: *mut NtfsStat) -> c_int;
    fn kntfs_readdir(v: *mut NtfsVol, dir: u64, cb: DirCb, ctx: *mut c_void) -> c_int;
    fn kntfs_open(v: *mut NtfsVol, inode: u64, out: *mut *mut NtfsFile) -> c_int;
    fn kntfs_pread(f: *mut NtfsFile, buf: *mut c_void, len: usize, off: u64) -> isize;
    fn kntfs_file_size(f: *const NtfsFile) -> u64;
    fn kntfs_close(f: *mut NtfsFile);
    fn kntfs_can_write(v: *mut NtfsVol, why: *mut c_char, len: usize) -> c_int;
    fn kntfs_enable_write(v: *mut NtfsVol, err: *mut c_char, errlen: usize) -> c_int;
    fn kntfs_is_writable(v: *mut NtfsVol) -> c_int;
    fn kntfs_disable_write(v: *mut NtfsVol) -> c_int;
    fn kntfs_sync(v: *mut NtfsVol) -> c_int;
    fn kntfs_mkdir(v: *mut NtfsVol, parent: u64, name: *const c_char, mtime: i64, inode: *mut u64) -> c_int;
    fn kntfs_create(v: *mut NtfsVol, parent: u64, name: *const c_char, size: u64, mtime: i64, out: *mut *mut NtfsWfile) -> c_int;
    fn kntfs_unlink(v: *mut NtfsVol, parent: u64, name: *const c_char) -> c_int;
    fn kntfs_wwrite(f: *mut NtfsWfile, buf: *const c_void, len: usize) -> c_int;
    fn kntfs_wclose(f: *mut NtfsWfile) -> c_int;
    fn kntfs_rename(v: *mut NtfsVol, from_parent: u64, from: *const c_char, to_parent: u64, to: *const c_char) -> c_int;
}

fn cstr(buf: &[c_char]) -> String {
    let b: Vec<u8> = buf.iter().take_while(|&&c| c != 0).map(|&c| c as u8).collect();
    String::from_utf8_lossy(&b).into_owned()
}

/// The driver's `-errno`.
fn errno(rc: c_int) -> io::Error {
    io::Error::from_raw_os_error(if rc < 0 { -rc } else { libc::EIO })
}

fn cpath(s: &str) -> io::Result<CString> {
    CString::new(s).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "not a valid path"))
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

// ---- pure rules ----

/// `da<digit>...` without a dot (".crypt" views), as vfs.c candidates().
fn node_ok(name: &str) -> bool {
    name.len() > 2 && name.starts_with("da") && name.as_bytes()[2].is_ascii_digit() && !name.contains('.')
}

/// A mounted file system's f_mntfromname that backs this node: the node itself or one of its
/// partition nodes (`da1` vs `/dev/da1s1`, never `da10`).
fn backs(node: &str, from: &str) -> bool {
    let from = from.strip_prefix("/dev/").unwrap_or(from);
    from.strip_prefix(node).is_some_and(|rest| rest.is_empty() || !rest.as_bytes()[0].is_ascii_digit())
}

/// Volume id: the partition's device name (`da1s1` MBR, `da1p2` GPT, `da1` / `da1s1` unpartitioned).
fn vol_id(node: &str, scheme: &str, index: i32) -> String {
    match scheme {
        "mbr" => format!("{node}s{index}"),
        "gpt" => format!("{node}p{index}"),
        _ => node.to_string(),
    }
}

// ---- volumes ----

struct Vol {
    p: *mut NtfsVol,
    id: String,
    node: String,
    label: String,
    serial: u64,
    total: u64,
}

// ps5/ntfs3g.c: every function takes the volume's mutex.
unsafe impl Send for Vol {}
unsafe impl Sync for Vol {}

impl Vol {
    fn writable(&self) -> bool {
        unsafe { kntfs_is_writable(self.p) != 0 }
    }
    /// After a metadata op that is done: a failed flush is only logged (vswap must know a rename happened).
    fn sync(&self) {
        if self.writable() && unsafe { kntfs_sync(self.p) } != 0 {
            log!("ntfs {}: sync failed", self.id);
        }
    }
    /// Writes off (EROFS for any straggler) and flushed; Err when the flush failed.
    fn write_off(&self) -> Result<(), String> {
        match unsafe { kntfs_disable_write(self.p) } {
            0 => Ok(()),
            rc => {
                log!("ntfs {} ({}): flush failed: {}", self.id, self.node, errno(rc));
                Err("could not flush the drive: don't unplug it".into())
            }
        }
    }
}

impl Drop for Vol {
    fn drop(&mut self) {
        self.sync();
        unsafe { kntfs_umount(self.p) };
    }
}

#[derive(Default)]
struct Probed {
    node: String,
    rejected: bool,
    tries: u32,
}

static VOLS: Mutex<Vec<Arc<Vol>>> = Mutex::new(Vec::new());
static MEMO: Mutex<Vec<Probed>> = Mutex::new(Vec::new());
static SCAN: Mutex<()> = Mutex::new(());

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn find(id: &str) -> Option<Arc<Vol>> {
    lock(&VOLS).iter().find(|v| v.id == id).cloned()
}

/// Mounts every NTFS partition of one node: Ok(true) = something is mounted, Ok(false) = no NTFS
/// here, Err = the node could not be opened (a new drive may need a moment).
fn probe(node: &str) -> Result<bool, ()> {
    let name = node.rsplit('/').next().unwrap_or(node);
    let Ok(c) = CString::new(node) else { return Ok(false) };
    let b = unsafe { bdev_open(c.as_ptr()) };
    if b.is_null() {
        return Err(());
    }
    let mut parts: Vec<Part> = (0..PART_MAX).map(|_| Part { offset: 0, size: 0, index: 0, scheme: [0; 8] }).collect();
    let n = unsafe { part_scan(b, parts.as_mut_ptr(), PART_MAX as c_int) }.clamp(0, PART_MAX as c_int) as usize;
    let mut mounted = false;
    for p in &parts[..n] {
        let s = unsafe { bdev_slice(b, p.offset, p.size) };
        if s.is_null() {
            continue;
        }
        if unsafe { part_is_ntfs(s) } == 0 {
            unsafe { bdev_close(s) };
            continue;
        }
        let (mut nv, mut err) = (std::ptr::null_mut(), [0 as c_char; 128]);
        if unsafe { kntfs_mount(s, &mut nv, err.as_mut_ptr(), err.len()) } != 0 || nv.is_null() {
            log!("ntfs {node}: partition {}: {}", p.index, cstr(&err));
            unsafe { bdev_close(s) };
            continue;
        }
        // The volume owns `s` now.
        let mut info: NtfsInfo = unsafe { std::mem::zeroed() };
        unsafe { kntfs_get_info(nv, &mut info) };
        if lock(&VOLS).iter().any(|v| v.serial == info.serial) {
            // The same volume through another node (da1 and da1s1).
            unsafe { kntfs_umount(nv) };
            mounted = true;
            continue;
        }
        // Writable by default; a dirty or hibernated volume refuses and stays read-only.
        let mut why = [0 as c_char; 256];
        if unsafe { kntfs_enable_write(nv, why.as_mut_ptr(), why.len()) } != 0 {
            log!("ntfs {node}: read-only: {}", cstr(&why));
        }
        let mut free = 0u64;
        unsafe { kntfs_free_bytes(nv, &mut free) }; // the first call scans $Bitmap: done here, not in the web thread
        let id = vol_id(name, &cstr(&p.scheme), p.index);
        let label = cstr(&info.label);
        log!("ntfs {id}: mounted from {node} ({label:?}, {} bytes, writable {})", info.total_bytes, unsafe { kntfs_is_writable(nv) } != 0);
        lock(&VOLS).push(Arc::new(Vol { p: nv, id, node: node.to_string(), label, serial: info.serial, total: info.total_bytes }));
        mounted = true;
    }
    unsafe { bdev_close(b) };
    Ok(mounted)
}

/// Netfs thread, every 5 s: /dev/da* nodes that back no mounted file system, NTFS found by its boot sector.
pub fn rescan() {
    let _scan = lock(&SCAN);
    // No new mount while the console shuts down or rests; checked under SCAN so none follows release_all.
    if crate::shutdown::stopping() || crate::shutdown::sleeping() {
        return;
    }
    // Without the mount table a node backing a mounted file system could be probed: do nothing.
    // A Files job that outlived release_all may still write through an old mount: no second mount of its drive.
    if crate::files::uses("ntfs://") {
        return;
    }
    let Ok(table) = crate::register::statfs_table() else { return };
    let mounted: Vec<String> = table.iter().map(|s| crate::launch::c_field(&s.f_mntfromname)).collect();
    let mut cand: Vec<String> = std::fs::read_dir("/dev").into_iter().flatten().flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| node_ok(n) && !mounted.iter().any(|m| backs(n, m)))
        .map(|n| format!("/dev/{n}"))
        .collect();
    cand.sort();
    // The node is gone (or a file system took it): the volume goes, its handles finish on their own.
    let gone: Vec<Arc<Vol>> = {
        let mut v = lock(&VOLS);
        let (keep, gone): (Vec<_>, Vec<_>) = v.drain(..).partition(|x| cand.contains(&x.node));
        *v = keep;
        gone
    };
    for g in &gone {
        log!("ntfs {}: {} is gone; unmounted", g.id, g.node);
    }
    drop(gone);
    lock(&MEMO).retain(|p| cand.contains(&p.node));
    for node in &cand {
        if lock(&VOLS).iter().any(|v| &v.node == node) || lock(&MEMO).iter().any(|p| &p.node == node && p.rejected) {
            continue;
        }
        let rc = probe(node);
        let holds = lock(&VOLS).iter().any(|v| &v.node == node);
        let mut memo = lock(&MEMO);
        let i = memo.iter().position(|p| &p.node == node).unwrap_or_else(|| {
            memo.push(Probed { node: node.clone(), ..Default::default() });
            memo.len() - 1
        });
        let p = &mut memo[i];
        match rc {
            // No NTFS, or a duplicate view of a mounted volume (holds none): not probed again.
            Ok(m) => (p.rejected, p.tries) = (!m || !holds, 0),
            Err(()) => {
                p.tries += 1;
                p.rejected = p.tries >= 5; // ponytail: a drive that never opens is retried after a replug only
            }
        }
    }
}

pub fn volumes() -> Vec<Volume> {
    // The driver calls take the volume's lock: not under VOLS.
    let all: Vec<Arc<Vol>> = lock(&VOLS).clone();
    all.iter().map(|v| {
        let mut info: NtfsInfo = unsafe { std::mem::zeroed() };
        unsafe { kntfs_get_info(v.p, &mut info) };
        let writable = v.writable();
        let reason = (!writable).then(|| {
            let mut why = [0 as c_char; 256];
            match unsafe { kntfs_can_write(v.p, why.as_mut_ptr(), why.len()) } {
                0 => "writing is switched off".to_string(),
                _ => cstr(&why),
            }
        });
        let mut free = 0u64;
        let free = (unsafe { kntfs_free_bytes(v.p, &mut free) } == 0).then_some(free);
        Volume {
            id: v.id.clone(),
            label: if v.label.is_empty() { "NTFS".into() } else { format!("NTFS {}", v.label) },
            total: v.total,
            free,
            writable,
            dirty: info.dirty != 0,
            reason,
        }
    }).collect()
}

pub fn get(id: &str) -> io::Result<Arc<dyn Fs>> {
    match find(id) {
        Some(v) => Ok(Arc::new(NtfsFs(v))),
        None => Err(io::Error::new(io::ErrorKind::NotFound, "no such NTFS volume")),
    }
}

pub fn set_writable(id: &str, on: bool) -> Result<(), String> {
    let v = find(id).ok_or("no such NTFS volume")?;
    if on {
        let mut err = [0 as c_char; 256];
        if unsafe { kntfs_enable_write(v.p, err.as_mut_ptr(), err.len()) } != 0 {
            return Err(cstr(&err));
        }
    } else {
        v.write_off()?;
    }
    log!("ntfs {id}: writing {}", if on { "on" } else { "off" });
    Ok(())
}

/// Sync, then forget the volume; the memo keeps the node out until it is replugged.
pub fn eject(id: &str) -> Result<(), String> {
    let _scan = lock(&SCAN);
    // Writes off and flushed first, as release_all; a failed flush keeps the volume listed.
    find(id).ok_or("no such NTFS volume")?.write_off()?;
    let v = {
        let mut all = lock(&VOLS);
        let i = all.iter().position(|v| v.id == id).ok_or("no such NTFS volume")?;
        all.remove(i)
    };
    let mut memo = lock(&MEMO);
    match memo.iter_mut().find(|p| p.node == v.node) {
        Some(p) => p.rejected = true,
        None => memo.push(Probed { node: v.node.clone(), rejected: true, tries: 0 }),
    }
    log!("ntfs {id}: ejected");
    Ok(())
}

/// Shutdown and rest mode: every volume synced and unmounted (the last handle's drop for one still in use).
pub fn release_all() {
    let _scan = lock(&SCAN);
    let all: Vec<Arc<Vol>> = lock(&VOLS).drain(..).collect();
    lock(&MEMO).clear();
    // Writing off flushes, and a straggling writer then gets EROFS instead of writing to a released volume.
    // ponytail: one retry, then the last drop unmounts anyway (ntfs_umount flushes once more); the power is going.
    for v in &all {
        if v.write_off().is_err() && v.write_off().is_err() {
            log!("ntfs {}: still not flushed at release; Windows may ask for a disk check", v.id);
        }
    }
    if !all.is_empty() {
        log!("ntfs: released {} volume(s)", all.len());
    }
}

// ---- Fs ----

struct NtfsFs(Arc<Vol>);

fn entry(name: &str, st: &NtfsStat) -> Entry {
    Entry { name: name.to_string(), dir: st.is_dir != 0, size: if st.is_dir != 0 { 0 } else { st.size }, mtime: st.mtime }
}

extern "C" fn on_entry(ctx: *mut c_void, name: *const c_char, st: *const NtfsStat) -> c_int {
    if ctx.is_null() || name.is_null() || st.is_null() {
        return 1;
    }
    // SAFETY: ctx is the `&mut Vec<Entry>` list() passed, name a NUL-terminated string, st valid for the call.
    let (out, name, st) = unsafe { (&mut *(ctx as *mut Vec<Entry>), CStr::from_ptr(name), &*st) };
    out.push(entry(&name.to_string_lossy(), st));
    0
}

/// "a/b/c" -> ("a/b", "c"); a root-level name has the parent "".
fn split(rel: &str) -> io::Result<(&str, &str)> {
    if rel.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a valid path"));
    }
    Ok(rel.rsplit_once('/').unwrap_or(("", rel)))
}

impl NtfsFs {
    fn lookup(&self, rel: &str) -> io::Result<u64> {
        let c = cpath(rel)?;
        let mut ino = 0u64;
        match unsafe { kntfs_lookup(self.0.p, c.as_ptr(), &mut ino) } {
            0 => Ok(ino),
            rc => Err(errno(rc)),
        }
    }
    fn stat_ino(&self, ino: u64) -> io::Result<NtfsStat> {
        let mut st = NtfsStat::default();
        match unsafe { kntfs_stat(self.0.p, ino, &mut st) } {
            0 => Ok(st),
            rc => Err(errno(rc)),
        }
    }
    /// [`Self::writable`] and `rel` is no `$Extend` entry: its records have user numbers but are NTFS metadata.
    fn writable_at(&self, rel: &str) -> io::Result<()> {
        self.writable()?;
        if rel.split('/').next().is_some_and(|c| c.eq_ignore_ascii_case("$Extend")) {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "is NTFS metadata"));
        }
        Ok(())
    }
    fn writable(&self) -> io::Result<()> {
        if self.0.writable() {
            Ok(())
        } else {
            Err(io::Error::new(io::ErrorKind::PermissionDenied, "this NTFS drive is read-only"))
        }
    }
    /// The parent directory's inode and the new name, for the write calls.
    fn parent(&self, rel: &str) -> io::Result<(u64, CString)> {
        let (dir, name) = split(rel)?;
        Ok((self.lookup(dir)?, cpath(name)?))
    }
    fn unlink(&self, rel: &str, want_dir: bool) -> io::Result<()> {
        self.writable_at(rel)?;
        let (pino, cname) = self.parent(rel)?;
        let st = self.stat_ino(self.lookup(rel)?)?;
        if (st.is_dir != 0) != want_dir {
            return Err(io::Error::from_raw_os_error(if want_dir { libc::ENOTDIR } else { libc::EISDIR }));
        }
        match unsafe { kntfs_unlink(self.0.p, pino, cname.as_ptr()) } {
            0 => { self.0.sync(); Ok(()) }
            rc => Err(errno(rc)),
        }
    }
}

impl Fs for NtfsFs {
    fn list(&self, rel: &str) -> io::Result<Vec<Entry>> {
        let ino = self.lookup(rel)?;
        if self.stat_ino(ino)?.is_dir == 0 {
            return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
        }
        let mut out: Vec<Entry> = Vec::new();
        match unsafe { kntfs_readdir(self.0.p, ino, on_entry, &mut out as *mut Vec<Entry> as *mut c_void) } {
            0 => Ok(out),
            rc => Err(errno(rc)),
        }
    }

    fn stat(&self, rel: &str) -> io::Result<Entry> {
        let st = self.stat_ino(self.lookup(rel)?)?;
        Ok(entry(rel.rsplit('/').next().unwrap_or(""), &st))
    }

    fn open(&self, rel: &str) -> io::Result<Box<dyn ReadAt>> {
        let ino = self.lookup(rel)?;
        let mut f = std::ptr::null_mut();
        match unsafe { kntfs_open(self.0.p, ino, &mut f) } {
            0 if !f.is_null() => Ok(Box::new(NtfsRead { size: unsafe { kntfs_file_size(f) }, f, _v: self.0.clone() })),
            0 => Err(errno(0)),
            rc if rc == -libc::EOPNOTSUPP => Err(io::Error::new(io::ErrorKind::Unsupported, "a Windows reparse point (compressed, deduped or a link): not read")),
            rc => Err(errno(rc)),
        }
    }

    fn create(&self, rel: &str, size: u64) -> io::Result<Box<dyn WriteSeq>> {
        self.writable_at(rel)?;
        let (pino, cname) = self.parent(rel)?;
        let mut f = std::ptr::null_mut();
        match unsafe { kntfs_create(self.0.p, pino, cname.as_ptr(), size, now(), &mut f) } {
            0 if !f.is_null() => Ok(Box::new(NtfsWrite { f, v: self.0.clone() })),
            0 => Err(errno(0)),
            rc => Err(errno(rc)),
        }
    }

    fn mkdir(&self, rel: &str) -> io::Result<()> {
        self.writable_at(rel)?;
        let (pino, cname) = self.parent(rel)?;
        let mut ino = 0u64;
        match unsafe { kntfs_mkdir(self.0.p, pino, cname.as_ptr(), now(), &mut ino) } {
            0 => { self.0.sync(); Ok(()) }
            rc => Err(errno(rc)),
        }
    }

    // Never replaces (EEXIST); kntfs_rename checks only a folder moved straight into itself.
    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        self.writable_at(from)?;
        self.writable_at(to)?;
        if to.starts_with(&format!("{from}/")) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "can't move a folder into itself"));
        }
        let (fp, fname) = self.parent(from)?;
        let (tp, tname) = self.parent(to)?;
        match unsafe { kntfs_rename(self.0.p, fp, fname.as_ptr(), tp, tname.as_ptr()) } {
            0 => { self.0.sync(); Ok(()) }
            rc => Err(errno(rc)),
        }
    }

    fn remove(&self, rel: &str) -> io::Result<()> {
        self.unlink(rel, false)
    }

    // kntfs_unlink itself refuses a folder with contents (ENOTEMPTY).
    fn rmdir(&self, rel: &str) -> io::Result<()> {
        self.unlink(rel, true)
    }

    fn free_space(&self, _rel: &str) -> Option<u64> {
        let mut free = 0u64;
        (unsafe { kntfs_free_bytes(self.0.p, &mut free) } == 0).then_some(free)
    }
}

struct NtfsRead {
    f: *mut NtfsFile,
    size: u64,
    _v: Arc<Vol>, // dropped after the file is closed
}

unsafe impl Send for NtfsRead {}
unsafe impl Sync for NtfsRead {}

impl ReadAt for NtfsRead {
    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<usize> {
        if off >= self.size || buf.is_empty() {
            return Ok(0);
        }
        match unsafe { kntfs_pread(self.f, buf.as_mut_ptr() as *mut c_void, buf.len(), off) } {
            n if n >= 0 => Ok(n as usize),
            n => Err(errno(n as c_int)),
        }
    }
    fn size(&self) -> u64 {
        self.size
    }
}

impl Drop for NtfsRead {
    fn drop(&mut self) {
        unsafe { kntfs_close(self.f) };
    }
}

struct NtfsWrite {
    f: *mut NtfsWfile,
    v: Arc<Vol>,
}

unsafe impl Send for NtfsWrite {}

impl NtfsWrite {
    fn close(&mut self) -> c_int {
        let f = std::mem::replace(&mut self.f, std::ptr::null_mut());
        if f.is_null() { 0 } else { unsafe { kntfs_wclose(f) } }
    }
}

impl WriteSeq for NtfsWrite {
    fn write(&mut self, buf: &[u8]) -> io::Result<()> {
        if self.f.is_null() {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "the file is closed"));
        }
        match unsafe { kntfs_wwrite(self.f, buf.as_ptr() as *const c_void, buf.len()) } {
            0 => Ok(()),
            rc => Err(errno(rc)),
        }
    }
    // kntfs_sync after each finished file.
    fn finish(mut self: Box<Self>) -> io::Result<()> {
        match self.close() {
            0 => {}
            rc => return Err(errno(rc)),
        }
        match unsafe { kntfs_sync(self.v.p) } {
            0 => Ok(()),
            rc => Err(errno(rc)),
        }
    }
}

impl Drop for NtfsWrite {
    fn drop(&mut self) {
        self.close(); // abandoned: the caller removes the partial file
    }
}
