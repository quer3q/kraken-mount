//! Game discovery over the scan roots (DESIGN.md).
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Error, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Packing {
    Plain,
    Zstd,
    Lz4,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Pkg,
    Folder(Packing),
    /// A game installed on the console (installed.rs): /user/app/<TID> or /mnt/extN/user/app/<TID>.
    Installed,
    /// A fake-signed PS4 base .pkg fake-installed the ps4mount way (ps4fake.rs).
    Ps4Pkg,
}

/// Duplicate rank, lower wins (claim).
pub fn rank(kind: Kind) -> u8 {
    match kind {
        Kind::Installed => 0,
        Kind::Pkg | Kind::Ps4Pkg => 1,
        Kind::Folder(Packing::Zstd) => 2,
        Kind::Folder(Packing::Lz4) => 3,
        Kind::Folder(Packing::Plain) => 4,
    }
}

/// An internal console install run through ng (ampr_installed): a pkg source at
/// /user/app/<TID>/app.pkg. The console's registration stays; only /system_ex/app/<TID> is ours.
pub fn installed_pkg(src: &Source) -> bool {
    src.kind == Kind::Pkg && src.path.starts_with("/user/app")
}

#[derive(Clone, Debug)]
pub struct Source {
    pub path: PathBuf,
    pub kind: Kind,
    pub title_id: String,
    pub title_name: String,
    pub version: String,
    /// Mount of the drive holding `path` ("/data", "/mnt/usb0").
    pub drive: String,
    /// .pkg or image file size; 0 for folders.
    pub size: u64,
    pub backport: Option<PathBuf>,
    /// The .exfat/.ffpkg/.ffpfs/.ffpfsc image holding the game folder `path` (mounted under
    /// image::MOUNT_BASE; a .ffpfsc's game is in its inner image's mount).
    pub image: Option<PathBuf>,
}

impl Source {
    /// What lies in the scan root: an image game's image file, else `path`. `exclude` entries and
    /// deletes go by it.
    pub fn origin(&self) -> &Path {
        self.image.as_deref().unwrap_or(&self.path)
    }
}

pub struct ScanResult {
    pub games: Vec<Source>,
    pub duplicates: Vec<Source>,
    pub errors: Vec<(PathBuf, String)>,
    /// Sources still being copied (stability_wait_seconds): path and title id when known.
    /// Skipped this pass, but not gone: the caller keeps their entry, registration and cache.
    pub unstable: Vec<(PathBuf, Option<String>)>,
    /// Patch and DLC .pkg files in the scan roots (same candidates, exclusions and stability wait).
    pub packages: Vec<Package>,
    /// Where the scan's time went, for the slow-pass log line.
    pub timing: String,
}

impl Kind {
    /// Every kind; `Source::from_json` searches it, so a new variant added here is read back.
    pub const ALL: [Kind; 6] = [Kind::Pkg, Kind::Folder(Packing::Plain), Kind::Folder(Packing::Zstd), Kind::Folder(Packing::Lz4),
        Kind::Installed, Kind::Ps4Pkg];
}

/// The Source JSON's kind name (last_pass.json, scan_memo.json); cache.rs `kind_name` derives the stamp's from it.
pub fn kind_str(kind: Kind) -> &'static str {
    match kind {
        Kind::Pkg => "pkg",
        Kind::Folder(Packing::Plain) => "plain",
        Kind::Folder(Packing::Zstd) => "zstd",
        Kind::Folder(Packing::Lz4) => "lz4",
        Kind::Installed => "installed",
        Kind::Ps4Pkg => "ps4pkg",
    }
}

fn pkg_kind_str(kind: PkgKind) -> &'static str {
    match kind {
        PkgKind::Base => "base",
        PkgKind::Patch => "patch",
        PkgKind::Dlc => "dlc",
    }
}

fn pkg_kind_of(s: &str) -> Option<PkgKind> {
    [PkgKind::Base, PkgKind::Patch, PkgKind::Dlc].into_iter().find(|k| pkg_kind_str(*k) == s)
}

impl Source {
    /// For the last-pass snapshot (main.rs); `from_json` reads it back.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "path": self.path.to_str(), "kind": kind_str(self.kind), "tid": self.title_id, "name": self.title_name,
            "version": self.version, "drive": self.drive, "size": self.size,
            "backport": self.backport.as_ref().map(|p| p.to_str()), "image": self.image.as_ref().map(|p| p.to_str()),
        })
    }

    /// None for anything `to_json` did not write (a non-UTF-8 path included): the entry is dropped.
    pub fn from_json(v: &serde_json::Value) -> Option<Source> {
        // null = None; any other non-string is a bad entry.
        let opt = |k: &str| match &v[k] {
            serde_json::Value::Null => Some(None),
            p => p.as_str().map(|p| Some(PathBuf::from(p))),
        };
        let kind = v["kind"].as_str()?;
        Some(Source {
            path: PathBuf::from(v["path"].as_str()?),
            kind: Kind::ALL.into_iter().find(|k| kind_str(*k) == kind)?,
            title_id: v["tid"].as_str().filter(|t| valid_tid(t))?.to_owned(),
            title_name: v["name"].as_str()?.to_owned(), version: v["version"].as_str()?.to_owned(),
            drive: v["drive"].as_str()?.to_owned(), size: v["size"].as_u64()?,
            backport: opt("backport")?, image: opt("image")?,
        })
    }
}

impl Package {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "path": self.path.to_str(), "kind": pkg_kind_str(self.kind), "cid": self.content_id, "tid": self.title_id,
            "name": self.title_name, "version": self.version, "size": self.size, "drive": self.drive,
            "retail": self.retail,
        })
    }

    pub fn from_json(v: &serde_json::Value) -> Option<Package> {
        Some(Package {
            path: PathBuf::from(v["path"].as_str()?), kind: pkg_kind_of(v["kind"].as_str()?)?,
            content_id: v["cid"].as_str()?.to_owned(), title_id: v["tid"].as_str()?.to_owned(),
            title_name: v["name"].as_str()?.to_owned(), version: v["version"].as_str()?.to_owned(),
            size: v["size"].as_u64()?, drive: v["drive"].as_str()?.to_owned(),
            retail: v["retail"].as_bool().unwrap_or(false),
        })
    }
}

/// Seconds since the youngest max(mtime, ctime) of `paths` when under `wait` (SMP sm_stability.c); None = stable.
/// A future clock counts as stable, as in SMP; unstat-able paths are ignored (the scan reports them).
/// `still_written`, or 0 while a Files job writes at `path` (the mtime check is off at wait 0).
fn in_flight(probe: &[PathBuf], path: &Path, wait: u64) -> Option<u64> {
    still_written(probe, wait).or_else(|| crate::files::writing(path).then_some(0))
}

/// The paths a game folder's stability check looks at.
fn folder_probe(path: &Path, param: &Path) -> [PathBuf; 5] {
    [path.to_path_buf(), param.parent().unwrap_or(path).to_path_buf(), param.to_path_buf(), path.join("eboot.bin"),
        ci_path(path, "sce_sys/param.sfo")]
}

/// The scan's check for a source still being copied (stability wait, a Files job), for fast start.
pub fn source_in_flight(origin: &Path, wait: u64) -> bool {
    match game_param(origin).filter(|_| origin.is_dir() && !is_backports(origin)) {
        Some(param) => in_flight(&folder_probe(origin, &param), origin, wait).is_some(),
        None => in_flight(&[origin.to_path_buf()], origin, wait).is_some(),
    }
}

pub fn still_written(paths: &[PathBuf], wait: u64) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    if wait == 0 {
        return None;
    }
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).ok()?.as_secs() as i64;
    paths.iter().filter_map(|p| fs::metadata(p).ok())
        .map(|m| now - m.mtime().max(m.ctime()))
        .filter(|&age| (0..wait as i64).contains(&age))
        .min()
        .map(|age| age as u64)
}

/// Records an unstable source; logs it once until it is stable again.
fn skip_unstable(result: &mut ScanResult, path: PathBuf, tid: Option<String>, age: u64) {
    let logged = UNSTABLE.get_or_init(|| Mutex::new(HashSet::new()));
    if logged.lock().unwrap_or_else(|e| e.into_inner()).insert(path.clone()) {
        let label = tid.clone().unwrap_or_else(|| path.display().to_string());
        log!("{label}: source still being written (changed {age} s ago), waiting");
    }
    result.unstable.push((path, tid));
}

/// Unstable sources already logged.
static UNSTABLE: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();

type PkgParam = Result<(String, String, String), String>;
type PkgMemo = HashMap<PathBuf, (u64, SystemTime, PkgParam)>;
static PKG_MEMO: OnceLock<Mutex<PkgMemo>> = OnceLock::new();

fn pkg_param(path: &Path, size: u64, mtime: SystemTime) -> PkgParam {
    let memo = PKG_MEMO.get_or_init(|| Mutex::new(HashMap::new()));
    let mut memo = memo.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((old_size, old_mtime, result)) = memo.get(path) {
        if *old_size == size && *old_mtime == mtime {
            return result.clone();
        }
    }
    let st = crate::memo::stamp(size, mtime);
    if let Some(p) = crate::memo::get("param", path, st).and_then(|v| <[String; 3]>::try_from(crate::memo::strs(&v, 3)?).ok()) {
        let [tid, name, version] = p;
        memo.insert(path.to_path_buf(), (size, mtime, Ok((tid.clone(), name.clone(), version.clone()))));
        return Ok((tid, name, version));
    }
    let result = crate::cache::peek_pkg(path);
    // ponytail: only a good read goes to the disk memo; a bad package is read again once per start.
    if let Ok((tid, name, version)) = &result {
        crate::memo::put("param", path, st, serde_json::json!([tid, name, version]));
    }
    // Only deterministic results are memoized; a transient I/O error (USB waking up) retries next scan.
    let deterministic = match &result {
        Ok(_) => true,
        Err(e) => matches!(e.kind(), ErrorKind::InvalidData | ErrorKind::UnexpectedEof),
    };
    let result = result.map_err(|e| e.to_string());
    if deterministic {
        memo.insert(path.to_path_buf(), (size, mtime, result.clone()));
    } else {
        memo.remove(path);
    }
    result
}

static OWN_AMPR_MEMO: OnceLock<Mutex<HashMap<PathBuf, (u64, SystemTime, bool)>>> = OnceLock::new();

/// cache::pkg_own_ampr of an installed debug FPKG's app.pkg, memoized by size and mtime. Unreadable
/// (retail, not a debug FPKG): false, memoized; an I/O error: None, read again next time (logged).
pub fn own_ampr(pkg: &Path) -> Option<bool> {
    let m = fs::metadata(pkg).ok()?;
    let mtime = m.modified().ok()?;
    let memo = OWN_AMPR_MEMO.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some((size, t, r)) = memo.lock().unwrap_or_else(|e| e.into_inner()).get(pkg) {
        if *size == m.len() && *t == mtime {
            return Some(*r);
        }
    }
    let st = crate::memo::stamp(m.len(), mtime);
    if let Some(r) = crate::memo::get("ampr", pkg, st).and_then(|v| v.as_bool()) {
        memo.lock().unwrap_or_else(|e| e.into_inner()).insert(pkg.to_path_buf(), (m.len(), mtime, r));
        return Some(r);
    }
    // Parsed without the lock: own_ampr_known (each /api/state poll) never waits on it.
    let r = match crate::cache::pkg_own_ampr(pkg) {
        Ok(r) => r,
        Err(e) if matches!(e.kind(), ErrorKind::InvalidData | ErrorKind::UnexpectedEof) => false,
        Err(e) => {
            log!("{}: own ampr check: {e}", pkg.display());
            return None;
        }
    };
    crate::memo::put("ampr", pkg, st, r.into());
    if r {
        log!("{}: carries its own libSceAmpr.sprx in fakelib: always runs through ampr-emu-ng", pkg.display());
    }
    memo.lock().unwrap_or_else(|e| e.into_inner()).insert(pkg.to_path_buf(), (m.len(), mtime, r));
    Some(r)
}

/// The last own_ampr result for `pkg` (the scan's), without reading it: false when never checked.
pub fn own_ampr_known(pkg: &Path) -> bool {
    OWN_AMPR_MEMO.get().is_some_and(|m| m.lock().unwrap_or_else(|e| e.into_inner()).get(pkg).is_some_and(|e| e.2))
}

/// Bytes of a CNT header read to classify a package (SMP sm_pkg.c PKG_HEADER_SIZE).
const CNT_LEN: usize = 0xA0;
/// Content flags of a patch (SMP sm_pkg.c PKG_PATCH_FLAG_MASK).
const PKG_PATCH_FLAG_MASK: u32 = 0x4010_0000;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PkgKind {
    Base,
    Patch,
    Dlc,
}

/// A patch or DLC .pkg in a scan root: listed on the Install tab, never a game source.
#[derive(Clone, Debug)]
pub struct Package {
    pub path: PathBuf,
    pub kind: PkgKind,
    pub content_id: String,
    pub title_id: String,
    pub title_name: String,
    pub version: String,
    pub size: u64,
    pub drive: String,
    /// An official (retail) patch: the console installs it only over a retail base. Always false for base and DLC.
    pub retail: bool,
}

/// Classifies any `.pkg`, local or virtual (`net://`, `ntfs://`), read through netfs and memoized
/// as the scan's packages (a virtual one by its size and whole-second mtime). A PS5 base is a Package too.
pub fn package_at(path: &str) -> Option<Package> {
    let p = Path::new(path);
    let (size, mtime, drive) = if crate::netfs::is_virtual(path) {
        let e = crate::netfs::stat(path).ok().filter(|e| !e.dir)?;
        let mtime = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(e.mtime.max(0) as u64);
        (e.size, mtime, crate::netfs::storage_of(path)?.to_string())
    } else {
        let m = fs::metadata(p).ok().filter(|m| m.is_file())?;
        (m.len(), m.modified().ok()?, crate::storage::drive_of(p))
    };
    let (kind, content_id, title_id, title_name, version) = pkg_class(p, size, mtime)?;
    let retail = kind == PkgKind::Patch && pkg_retail(p, size, mtime).unwrap_or(false);
    Some(Package { path: p.to_path_buf(), kind, content_id, title_id, title_name, version, size, drive, retail })
}

/// `buf.len()` bytes at `off` of a local or virtual file (FileExt::read_exact_at's errors).
pub(crate) fn read_exact_at(f: &crate::netfs::Reader, mut buf: &mut [u8], mut off: u64) -> io::Result<()> {
    while !buf.is_empty() {
        match f.read_at(off, buf) {
            Ok(0) => return Err(Error::new(ErrorKind::UnexpectedEof, "failed to fill whole buffer")),
            Ok(n) => {
                buf = &mut std::mem::take(&mut buf)[n..];
                off += n as u64;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at.checked_add(4)?)?.try_into().ok()?))
}

fn le64(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(at..at.checked_add(8)?)?.try_into().ok()?))
}

/// Offset of the CNT header (SMP parse_package): `\x7FFIH` v3 -> LE u64 at 0x58; `\x7FLIH` v1 -> at 0x30 (delta patch);
/// `\x7FCNT` -> 0. None for other magic/version or an offset inside the outer header.
pub fn cnt_offset(outer: &[u8]) -> Option<(u64, bool)> {
    let version = || outer.get(6..8).map(|v| u16::from_le_bytes([v[0], v[1]]));
    let wrapped = |at| le64(outer, at).filter(|&base| base >= CNT_LEN as u64);
    match outer.get(..4)? {
        b"\x7FFIH" if version() == Some(3) => Some((wrapped(0x58)?, false)),
        b"\x7FLIH" if version() == Some(1) => Some((wrapped(0x30)?, true)),
        b"\x7FCNT" => Some((0, false)),
        _ => None,
    }
}

/// The fixed CNT entry id of a `sce_sys` file ps4mount reads by id (pkg.c, main.c k_user_meta and changeinfo).
fn cnt_id(name: &str) -> Option<u32> {
    if let Some(n) = name.strip_prefix("changeinfo/changeinfo_").and_then(|r| r.strip_suffix(".xml")) {
        return n.parse::<u32>().ok().filter(|n| *n <= 30).map(|n| 0x1261 + n);
    }
    Some(match name {
        "param.sfo" => 0x1000,
        "playgo-chunk.dat" => 0x1001,
        "pronunciation.xml" => 0x1004,
        "pic1.png" => 0x1006,
        "shareparam.json" => 0x100b,
        "icon0.png" => 0x1200,
        "pic0.png" => 0x1220,
        "snd0.at9" => 0x1240,
        "changeinfo/changeinfo.xml" => 0x1260,
        "icon0.dds" => 0x1280,
        "pic0.dds" => 0x12a0,
        _ => return None,
    })
}

/// `sce_sys/<name>` of a PS4 package, a clear entry of its CNT table found by the names table;
/// None when absent, protected or over 32 MiB.
pub fn cnt_file(path: &Path, name: &str) -> Option<Vec<u8>> {
    cnt_file_capped(path, name, 32 << 20)
}

/// `cnt_file` with the size cap as a parameter (`max` bytes).
pub fn cnt_file_capped(path: &Path, name: &str, max: u32) -> Option<Vec<u8>> {
    use std::os::unix::fs::FileExt;
    let f = fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let mut head = [0u8; CNT_LEN];
    f.read_exact_at(&mut head, 0).ok()?;
    if &head[..4] != b"\x7FCNT" {
        return None;
    }
    let (count, table) = (be32(&head, 0x10)?, be32(&head, 0x18)? as u64);
    if count == 0 || count > 1024 || table.checked_add(count as u64 * 0x20)? > len {
        return None;
    }
    let mut entries = vec![0u8; count as usize * 0x20];
    f.read_exact_at(&mut entries, table).ok()?;
    let read = |e: &[u8], max: u32| -> Option<Vec<u8>> {
        let (offset, length) = (be32(e, 0x10)? as u64, be32(e, 0x14)?);
        if length > max || offset.checked_add(length as u64)? > len {
            return None;
        }
        let mut data = vec![0u8; length as usize];
        f.read_exact_at(&mut data, offset).ok()?;
        Some(data)
    };
    // Known files by their fixed ids, as ps4mount reads them (a same-named decoy entry does not count).
    let id = cnt_id(name);
    let names = match id {
        Some(_) => Vec::new(),
        None => entries.chunks_exact(0x20).find(|e| be32(e, 0) == Some(0x200)).and_then(|e| read(e, 1 << 20))?,
    };
    let pick = |e: &&[u8]| match id {
        Some(id) => be32(e, 0) == Some(id),
        None => be32(e, 4).map(|o| o as usize).filter(|&o| o != 0)
            .and_then(|o| names.get(o..)?.split(|b| *b == 0).next()) == Some(name.as_bytes()),
    };
    // flags1 bit 31: an encrypted entry (licence, keys); icons and pictures are clear.
    entries.chunks_exact(0x20).find(pick).filter(|e| be32(e, 8).is_some_and(|fl| fl & 0x8000_0000 == 0))
        .and_then(|e| {
            let length = be32(e, 0x14)?;
            if length > max {
                log!("{}: sce_sys/{name}: {length} bytes is over the {max} byte cap; skipped", path.display());
                return None;
            }
            read(e, max)
        })
}

/// SMP sm_pkg_is_media_remaster: content type 0x26 with both remaster flags.
fn is_media_remaster(content_type: u32, flags: u32) -> bool {
    content_type == 0x26 && flags & 0x4040_0000 == 0x4040_0000
}

/// The title id in a content id (`UP0000-PPSA01234_00-...`: chars 7..16).
fn title_of(content_id: &str) -> Option<String> {
    content_id.get(7..16).filter(|t| valid_tid(t)).map(str::to_owned)
}

/// Package kind and content id from a CNT header (SMP parse_package): content type 0x1B/0x1C/0x21 -> Dlc; delta (LIH,
/// container type low byte 0x1E or high 0x41), category gp/gpd/ps5dp, or patch flags outside a media remaster -> Patch; else Base.
/// `category` is the param.sfo CATEGORY ("" unknown). None without a content id holding a game title id.
/// A base CATEGORY (gd, gde, gdc, gdp) disagreeing with a flags Patch gives Base (SMP skips it; here it goes the FPKG path).
/// ponytail: the rest of SMP's confidence check is not ported.
pub fn classify(cnt: &[u8], delta: bool, category: &str) -> Option<(PkgKind, String)> {
    if cnt.len() < CNT_LEN || &cnt[..4] != b"\x7FCNT" {
        return None;
    }
    let id = &cnt[0x40..0x40 + 36];
    let content_id = std::str::from_utf8(&id[..id.iter().position(|&b| b == 0).unwrap_or(36)]).ok()?;
    if !content_id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_') {
        return None;
    }
    title_of(content_id)?;
    let (content_type, flags, container) = (be32(cnt, 0x74)?, be32(cnt, 0x78)?, be32(cnt, 4)?);
    let delta = delta || container & 0xFF == 0x1E || container & 0xFF00_0000 == 0x4100_0000;
    let patch_category = ["gp", "gpd", "ps5dp"].iter().any(|c| category.eq_ignore_ascii_case(c));
    let kind = if matches!(content_type, 0x1B | 0x1C | 0x21) {
        PkgKind::Dlc
    } else if delta || patch_category || (!is_media_remaster(content_type, flags) && flags & PKG_PATCH_FLAG_MASK != 0
        && !["gd", "gde", "gdc", "gdp"].iter().any(|c| category.eq_ignore_ascii_case(c))) {
        PkgKind::Patch
    } else {
        PkgKind::Base
    };
    Some((kind, content_id.to_owned()))
}

/// A string value (format 0x0004 or 0x0204) of a param.sfo (SMP parse_sfo); None when absent.
pub(crate) fn sfo_string(data: &[u8], key: &str) -> Option<String> {
    let le32 = |at: usize| data.get(at..at + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize);
    if data.get(..4)? != b"\0PSF" {
        return None;
    }
    let (keys, values, count) = (le32(8)?, le32(12)?, le32(16)?);
    fn cstr(b: &[u8]) -> &[u8] {
        &b[..b.iter().position(|&c| c == 0).unwrap_or(b.len())]
    }
    for e in (0..count.min(data.len().saturating_sub(20) / 16)).map(|i| 20 + i * 16) {
        let key_rel = u16::from_le_bytes([data[e], data[e + 1]]) as usize;
        let format = u16::from_le_bytes([data[e + 2], data[e + 3]]);
        let (Some(length), Some(value_rel)) = (le32(e + 4), le32(e + 12)) else { continue };
        let Some(name) = data.get(keys.saturating_add(key_rel)..) else { continue };
        if cstr(name) != key.as_bytes() || !matches!(format, 0x0004 | 0x0204) {
            continue;
        }
        let value = data.get(values.saturating_add(value_rel)..).and_then(|v| v.get(..length));
        return value.map(|v| String::from_utf8_lossy(cstr(v)).into_owned());
    }
    None
}

/// (kind, content id, title id, name, version) of a classified package.
type PkgClass = (PkgKind, String, String, String, String);
type ClassMemo = HashMap<PathBuf, (u64, SystemTime, Option<PkgClass>)>;
static CLASS_MEMO: OnceLock<Mutex<ClassMemo>> = OnceLock::new();

/// A disk memo value of `pkg_class`: null is "no class"; None for any other shape (a cold read).
fn class_of(v: &serde_json::Value) -> Option<Option<PkgClass>> {
    if v.is_null() {
        return Some(None);
    }
    let [kind, cid, tid, name, version] = <[String; 5]>::try_from(crate::memo::strs(v, 5)?).ok()?;
    Some(Some((pkg_kind_of(&kind)?, cid, tid, name, version)))
}

/// `read_class`, memoized per (size, mtime) as `pkg_param`; an I/O error is not memoized and
/// gives None this pass (the FPKG path then reports it).
fn pkg_class(path: &Path, size: u64, mtime: SystemTime) -> Option<PkgClass> {
    let memo = CLASS_MEMO.get_or_init(|| Mutex::new(HashMap::new()));
    let mut memo = memo.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((old_size, old_mtime, class)) = memo.get(path) {
        if *old_size == size && *old_mtime == mtime {
            return class.clone();
        }
    }
    let st = crate::memo::stamp(size, mtime);
    if let Some(class) = crate::memo::get("class", path, st).and_then(|v| class_of(&v)) {
        memo.insert(path.to_path_buf(), (size, mtime, class.clone()));
        return class;
    }
    match read_class(path) {
        Ok(class) => {
            let v = class.as_ref().map(|c| serde_json::json!([pkg_kind_str(c.0), c.1, c.2, c.3, c.4]));
            crate::memo::put("class", path, st, v.unwrap_or_default());
            memo.insert(path.to_path_buf(), (size, mtime, class.clone()));
            class
        }
        Err(_) => {
            memo.remove(path);
            None
        }
    }
}

/// Whether a patch .pkg (or an installed app.pkg) is official (not fake-signed), memoized on disk by (size, mtime) as kind "retail". An I/O error
/// gives None (not memoized, read again next pass); a package too short or without a PS4 image is false.
pub fn pkg_retail(path: &Path, size: u64, mtime: SystemTime) -> Option<bool> {
    let st = crate::memo::stamp(size, mtime);
    if let Some(r) = crate::memo::get("retail", path, st).and_then(|v| v.as_bool()) {
        return Some(r);
    }
    match read_retail(path, size) {
        Ok(r) => {
            crate::memo::put("retail", path, st, r.into());
            Some(r)
        }
        Err(e) => {
            log!("{}: retail check: {e}", path.display());
            None
        }
    }
}

/// PS5 (`\x7FFIH`): a non-zero signed byte at offset 5 (installed::retail_header, pkg.rs: debug packages carry 0).
/// PS4 (`\x7FCNT`): retail when the outer PFS superblock's signature does not hold for the all-zero passcode
/// (ps5upload-fpkg ps4_pkg.rs `outer_keys`, ported in kraken_mount_pkg::ps4fake::zero_passcode_signed); reads 0x420 + 0x5A0 bytes.
fn read_retail(path: &Path, len: u64) -> io::Result<bool> {
    let f = crate::netfs::open(&path.to_string_lossy())?;
    let mut head = [0u8; 0x420];
    if len < head.len() as u64 {
        return Ok(false);
    }
    read_exact_at(&f, &mut head, 0)?;
    if crate::installed::retail_header(&head) {
        return Ok(true);
    }
    if &head[..4] != b"\x7FCNT" {
        return Ok(false);
    }
    let be64 = |at: usize| u64::from_be_bytes(head[at..at + 8].try_into().unwrap());
    let (flags, at, size) = (be64(0x408), be64(0x410), be64(0x418));
    // The image table, as ps4_pkg.rs image_place: no image (or a cut file) cannot be judged, so it is not flagged.
    if be32(&head, 0x400) == Some(0) || size < 0x10000 || at.checked_add(size).map_or(true, |end| end > len) {
        return Ok(false);
    }
    let id = &head[0x40..0x64];
    let Ok(cid) = std::str::from_utf8(&id[..id.iter().position(|&b| b == 0).unwrap_or(36)]) else { return Ok(false) };
    let mut sb = [0u8; 0x5A0];
    read_exact_at(&f, &mut sb, at)?;
    // No PFS superblock (ps4_pkg.rs PFS_MAGIC, le64 at 8): not a signature that fails, so not flagged.
    if u64::from_le_bytes(sb[8..16].try_into().unwrap()) != 20_130_315 {
        return Ok(false);
    }
    Ok(!kraken_mount_pkg::ps4fake::zero_passcode_signed(cid, flags, &sb))
}

/// A PS4 base package that can be fake-installed (ps4fake.rs, design section 2) as a game source, else None: it stays an
/// install-only package. The eligibility check is `ps4fake::eligible`'s, memoized there; the reason is logged once per
/// (path, size, mtime, reason).
fn ps4_pkg(path: &Path, size: u64, mtime: SystemTime, class: &PkgClass) -> Option<Source> {
    static LOGGED_WHY: OnceLock<Mutex<HashSet<(PathBuf, u64, SystemTime, String)>>> = OnceLock::new();
    if class.0 != PkgKind::Base || !ps4(&class.2) {
        return None;
    }
    // eligible's own memo keeps every verdict but an OS error, which is retried next pass.
    let verdict = crate::ps4fake::eligible(path, size).map(|i| (i.app_ver, i.title));
    // Not memoized: a real install or a patch can come and go.
    let why = verdict.clone().err().or_else(|| {
        if let Some(p) = crate::installed::copy_in(Path::new("/"), &class.2) {
            Some(format!("installed on the console ({})", p.display()))
        } else {
            let p = Path::new("/user/patch").join(&class.2);
            p.exists().then(|| format!("{} exists (a real update)", p.display()))
        }
    });
    if let Some(why) = why {
        let key = (path.to_path_buf(), size, mtime, why.clone());
        if LOGGED_WHY.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner()).insert(key) {
            log!("{}: {}: install only, not fake-installed: {why}", class.2, path.display());
        }
        return None;
    }
    let (app_ver, title) = verdict.ok()?;
    Some(Source {
        drive: crate::storage::drive_of(path), backport: None, image: None,
        path: path.to_path_buf(), kind: Kind::Ps4Pkg, title_id: class.2.clone(),
        title_name: if title.trim().is_empty() { class.3.clone() } else { title }, version: app_ver, size,
    })
}

/// Whether the memoized class of `path` (any size and mtime) is a patch or DLC.
fn memo_is_package(path: &Path) -> bool {
    let memo = CLASS_MEMO.get_or_init(|| Mutex::new(HashMap::new()));
    let memo = memo.lock().unwrap_or_else(|e| e.into_inner());
    memo.get(path).is_some_and(|(_, _, c)| c.as_ref().is_some_and(|c| c.0 != PkgKind::Base))
}

/// A package classified from its outer and CNT headers (SMP parse_package); None without an acceptable CNT header.
fn read_class(path: &Path) -> io::Result<Option<PkgClass>> {
    let f = crate::netfs::open(&path.to_string_lossy())?;
    let len = f.size();
    let mut head = [0u8; CNT_LEN];
    if len < CNT_LEN as u64 {
        return Ok(None);
    }
    read_exact_at(&f, &mut head, 0)?;
    let Some((base, delta)) = cnt_offset(&head) else { return Ok(None) };
    if base > len - CNT_LEN as u64 {
        return Ok(None);
    }
    if base != 0 {
        read_exact_at(&f, &mut head, base)?;
    }
    if &head[..4] != b"\x7FCNT" {
        return Ok(None);
    }
    let (category, param) = pkg_param_entries(&f, len, base, &head);
    let Some((kind, content_id)) = classify(&head, delta, &category) else { return Ok(None) };
    let title_id = title_of(&content_id).unwrap_or_default();
    // ponytail: an unreadable param shows the title id and no version.
    let (name, version) = param.unwrap_or_else(|| (title_id.clone(), String::new()));
    Ok(Some((kind, content_id, title_id, name, version)))
}

/// (param.sfo CATEGORY or "", (name, version)) from the CNT entry table at `base` (SMP read_pkg_sfo):
/// param.json first, else param.sfo TITLE and APP_VER.
fn pkg_param_entries(f: &crate::netfs::Reader, len: u64, base: u64, cnt: &[u8]) -> (String, Option<(String, String)>) {
    let (Some(count), Some(table)) = (be32(cnt, 0x10), be32(cnt, 0x18)) else { return (String::new(), None) };
    let room = len - base;
    if count == 0 || count > 1024 || table as u64 > room || count as u64 > (room - table as u64) / 0x20 {
        return (String::new(), None);
    }
    let mut entries = vec![0u8; count as usize * 0x20];
    if read_exact_at(f, &mut entries, base + table as u64).is_err() {
        return (String::new(), None);
    }
    let (mut category, mut sfo, mut json) = (String::new(), None, None);
    for e in entries.chunks_exact(0x20) {
        let (Some(id), Some(offset), Some(length)) = (be32(e, 0), be32(e, 0x10), be32(e, 0x14)) else { continue };
        if !matches!(id, 0x1000 | 0x2000) || length == 0 || length > 1 << 20 || offset as u64 > room
            || length as u64 > room - offset as u64 {
            continue;
        }
        let mut data = vec![0u8; length as usize];
        if read_exact_at(f, &mut data, base + offset as u64).is_err() {
            continue;
        }
        if id == 0x1000 {
            category = sfo_string(&data, "CATEGORY").unwrap_or_default();
            sfo = sfo_string(&data, "TITLE").map(|t| (t, sfo_string(&data, "APP_VER").unwrap_or_default()));
        } else {
            let end = data.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
            json = parse_param(&data[..end]).ok().map(|(_, name, version)| (name, version));
        }
    }
    (category, json.or(sfo))
}

/// SMP order (resolve_backport_path_for_title): the game's own scan root, the other roots,
/// then /data/homebrew (SMP's installed backports) even when custom scanpath lines replace it.
fn backport_for(owner: &Path, roots: &[String], tid: &str) -> Option<PathBuf> {
    let mut order: Vec<&Path> = vec![owner];
    for root in roots.iter().map(Path::new).chain([Path::new("/data/homebrew")]) {
        if !order.contains(&root) {
            order.push(root);
        }
    }
    for root in order {
        let dir = root.join("backports");
        let exact = dir.join(tid);
        if exact.is_dir() {
            return Some(exact);
        }
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        let mut matches: Vec<_> = entries.flatten().map(|e| e.path())
            .filter(|p| p.is_dir() && p.file_name().is_some_and(|n| n.to_string_lossy().starts_with(tid)))
            .collect();
        matches.sort();
        if let Some(path) = matches.into_iter().next() {
            return Some(path);
        }
    }
    None
}

/// Source path (.pkg or folder) -> TID of each cache dir, from the "source" of its `.done` stamp.
fn cached_sources() -> HashMap<PathBuf, String> {
    let Ok(rd) = fs::read_dir(crate::cache::CACHES) else { return HashMap::new() };
    rd.flatten()
        .filter_map(|e| {
            let tid = e.file_name().to_string_lossy().into_owned();
            let stamp: serde_json::Value = serde_json::from_slice(&fs::read(e.path().join(crate::cache::DONE)).ok()?).ok()?;
            Some((PathBuf::from(stamp["source"].as_str()?), tid))
        })
        .collect()
}

/// (title id, name, version) from the cache's sce_sys/param.json when built from `pkg` after its last change and the stamp
/// matches its size (a same-name replacement can keep an older mtime). ponytail: trusts the cache.
fn cached_param(cached: &HashMap<PathBuf, String>, pkg: &Path, size: u64, mtime: SystemTime) -> Option<(String, String, String)> {
    let dir = crate::cache::dir(cached.get(pkg)?);
    let done = dir.join(crate::cache::DONE);
    if fs::metadata(&done).and_then(|m| m.modified()).ok()? <= mtime {
        return None;
    }
    let stamp: serde_json::Value = serde_json::from_slice(&fs::read(&done).ok()?).ok()?;
    if stamp["size"].as_u64() != Some(size) {
        return None;
    }
    parse_param(&read_param(&dir).ok()?).ok()
}

fn scan_error(result: &mut ScanResult, path: PathBuf, error: impl std::fmt::Display) {
    let message = error.to_string();
    // Log only new or changed errors per path: a bad entry would otherwise log every scan.
    let logged = LOGGED.get_or_init(|| Mutex::new(HashMap::new()));
    let mut logged = logged.lock().unwrap_or_else(|e| e.into_inner());
    if logged.get(&path) != Some(&message) {
        log!("{}: {message}", path.display());
        logged.insert(path.clone(), message.clone());
    }
    result.errors.push((path, message));
}

/// Duplicate rule: lowest `rank` wins; on a tie the first source in scan order, the others go to `duplicates`.
/// A source still being copied (`source` None) claims its id too (an unstable loser claims nothing) and goes only to `unstable`.
/// A `nested` source never beats a holder: an old copy in a subfolder cannot take over a game running from a root.
fn claim<T>(seen: &mut HashMap<String, (u8, Option<usize>)>, games: &mut Vec<Option<T>>,
            duplicates: &mut Vec<T>, tid: &str, rank: u8, nested: bool, source: Option<T>) {
    claim_with(seen, games, duplicates, tid, rank, nested, source, |_, _| false)
}

/// `claim` where `better(new, holder)` breaks an equal-rank tie for the new source (never for a nested one).
#[allow(clippy::too_many_arguments)]
fn claim_with<T>(seen: &mut HashMap<String, (u8, Option<usize>)>, games: &mut Vec<Option<T>>,
                 duplicates: &mut Vec<T>, tid: &str, rank: u8, nested: bool, source: Option<T>,
                 better: impl Fn(&T, &T) -> bool) {
    match seen.get(tid) {
        Some(_) if nested => duplicates.extend(source),
        Some(&(held, slot)) if rank > held || (rank == held && !slot.zip(source.as_ref())
            .is_some_and(|(i, s)| games[i].as_ref().is_some_and(|h| better(s, h)))) => duplicates.extend(source),
        held => {
            if let Some(&(_, Some(i))) = held {
                duplicates.extend(games[i].take());
            }
            let slot = source.map(|s| {
                games.push(Some(s));
                games.len() - 1
            });
            seen.insert(tid.to_string(), (rank, slot));
        }
    }
}

/// A PS4 APP_VER `MM.mm` as (major, minor), numeric: "1.5" and "01.05" are equal; None when unparsable.
fn ps4_ver(v: &str) -> Option<(u32, u32)> {
    let (a, b) = v.trim().split_once('.')?;
    Some((a.parse().ok()?, b.parse().ok()?))
}

/// Tie rule of two fake-installable PS4 packages of one title: the higher version wins, an unparsable one loses
/// to a parsable one, equal keeps scan order.
fn ps4_newer(new: &str, held: &str) -> bool {
    match (ps4_ver(new), ps4_ver(held)) {
        (Some(n), Some(h)) => n > h,
        (Some(_), None) => true,
        _ => false,
    }
}

/// Claims before any root entry: the title being installed is reserved at rank 0 with no source (its FPKG becomes
/// a duplicate), then each installed game (installed::list, minus titles with a marker) at rank 0.
fn claim_installed<T>(seen: &mut HashMap<String, (u8, Option<usize>)>, games: &mut Vec<Option<T>>,
                      duplicates: &mut Vec<T>, installing: Option<&str>, installed: Vec<(String, T)>) {
    if let Some(tid) = installing {
        seen.insert(tid.to_string(), (0, None));
    }
    for (tid, source) in installed {
        claim(seen, games, duplicates, &tid, 0, false, Some(source));
    }
}

/// Last logged scan error per path.
static LOGGED: OnceLock<Mutex<HashMap<PathBuf, String>>> = OnceLock::new();

/// Sorted direct entries of `dir` without dot entries (macOS ._X.pkg AppleDouble files, as in
/// SMP); None when `dir` is gone.
fn list(dir: &Path, result: &mut ScanResult) -> Option<Vec<PathBuf>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return None,
        Err(e) => {
            scan_error(result, dir.to_path_buf(), e);
            return None;
        }
    };
    let mut paths = Vec::new();
    for entry in entries {
        match entry {
            Ok(entry) if entry.file_name().to_string_lossy().starts_with('.') => {}
            Ok(entry) => paths.push(entry.path()),
            Err(e) => scan_error(result, dir.to_path_buf(), e),
        }
    }
    paths.sort();
    Some(paths)
}

/// `backports` in any case: an exFAT drive finds `Backports` under that name too (backport_for).
fn is_backports(path: &Path) -> bool {
    path.file_name().is_some_and(|n| n.eq_ignore_ascii_case("backports"))
}

/// Candidate sources of one root: (its own entries sorted, the nested ones). Nested = entries of each subfolder that is not a
/// game folder, `backports`, a dot entry or a root, down to `depth` (SMP scan_depth: 1 = root's entries). A drive root walks one
/// level less: reading every top folder of a USB drive each pass costs too much. A path already in `listed` is left out.
/// An excluded folder is opened only for an `include` below it (include_below), never a candidate itself.
/// ponytail: the depth limit holds for an include too.
#[allow(clippy::too_many_arguments)]
fn candidates(root: &Path, roots: &[String], exclude: &[String], include: &[String], depth: u8, listed: &mut HashSet<PathBuf>, result: &mut ScanResult) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let (mut top, mut nested) = (Vec::new(), Vec::new());
    // Excluded paths are never opened: no listing, no scan error for an unreadable one.
    if excluded(root, exclude, include) && !include_below(root, include) {
        return (top, nested);
    }
    let drive_root = root.parent() == Some(Path::new("/mnt"));
    let depth = if drive_root { depth.saturating_sub(1).max(1) } else { depth };
    for path in list(root, result).unwrap_or_default() {
        if is_backports(&path) {
            continue;
        }
        let out = excluded(&path, exclude, include);
        if (out && !include_below(&path, include)) || (!out && !listed.insert(path.clone())) {
            continue;
        }
        if depth > 1 {
            descend(&path, 2, depth, roots, exclude, include, listed, &mut nested, result);
        }
        if !out {
            top.push(path);
        }
    }
    (top, nested)
}

/// Adds the entries of `dir` (`level` below the root) to `nested`, then its subfolders while `level < depth`.
/// Game folders, roots and files are not opened; an excluded entry only for an `include` below it.
#[allow(clippy::too_many_arguments)]
fn descend(dir: &Path, level: u8, depth: u8, roots: &[String], exclude: &[String], include: &[String], listed: &mut HashSet<PathBuf>, nested: &mut Vec<PathBuf>, result: &mut ScanResult) {
    // Our own caches (an FPKG cache's app0 looks like a game folder) and image mounts (sources already).
    if [crate::DATA_DIR, crate::image::MOUNT_BASE].iter().any(|p| dir.starts_with(p))
        || !dir.is_dir()
        || is_game_dir(dir)
        || roots.iter().any(|r| Path::new(r) == dir)
    {
        return;
    }
    for child in list(dir, result).unwrap_or_default() {
        if is_backports(&child) {
            continue;
        }
        let out = excluded(&child, exclude, include);
        if (out && !include_below(&child, include)) || (!out && !listed.insert(child.clone())) {
            continue;
        }
        if !out {
            nested.push(child.clone());
        }
        if level < depth {
            descend(&child, level + 1, depth, roots, exclude, include, listed, nested, result);
        }
    }
}

/// Whether the scan skips `path`: the most specific (most components) `exclude`/`include` entry decides, `exclude` on a tie
/// (quer3q, #135: Hide keeps working on an included path). Whole components: /data/homebrew/A does not cover /AB.
pub fn excluded(path: &Path, exclude: &[String], include: &[String]) -> bool {
    let depth = |list: &[String]| list.iter().filter(|e| path.starts_with(e)).map(|e| Path::new(e).components().count()).max();
    match (depth(exclude), depth(include)) {
        (Some(x), Some(i)) => x >= i,
        (x, None) => x.is_some(),
        (None, Some(_)) => false,
    }
}

/// Whether an `include` entry lies strictly under `path`: candidates then opens an excluded folder.
fn include_below(path: &Path, include: &[String]) -> bool {
    include.iter().any(|i| Path::new(i).starts_with(path) && Path::new(i) != path)
}

/// Finds the sources under `roots`: .pkg files, images and game folders directly in a root and up to `scan_depth` below
/// (see `candidates`). `excluded` sources are skipped before claiming a title id. Installed games claim first at rank 0;
/// `installing` is reserved with no source (`claim_installed`). Patch/DLC .pkg go to `packages`, never `games` or `errors`.
#[allow(clippy::too_many_arguments)]
pub fn scan(roots: &[String], exclude: &[String], include: &[String], backports: bool, stability_wait: u64, depth: u8, installing: Option<&str>, ng_installed: &dyn Fn(&str) -> bool) -> ScanResult {
    let mut result = ScanResult { games: Vec::new(), duplicates: Vec::new(), errors: Vec::new(), unstable: Vec::new(), packages: Vec::new(), timing: String::new() };
    // Milliseconds per phase: installed games, listing and stats, images, packages, folders.
    let (mut ms, mut at, mut slot) = ([0u128; 5], std::time::Instant::now(), 0usize);
    let mut lap = move |next: usize| {
        ms[slot] += at.elapsed().as_millis();
        (at, slot) = (std::time::Instant::now(), next);
        ms
    };
    // Title id -> (rank of the winner, its index in `games`; None while the winner is still being
    // copied or the title is being installed).
    let mut seen: HashMap<String, (u8, Option<usize>)> = HashMap::new();
    // A slot is emptied when a later source beats it.
    let mut games: Vec<Option<Source>> = Vec::new();
    // ponytail: an installed game's backport is looked up from the first scan root (backport_for
    // then tries the other roots and /data/homebrew).
    let owner = Path::new(roots.first().map_or("/data/homebrew", String::as_str));
    let installed = crate::installed::list().into_iter()
        .filter(|g| Some(g.title_id.as_str()) != installing)
        .map(|g| {
            // An internal debug FPKG install with ampr_installed, or whose package carries its own ampr (own_ampr), is a pkg source
            // (ng pkg mode, see installed_pkg); retail and extended-storage installs stay native.
            // An unreadable header keeps the last build's kind (no rebuild flip-flop).
            let app_pkg = g.path.join("app.pkg");
            let last_pkg = || crate::cache::stamp_kind(&g.title_id).as_deref() == Some(crate::cache::STAMP_PKG);
            let debug = g.path.starts_with("/user/app") && crate::installed::debug_of(&app_pkg).unwrap_or_else(last_pkg);
            // Read whatever ampr_installed says: the web's ng_forced and /api/ng refusal use its memo.
            let own = debug && own_ampr(&app_pkg).unwrap_or_else(last_pkg);
            let as_pkg = debug && (ng_installed(&g.title_id) || own);
            (g.title_id.clone(), Source {
                drive: crate::storage::drive_of(&g.path),
                backport: if backports { backport_for(owner, roots, &g.title_id) } else { None },
                kind: if as_pkg { Kind::Pkg } else { Kind::Installed }, size: g.size,
                path: if as_pkg { g.path.join("app.pkg") } else { g.path },
                title_id: g.title_id, title_name: g.title_name, version: g.version, image: None,
            })
        })
        .collect();
    claim_installed(&mut seen, &mut games, &mut result.duplicates, installing, installed);
    lap(1);
    let cached = cached_sources();
    // Every root's own entries first, in root order, then the nested ones: a nested copy never
    // beats a source found directly in a root (claim).
    let (mut listed, mut order, mut later) = (HashSet::new(), Vec::new(), Vec::new());
    for root in roots {
        let root = Path::new(root);
        let (top, nested) = candidates(root, roots, exclude, include, depth, &mut listed, &mut result);
        order.extend(top.into_iter().map(|p| (root, p, false)));
        later.extend(nested.into_iter().map(|p| (root, p, true)));
    }
    order.extend(later);
    for (root, mut path, nested) in order {
        lap(1);
        let metadata = match fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(e) => {
                scan_error(&mut result, path, e);
                continue;
            }
        };
        let is_pkg = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("pkg"));
        lap(if !metadata.is_file() { 4 } else if crate::image::is_image(&path) { 2 } else if is_pkg { 3 } else { 4 });
        let mut image = None;
        let (kind, size, param) = if metadata.is_file() && crate::image::is_image(&path) {
            // Before attaching: a half-copied image is not mounted (a Files job writing it counts: with stability_wait 0 the mtime check is off).
            // The title id is that of an earlier cache of a folder in its mount point, if any.
            let age = in_flight(std::slice::from_ref(&path), &path, stability_wait);
            if let Some(age) = age {
                let mp = crate::image::mount_point(&path);
                let tid = cached.iter().find(|(s, _)| s.starts_with(&mp)).map(|(_, t)| t.clone());
                if let Some(t) = &tid {
                    claim(&mut seen, &mut games, &mut result.duplicates, t, rank(Kind::Folder(Packing::Plain)), nested, None);
                }
                skip_unstable(&mut result, path, tid, age);
                continue;
            }
            // Read without attaching it (ps5-dump-forge's readers): an image without a game, or
            // with a bad param.json, is never mounted.
            let found = crate::image::probe(&path)
                .and_then(|p| parse_game(&p.param).map(|param| (p, param)));
            let (probe, param) = match found {
                Ok(found) => found,
                Err(e) => {
                    scan_error(&mut result, path, e);
                    continue;
                }
            };
            // A copy that already loses its title id is not attached: a duplicate image stays a file until it can win (claim's rule).
            let kind = Kind::Folder(if probe.zstd { Packing::Zstd } else if probe.lz4 { Packing::Lz4 } else { Packing::Plain });
            let (tid, title_name, version) = &param;
            if valid_tid(tid) && seen.get(tid).is_some_and(|&(held, _)| nested || rank(kind) >= held) {
                result.duplicates.push(Source {
                    drive: crate::storage::drive_of(&path),
                    backport: if backports { backport_for(root, roots, tid) } else { None },
                    path: crate::image::dir_of(&path, &probe), kind, title_id: tid.clone(),
                    title_name: title_name.clone(), version: version.clone(), size: metadata.len(), image: Some(path),
                });
                continue;
            }
            let dir = match crate::image::ensure(&path, &probe) {
                Ok(dir) => dir,
                Err(e) => {
                    scan_error(&mut result, path, e);
                    continue;
                }
            };
            let param: Result<_, String> = Ok(param);
            image = Some(std::mem::replace(&mut path, dir));
            (Kind::Folder(packing(&path)), metadata.len(), param)
        } else if metadata.is_file()
            && path.extension().is_some_and(|e| e.eq_ignore_ascii_case("pkg")) {
            // Before the pkg is opened: a half-copied header is not parsed. The title id is
            // the one of an earlier cache of this path, if any.
            let age = in_flight(std::slice::from_ref(&path), &path, stability_wait);
            if let Some(age) = age {
                // A path last classified as a patch or DLC reserves no title id (an older build
                // may have cached it as its base game).
                let tid = cached.get(&path).cloned().filter(|_| !memo_is_package(&path));
                if let Some(t) = &tid {
                    claim(&mut seen, &mut games, &mut result.duplicates, t, rank(Kind::Pkg), nested, None);
                }
                skip_unstable(&mut result, path, tid, age);
                continue;
            }
            let mtime = match metadata.modified() {
                Ok(mtime) => mtime,
                Err(e) => {
                    scan_error(&mut result, path, e);
                    continue;
                }
            };
            // Classified from headers first (memoized): a patch .pkg cached as a game by an older build is a package.
            // ponytail: its old cache and registration stay; auto-remove fires only when the source is gone.
            // A PS4 base package is a game source only when it can be fake-installed (ps4_pkg); it stays in `packages` too.
            if let Some(class) = pkg_class(&path, metadata.len(), mtime)
                .filter(|c| c.0 != PkgKind::Base || crate::image::ps4_magic(&path)) {
                let game = ps4_pkg(&path, metadata.len(), mtime, &class);
                let (kind, content_id, title_id, title_name, version) = class;
                let retail = kind == PkgKind::Patch && pkg_retail(&path, metadata.len(), mtime).unwrap_or(false);
                result.packages.push(Package {
                    drive: crate::storage::drive_of(&path), size: metadata.len(),
                    path, kind, content_id, title_id, title_name, version, retail,
                });
                if let Some(src) = game {
                    claim_with(&mut seen, &mut games, &mut result.duplicates, &src.title_id.clone(), rank(src.kind), nested, Some(src),
                        |n, h| n.kind == Kind::Ps4Pkg && h.kind == Kind::Ps4Pkg && ps4_newer(&n.version, &h.version));
                }
                continue;
            }
            let param = match cached_param(&cached, &path, metadata.len(), mtime) {
                Some(p) => Ok(p),
                None => pkg_param(&path, metadata.len(), mtime),
            };
            (Kind::Pkg, metadata.len(), param)
        } else if let Some(param) = (metadata.is_dir() && !is_backports(&path)).then(|| game_param(&path)).flatten() {
            // ponytail: only the folder itself, sce_sys/, its param.json and eboot.bin are checked, so
            // a big file deep inside can still be in flight; a full walk per pass costs too much on USB.
            let age = in_flight(&folder_probe(&path, &param), &path, stability_wait);
            if let Some(age) = age {
                // A param.json mid-copy does not parse: the title id of an earlier cache of this path.
                let tid = read_game(&path).ok().map(|(tid, _, _)| tid)
                    .or_else(|| cached.get(&path).cloned());
                if let Some(t) = &tid {
                    claim(&mut seen, &mut games, &mut result.duplicates, t, rank(Kind::Folder(packing(&path))), nested, None);
                }
                skip_unstable(&mut result, path, tid, age);
                continue;
            }
            (Kind::Folder(packing(&path)), 0, read_game(&path).map_err(|e| e.to_string()))
        } else {
            continue;
        };
        let (title_id, title_name, version) = match param {
            Ok(param) => param,
            Err(e) => {
                scan_error(&mut result, path, e);
                continue;
            }
        };
        if !valid_tid(&title_id) {
            scan_error(&mut result, path, format!("invalid title id {title_id:?}"));
            continue;
        }
        let source = Source {
            drive: crate::storage::drive_of(image.as_deref().unwrap_or(&path)),
            backport: if backports { backport_for(root, roots, &title_id) } else { None },
            path, kind, title_id, title_name, version, size, image,
        };
        let (tid, rank) = (source.title_id.clone(), rank(source.kind));
        claim(&mut seen, &mut games, &mut result.duplicates, &tid, rank, nested, Some(source));
    }
    result.games = games.into_iter().flatten().collect();
    result.games.sort_by(|a, b| a.title_name.cmp(&b.title_name));
    // A fixed error that comes back is logged again.
    if let Some(logged) = LOGGED.get() {
        let errors: HashSet<&PathBuf> = result.errors.iter().map(|(p, _)| p).collect();
        logged.lock().unwrap_or_else(|e| e.into_inner()).retain(|p, _| errors.contains(p));
    }
    // A source copied again later is logged again.
    if let Some(logged) = UNSTABLE.get() {
        let unstable: HashSet<&PathBuf> = result.unstable.iter().map(|(p, _)| p).collect();
        logged.lock().unwrap_or_else(|e| e.into_inner()).retain(|p| unstable.contains(p));
    }
    crate::memo::save();
    let ms = lap(0);
    result.timing = format!("installed {}, list {}, images {}, packages {}, folders {}", ms[0], ms[1], ms[2], ms[3], ms[4]);
    result
}

fn packing(dir: &Path) -> Packing {
    if dir.join("ampr_zstd.index").is_file() {
        Packing::Zstd
    } else if dir.join("ampr_assets.index").is_file() {
        Packing::Lz4
    } else {
        Packing::Plain
    }
}

/// The source at `path` read as the scan reads it (pkg header memoized), no backport; None when
/// it is not a readable game (a patch or DLC package included). For excluded paths, which the scan skips.
pub fn read_source(path: &Path) -> Option<Source> {
    let m = fs::metadata(path).ok()?;
    let image = m.is_file() && crate::image::is_image(path);
    let (kind, size, (title_id, title_name, version)) =
        if m.is_file() && path.extension().is_some_and(|e| e.eq_ignore_ascii_case("pkg")) {
            let mtime = m.modified().ok()?;
            // A patch or DLC package is not a game; a PS4 base is one only when it can be fake-installed.
            if let Some(class) = pkg_class(path, m.len(), mtime).filter(|c| c.0 != PkgKind::Base || crate::image::ps4_magic(path)) {
                return ps4_pkg(path, m.len(), mtime, &class);
            }
            (Kind::Pkg, m.len(), pkg_param(path, m.len(), mtime).ok()?)
        } else if m.is_dir() && path.join("eboot.bin").is_file() {
            // ponytail: param.json is read again on every call (a few KiB; the scan does it per pass too).
            (Kind::Folder(packing(path)), 0, read_game(path).ok()?)
        } else if image {
            // Read without attaching it: `path` stays the image file (no mount folder here).
            (Kind::Folder(Packing::Plain), m.len(), parse_game(&crate::image::probe(path).ok()?.param).ok()?)
        } else {
            return None;
        };
    Some(Source {
        path: path.to_path_buf(), kind, title_id, title_name, version, size,
        drive: crate::storage::drive_of(path), backport: None,
        image: image.then(|| path.to_path_buf()),
    })
}

/// A whole file of at most `max` bytes: a corrupt, huge file must not abort the payload (panic=abort).
pub fn read_capped(path: &Path, max: u64) -> io::Result<Vec<u8>> {
    use std::io::Read;
    let mut b = Vec::new();
    fs::File::open(path)?.take(max + 1).read_to_end(&mut b)?;
    if b.len() as u64 > max {
        return Err(Error::new(ErrorKind::InvalidData, format!("{}: over {max} bytes", path.display())));
    }
    Ok(b)
}

/// A folder's sce_sys/param.json (at most 1 MiB), any letter case.
pub fn read_param(dir: &Path) -> io::Result<Vec<u8>> {
    read_capped(&ci_path(dir, "sce_sys/param.json"), 1 << 20)
}

/// `dir/rel` with each part matched exactly, else in any ASCII case (SMP resolve_sce_sys_file; a dump copied by a tool
/// that changed the case still reads on UFS). The exact path costs one stat; only a miss reads the dirs.
pub fn ci_path(dir: &Path, rel: &str) -> PathBuf {
    let exact = dir.join(rel);
    if exact.exists() {
        return exact;
    }
    let mut p = dir.to_path_buf();
    for part in rel.split('/') {
        let next = p.join(part);
        p = if next.exists() {
            next
        } else {
            let Some(e) = fs::read_dir(&p).into_iter().flatten().flatten()
                .find(|e| e.file_name().to_str().is_some_and(|n| n.eq_ignore_ascii_case(part))) else { return exact };
            e.path()
        };
    }
    p
}

/// A game folder's `sce_sys/param.json`, else `param.sfo` (any case), None when `dir` is no game folder: it needs
/// `eboot.bin` (exact name, as SMP directory_has_game_executable) and one of them.
fn game_param(dir: &Path) -> Option<PathBuf> {
    dir.join("eboot.bin").is_file().then_some(())?;
    ["sce_sys/param.json", "sce_sys/param.sfo"].iter().map(|r| ci_path(dir, r)).find(|p| p.is_file())
}

/// (title id, name, version) of a game folder: its param.json when that gives a valid id (a PS4 package's
/// extra param.json has none), else its param.sfo, else the param.json error.
pub fn read_game(dir: &Path) -> io::Result<(String, String, String)> {
    let json = read_param(dir);
    if let Some(p) = json.as_ref().ok().and_then(|b| parse_param(b).ok()) {
        return Ok(p);
    }
    match read_capped(&ci_path(dir, "sce_sys/param.sfo"), 1 << 20) {
        Ok(b) => parse_sfo(&b),
        Err(_) => json.and_then(|b| parse_param(&b)),
    }
}

pub fn is_game_dir(dir: &Path) -> bool {
    game_param(dir).is_some()
}

pub fn parse_param(json: &[u8]) -> io::Result<(String, String, String)> {
    let v: serde_json::Value = serde_json::from_slice(json)
        .map_err(|e| Error::new(ErrorKind::InvalidData, format!("param.json: {e}")))?;
    let tid = v["titleId"].as_str().or_else(|| v["title_id"].as_str()).unwrap_or_default();
    if !valid_tid(tid) {
        return Err(Error::new(ErrorKind::InvalidData, format!("param.json: bad titleId {tid:?}")));
    }
    let lp = &v["localizedParameters"];
    // ponytail: the console language at parse time; an unbuilt pkg's memoized name keeps the
    // language of its first read until the pkg changes or the payload restarts.
    let name = local_title(lp, crate::i18n::title_tag())
        .or_else(|| lp["defaultLanguage"].as_str().and_then(|lang| lp[lang]["titleName"].as_str()))
        .filter(|name| !name.is_empty())
        .or_else(|| lp["en-US"]["titleName"].as_str().filter(|name| !name.is_empty()))
        .or_else(|| lp.as_object().and_then(|langs| langs.values()
            .filter_map(|lang| lang["titleName"].as_str()).find(|name| !name.is_empty())))
        .unwrap_or(tid);
    Ok((tid.to_owned(), name.to_owned(), v["contentVersion"].as_str().unwrap_or_default().to_owned()))
}
/// The `localizedParameters` title for tag `want`: that tag (any case), else same language other region
/// (es-419 -> es-ES, en-GB -> en-US), as Dump Forge's gameTitle; blank names do not count.
fn local_title<'a>(lp: &'a serde_json::Value, want: &str) -> Option<&'a str> {
    let langs = lp.as_object()?;
    let base = |t: &str| t.split('-').next().unwrap_or("").to_ascii_lowercase();
    let name = |v: &'a serde_json::Value| v["titleName"].as_str().filter(|n| !n.trim().is_empty());
    let titles = || langs.iter().filter(|(k, _)| *k != "defaultLanguage");
    titles().find(|(k, _)| k.eq_ignore_ascii_case(want)).and_then(|(_, v)| name(v))
        .or_else(|| titles().filter(|(k, _)| base(k) == base(want)).find_map(|(_, v)| name(v)))
}

/// Game title ids only: NPXS ids are system apps (SMP is_supported_game_title_id).
pub fn valid_tid(t: &str) -> bool {
    let b = t.as_bytes();
    b.len() == 9 && b[..4].iter().all(u8::is_ascii_uppercase) && b[4..].iter().all(u8::is_ascii_digit)
        && !t.starts_with("NPXS")
}

/// A PS4 game: no ampr-emu-ng, emulators, fakelib overlay, backport or snd0info for it.
/// shortcut: by the CUSA prefix; PS4 homebrew with another prefix is treated as a PS5 title.
pub fn ps4(t: &str) -> bool {
    t.starts_with("CUSA")
}

/// (title id, name, version) of a param.sfo: TITLE_ID, TITLE (the id when blank), APP_VER.
pub fn parse_sfo(data: &[u8]) -> io::Result<(String, String, String)> {
    let tid = sfo_string(data, "TITLE_ID").unwrap_or_default();
    if !valid_tid(&tid) {
        return Err(Error::new(ErrorKind::InvalidData, format!("param.sfo: bad TITLE_ID {tid:?}")));
    }
    let name = sfo_string(data, "TITLE").filter(|n| !n.trim().is_empty()).unwrap_or_else(|| tid.clone());
    Ok((tid, name, sfo_string(data, "APP_VER").unwrap_or_default()))
}

/// `parse_sfo` for a param.sfo (`\0PSF`), else `parse_param`.
pub fn parse_game(data: &[u8]) -> io::Result<(String, String, String)> {
    if data.starts_with(b"\0PSF") { parse_sfo(data) } else { parse_param(data) }
}

/// A homebrew title id (SMP 1.7beta6): a valid one that is not a PS4 (CUSA) or PS5 (PPSA) game.
pub fn homebrew(t: &str) -> bool {
    valid_tid(t) && !t.starts_with("CUSA") && !t.starts_with("PPSA")
}
