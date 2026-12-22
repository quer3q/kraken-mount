//! PS4 fake install, the ps4mount way (port of ps4mount main.c place_files/hold_*/mount_*; Copyright (C) 2026
//! gasb07, GPL-3.0-or-later). A fake-signed PS4 base `.pkg` gets the files a real install leaves behind, an
//! `app.pkg` symlink in a hold dir under /system_data, a nullfs of that dir over /user/app/<TID>, and
//! InstallAll; the system mounts the PFS at launch. Kraken never mounts a PS4 PFS or LVD itself.

use crate::register::Mnt;
use crate::scan::Source;
use kraken_mount_pkg::ps4fake as build;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

/// The hold dirs: `<HOLD>/<TID>` holds `app.pkg` (a symlink) and the install files.
pub const HOLD: &str = "/system_data/krakenmount/app";
const APP: &str = "/user/app";
/// Container entries copied to /user/appmeta/<TID> (ps4mount k_user_meta, ids 0x1200.. by their names).
const META: [&str; 8] = ["icon0.png", "pic0.png", "pic1.png", "snd0.at9", "icon0.dds", "pic0.dds", "pronunciation.xml", "shareparam.json"];

/// A package that passed the eligibility checks (design section 2).
#[derive(Clone)]
pub struct Info {
    pub pkg: build::Pkg,
    pub app_ver: String,
    pub title: String,
}

/// What `place_in` needs of the package.
struct Parts {
    info: Info,
    sfo: Vec<u8>,
    license: [u8; build::RIF_SLOT],
    playgo: Vec<u8>,
    nptitle: Option<Vec<u8>>,
    npbind: Option<Vec<u8>>,
}

fn bad(m: impl Into<String>) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, m.into())
}

fn err(m: String) -> io::Error {
    io::Error::new(ErrorKind::Other, m)
}

/// Checks 2-4 and the entries. Clear entries (param.sfo, playgo-chunk.dat) are the container's own bytes
/// (`scan::cnt_file`); the protected ones (license.dat, nptitle.dat, npbind.dat) come decrypted from the
/// ps5upload-fpkg reader, which only opens a fake-signed package (zero passcode). Userland reads only.
/// ponytail: `cnt_file` gives None for an I/O error too, so a read hiccup there is kept as "no param.sfo"
/// until the file changes or Kraken Mount restarts (only Ok verdicts go to scan_memo.json).
fn read(path: &Path, len: u64) -> io::Result<Parts> {
    use std::os::unix::fs::FileExt;
    let mut head = vec![0u8; 0x1000];
    fs::File::open(path)?.read_exact_at(&mut head, 0)?;
    let pkg = build::Pkg::parse(&head).ok_or_else(|| bad("its header has no well-formed content id and sizes"))?;
    if pkg.pkg_size() != len {
        return Err(bad(format!("a cut copy: the header says {} bytes, the file has {len}", pkg.pkg_size())));
    }
    if !crate::scan::ps4(pkg.title_id()) {
        return Err(bad(format!("{} is not a CUSA title", pkg.title_id())));
    }
    let sfo = crate::scan::cnt_file(path, "param.sfo").ok_or_else(|| bad("no param.sfo"))?;
    let category = crate::scan::sfo_string(&sfo, "CATEGORY").unwrap_or_default();
    if !category.starts_with("gd") {
        return Err(bad(format!("param.sfo CATEGORY {category} is not a game")));
    }
    let app_ver = build::sfo_check(&sfo, &pkg).map_err(bad)?;
    let title = crate::scan::parse_sfo(&sfo)?.1;
    let playgo = crate::scan::cnt_file(path, "playgo-chunk.dat").ok_or_else(|| bad("no playgo-chunk.dat"))?;
    if build::app_xml(&playgo).is_none() || build::pfs_pbm(&pkg, &playgo, None).is_none() {
        return Err(bad("playgo-chunk.dat unusable"));
    }
    let io_of = |e| match e {
        ps5upload_fpkg::Error::Io(io) => io,
        e => bad(e.to_string()),
    };
    let (mut tree, _) = crate::image::open(path, crate::image::Fs::Ps4Pkg).map_err(io_of)?;
    let mut entry = |name: &str| -> io::Result<Option<Vec<u8>>> {
        let p = format!("sce_sys/{name}");
        match tree.files().iter().find(|f| f.path == p).map(|f| f.size) {
            Some(size) if size <= 1 << 20 => tree.read(&p).map(Some).map_err(io_of),
            _ => Ok(None),
        }
    };
    let license = entry("license.dat")?.and_then(|l| l.try_into().ok())
        .ok_or_else(|| bad("no license.dat of 0x400 bytes"))?;
    let (nptitle, npbind) = (entry("nptitle.dat")?, entry("npbind.dat")?);
    Ok(Parts { info: Info { pkg, app_ver, title }, sfo, license, playgo, nptitle, npbind })
}

type Memo = HashMap<PathBuf, (u64, SystemTime, Result<Info, String>)>;
static MEMO: Mutex<Option<Memo>> = Mutex::new(None);

/// The disk memo of an eligible package: `[head hex, app_ver, title]` (the head rebuilds the `Pkg`).
/// A head that does not read back now (the file changed): null, which no read accepts.
fn to_memo(pkg: &Path, i: &Info) -> serde_json::Value {
    use std::os::unix::fs::FileExt;
    let mut head = vec![0u8; 0x1000];
    match fs::File::open(pkg).and_then(|f| f.read_exact_at(&mut head, 0)) {
        Ok(()) => serde_json::json!([crate::memo::hex(&head), i.app_ver, i.title]),
        Err(_) => serde_json::Value::Null,
    }
}

fn from_memo(v: &serde_json::Value, len: u64) -> Option<Info> {
    let [head, app_ver, title] = <[String; 3]>::try_from(crate::memo::strs(v, 3)?).ok()?;
    let pkg = build::Pkg::parse(&crate::memo::unhex(&head)?).filter(|p| p.pkg_size() == len)?;
    Some(Info { pkg, app_ver, title })
}

/// Why the console installer must not get this PS4 package (ps4mount: such a param.sfo powered a console off).
/// An unreadable package is refused too: the check cannot pass without its param.sfo.
pub fn install_refusal(path: &str) -> Option<String> {
    let mut head = vec![0u8; 0x1000];
    let read = crate::netfs::open(path).and_then(|f| crate::scan::read_exact_at(&f, &mut head, 0));
    if let Err(e) = read {
        return Some(format!("the package can't be read: {e}"));
    }
    if !head.starts_with(b"\x7FCNT") {
        return None;
    }
    let why = match build::Pkg::parse(&head) {
        None => "its header has no well-formed content id and sizes".into(),
        Some(pkg) => match crate::scan::cnt_file(Path::new(path), "param.sfo") {
            None => "no param.sfo".into(),
            Some(sfo) => match build::sfo_check(&sfo, &pkg) {
                Ok(_) => return None,
                Err(e) if e.starts_with("param.sfo") => e,
                Err(e) => format!("param.sfo: {e}"),
            },
        },
    };
    Some(format!("{why}; installing it can power the console off"))
}

/// Design section 2, checks 2-4; Err: why it stays an install-only package. Memoized by (path, size,
/// mtime) like `scan::pkg_class`; an OS error is not kept (retried next pass).
pub fn eligible(pkg: &Path, len: u64) -> Result<Info, String> {
    let mtime = fs::metadata(pkg).and_then(|m| m.modified()).map_err(|e| e.to_string())?;
    if let Some((size, at, r)) = MEMO.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).get(pkg) {
        if *size == len && *at == mtime {
            return r.clone();
        }
    }
    let st = crate::memo::stamp(len, mtime);
    if let Some(r) = crate::memo::get("ps4fake", pkg, st).and_then(|v| from_memo(&v, len)).map(Ok) {
        MEMO.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).insert(pkg.to_path_buf(), (len, mtime, r.clone()));
        return r;
    }
    let r = read(pkg, len);
    let os_error = r.as_ref().err().is_some_and(|e| e.raw_os_error().is_some());
    let r = r.map(|p| p.info).map_err(|e| e.to_string());
    if !os_error {
        // Only Ok goes to disk: an Err may be a read hiccup (cnt_file), retried at the next start.
        if let Ok(i) = &r {
            crate::memo::put("ps4fake", pkg, st, to_memo(pkg, i));
        }
        MEMO.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).insert(pkg.to_path_buf(), (len, mtime, r.clone()));
    }
    r
}

/// The package path as the system sees it: /data is this payload's alias of /user/data, which ShellCore does not
/// have (the toast icon uses /user/data for the same reason). With a /data url the first console launch failed:
/// PlayGo saw an empty content_uri (0x80b2150f); this mapping is the fix under test.
fn system_path(p: &Path) -> PathBuf {
    p.strip_prefix("/data").map_or_else(|_| p.to_path_buf(), |rest| Path::new("/user/data").join(rest))
}

/// The content_uri prefixes the system's launch check accepts for a PS4 package (SceShellCore 12.00 compares the
/// prefix): /mnt/usb, /mnt/disc/, /user/, /host and /mnt/ext0/ps5. A package path outside them -- the M.2 drive is
/// /mnt/ext1 -- fails at launch with an empty content_uri (0x80b2150f).
fn accepted_content_uri(p: &str) -> bool {
    ["/mnt/usb", "/mnt/disc/", "/user/", "/host", "/mnt/ext0/ps5"].iter().any(|pre| p.starts_with(pre))
}

/// 0777 as ps4mount (the umask applies). Written as `<path>.new` and renamed over `path` (every caller's dir exists,
/// so it stays on one file system): a failed write never leaves a half file under the final name.
fn put(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".new");
    crate::sys::write_atomic(path, &tmp, bytes, Some(0o777), false).map_err(|e| io::Error::new(e.kind(), format!("write {}: {e}", path.display())))
}

fn mkdirs(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new().recursive(true).mode(0o777).create(dir)
        .map_err(|e| io::Error::new(e.kind(), format!("mkdir {}: {e}", dir.display())))
}

/// Writes the install files and the hold dir (design section 3). Errors name the title and the file.
pub fn place(src: &Source) -> io::Result<()> {
    let (tid, (_, dst)) = (&src.title_id, paths(&src.title_id)?);
    // Someone else's row (a real install on an unplugged drive, another tool): never written over.
    // Unreadable app.db: refused, not read as "not there" (it could be someone else's row).
    if crate::register::app_db_has(tid).map_err(|e| io::Error::new(e.kind(), format!("{tid}: {e}")))? && !owned(tid) {
        return Err(err(format!("{tid}: in app.db but not Kraken Mount's; not fake-installed")));
    }
    // Its files are not rewritten while the system still holds the package.
    pfs_free(tid, &dst)?;
    place_in(Path::new("/"), &src.path, &src.title_id).map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", src.title_id)))
}

/// `place` under `root` (a fake tree in the host check). Order as ps4mount place_files: appmeta, priv
/// appmeta, license, then everything built in memory before the hold dir, pfs.pbm and pdb are written.
fn place_in(root: &Path, pkg_path: &Path, tid: &str) -> io::Result<()> {
    let at = |abs: &str| root.join(abs.trim_start_matches('/'));
    let target = system_path(pkg_path);
    let target_str = target.to_str().ok_or_else(|| bad("the package path is not UTF-8"))?;
    // app.json and the PlayGo database carry the content_uri. When the package's own path is not an accepted
    // prefix (accepted_content_uri: the M.2 drive), they name the mount point /user/app/<TID>/app.pkg instead:
    // the nullfs of the hold dir puts the app.pkg link there, where a real install's package sits. The link keeps
    // the real path, so the PFS is still mounted from the drive.
    let mounted_pkg = format!("{APP}/{tid}/app.pkg");
    let url: &str = if accepted_content_uri(target_str) { target_str } else { &mounted_pkg };
    let Parts { info: Info { pkg, app_ver, .. }, sfo, license, playgo, nptitle, npbind } = read(pkg_path, fs::metadata(pkg_path)?.len())?;
    if pkg.title_id() != tid {
        return Err(bad(format!("the package is {}", pkg.title_id())));
    }
    // The system's files of a real install are never written over.
    if let Some(p) = crate::installed::copy_in(root, tid) {
        return Err(err(format!("installed on the console ({}); not fake-installed", p.display())));
    }
    // A file there is a real package (an install through our nullfs): never replaced, so nothing below is written.
    let link = at(&format!("{HOLD}/{tid}/app.pkg"));
    if fs::symlink_metadata(&link).is_ok_and(|m| !m.file_type().is_symlink()) {
        return Err(err(format!("{} is a file, not Kraken Mount's link; left alone", link.display())));
    }
    let cid = pkg.content_id();

    let meta = at(&format!("/user/appmeta/{tid}"));
    mkdirs(&meta)?;
    // changeinfo.xml and changeinfo_00..30.xml: entries 0x1260..0x127f.
    let changes = std::iter::once("changeinfo/changeinfo.xml".to_string()).chain((0..=30).map(|n| format!("changeinfo/changeinfo_{n:02}.xml")));
    for name in META.iter().map(|n| n.to_string()).chain(changes) {
        // 8 MiB per entry (not cnt_file's 32): a crafted package cannot make ~40 entries write 1.3 GiB of appmeta.
        if let Some(bytes) = crate::scan::cnt_file_capped(pkg_path, &name, 8 << 20) {
            if name.starts_with("changeinfo/") {
                mkdirs(&meta.join("changeinfo"))?;
            }
            put(&meta.join(&name), &bytes)?;
        }
    }
    let private = at(&format!("/system_data/priv/appmeta/{tid}"));
    mkdirs(&private)?;
    put(&private.join("param.sfo"), &sfo)?;
    for (name, bytes) in [("nptitle.dat", &nptitle), ("npbind.dat", &npbind)] {
        if let Some(bytes) = bytes {
            put(&private.join(name), bytes)?;
        }
    }

    // One rif/idx pair per content id prefix: the slots of its add-ons are kept (ps4mount place_license).
    let licenses = at("/user/license");
    mkdirs(&licenses)?;
    let (rif_path, idx_path) = (licenses.join(format!("fake{}.rif", &cid[..19])), licenses.join(format!("fake{}.idx", &cid[..19])));
    // Only a missing file starts the pair over: a read error would drop the add-ons' slots.
    let old_file = |p: &Path| match fs::read(p) {
        Ok(b) => Ok(Some(b)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io::Error::new(e.kind(), format!("read {}: {e}", p.display()))),
    };
    let old = old_file(&rif_path)?.zip(old_file(&idx_path)?);
    let (rif, idx) = build::license(old.as_ref().map(|(r, x)| (&r[..], &x[..])), &pkg, &license);
    put(&rif_path, &rif)?;
    put(&idx_path, &idx)?;

    let json = build::app_json(&pkg, url);
    let pbm = build::app_pbm(&pkg, &app_ver, build::PBM_APP);
    let (Some(xml), Some(pfs_pbm)) = (build::app_xml(&playgo), build::pfs_pbm(&pkg, &playgo, None)) else {
        return Err(bad("playgo-chunk.dat unusable"));
    };
    let pdb = build::pdb(&pkg, &app_ver, url, &json, &playgo, None);

    let hold = at(&format!("{HOLD}/{tid}"));
    mkdirs(&hold)?;
    let new_link = hold.join("app.pkg.new");
    match fs::remove_file(&new_link) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(io::Error::new(e.kind(), format!("remove {}: {e}", new_link.display()))),
        _ => {}
    }
    // Renamed over the old link, so the hold dir never lacks the link that makes it ours.
    std::os::unix::fs::symlink(&target, &new_link).map_err(|e| io::Error::new(e.kind(), format!("symlink {}: {e}", new_link.display())))?;
    fs::rename(&new_link, &link).map_err(|e| io::Error::new(e.kind(), format!("rename {}: {e}", link.display())))?;
    for (name, bytes) in [("app.json", &json), ("app.pbm", &pbm), ("app.pbm.backup", &pbm), ("app.xml", &xml)] {
        put(&hold.join(name), bytes)?;
    }
    let playgo_dir = at(&format!("/system_data/playgo/{tid}"));
    mkdirs(&playgo_dir)?;
    put(&playgo_dir.join("pfs.pbm"), &pfs_pbm)?;
    put(&playgo_dir.join("pfs.pbm.backup"), &pfs_pbm)?;
    let pdb_dir = at(&format!("/user/playgo/app/{cid}/00"));
    mkdirs(&pdb_dir)?;
    put(&pdb_dir.join("d0.pdb"), &pdb)?;
    put(&pdb_dir.join("d1.pdb"), &pdb)?;
    // The mount point.
    mkdirs(&at(&format!("{APP}/{tid}")))
}

/// (hold dir, mount point) of a title; the id goes into paths, so it must be one.
fn paths(tid: &str) -> io::Result<(String, String)> {
    if !crate::scan::valid_tid(tid) {
        return Err(err(format!("{tid:?} is not a title id")));
    }
    Ok((format!("{HOLD}/{tid}"), format!("{APP}/{tid}")))
}

/// Ours: a nullfs whose source is exactly the title's hold dir. Nothing else at /user/app is ever unmounted.
fn ours(m: &Mnt, hold: &str) -> bool {
    m.fstype == "nullfs" && m.from == hold
}

/// The top mount exactly at `dst`; None when nothing is mounted there or `dst` is absent.
fn top(dst: &str) -> io::Result<Option<Mnt>> {
    match crate::register::mount_source(dst) {
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)) => Ok(None),
        r => r,
    }
}

/// Our nullfs of `<HOLD>/<TID>` over /user/app/<TID> (flags 0: the system writes there); a no-op when it is
/// already on top. A foreign top or an installed copy is left alone and is an error. ps4mount unmounts
/// foreign and dead layers here (MNT_FORCE for dead ones): not ported.
pub fn mount(tid: &str) -> io::Result<()> {
    let (hold, dst) = paths(tid)?;
    let _stack = crate::register::lock_stacks();
    if crate::shutdown::stopping() {
        return Err(err(format!("{tid}: Kraken Mount is stopping or in rest mode; {dst} not mounted")));
    }
    if !fs::symlink_metadata(format!("{hold}/app.pkg")).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(err(format!("{tid}: {hold}/app.pkg is not a link; {dst} not mounted")));
    }
    match top(&dst).map_err(|e| err(format!("{tid}: {dst}: {e}")))? {
        Some(m) if ours(&m, &hold) => Ok(()),
        Some(m) => Err(err(format!("{tid}: {dst}: top is a {} of {}, not Kraken Mount's; left alone", m.fstype, m.from))),
        None => {
            if let Some(p) = crate::installed::copy_in(Path::new("/"), tid) {
                return Err(err(format!("{tid}: installed on the console ({}); {dst} not mounted", p.display())));
            }
            mkdirs(Path::new(&dst))?;
            crate::sys::nmount(&[("fstype", "nullfs"), ("from", &hold), ("fspath", &dst)], 0)
                .map_err(|e| io::Error::new(e.kind(), format!("{tid}: nullfs {hold} -> {dst}: {e}")))
        }
    }
}

/// Err while the system holds the package's PFS: ps4mount pfs_mounts, /mnt/sandbox/pfsmnt/<TID>-app0 stays a while after exit.
fn pfs_free(tid: &str, dst: &str) -> io::Result<()> {
    let tag = format!("/pfsmnt/{tid}-");
    let table = crate::register::mount_table().map_err(|e| err(format!("{tid}: {dst}: mount table: {e}; left as is")))?;
    match table.iter().find(|(on, _)| on.contains(&tag)) {
        Some((on, _)) => Err(err(format!("{tid}: {dst}: the system still holds {on}; left as is"))),
        None => Ok(()),
    }
}

/// `unmount` under `lock_stacks`. Ok when nothing is mounted at /user/app/<TID>; a foreign top is an error.
fn unmount_locked(tid: &str, running: bool) -> io::Result<()> {
    let (hold, dst) = paths(tid)?;
    // Checked first, also with nothing mounted: remove() must not uninstall a title the system still uses.
    if running {
        return Err(err(format!("{tid}: {dst}: the game is running; left as is")));
    }
    pfs_free(tid, &dst)?;
    match top(&dst).map_err(|e| err(format!("{tid}: {dst}: {e}")))? {
        None => return Ok(()),
        Some(m) if !ours(&m, &hold) => {
            return Err(err(format!("{tid}: {dst}: top is a {} of {}, not Kraken Mount's; left alone", m.fstype, m.from)))
        }
        Some(_) => {}
    }
    // Never MNT_FORCE: EBUSY = in use, retried on the next pass.
    crate::sys::unmount(&dst, 0).map_err(|e| io::Error::new(e.kind(), format!("{tid}: unmount {dst}: {e}")))
}

/// Unmounts our nullfs at /user/app/<TID> (never forced); refused while the title runs or the system
/// still holds its PFS.
pub fn unmount(tid: &str, running: &HashSet<String>) -> io::Result<()> {
    let _stack = crate::register::lock_stacks();
    unmount_locked(tid, running.contains(tid))
}

/// Our nullfs is the top layer at /user/app/<TID>.
pub fn mounted(tid: &str) -> bool {
    paths(tid).is_ok_and(|(hold, dst)| top(&dst).ok().flatten().is_some_and(|m| ours(&m, &hold)))
}

/// The package a fake install of ours reads (its hold link, the system's path); None when the title has none.
pub fn package(tid: &str) -> Option<PathBuf> {
    let (hold, _) = paths(tid).ok()?;
    fs::read_link(format!("{hold}/app.pkg")).ok()
}

/// The title's content id: of the package its hold link points at (`eligible`, memoized). None when that package
/// cannot be read (drive gone): never guessed from another package of the same title.
fn content_id(tid: &str) -> Option<String> {
    // The link holds the system's path (/user/data/..); the memo is keyed by the scan's (/data/..).
    let t = fs::read_link(format!("{HOLD}/{tid}/app.pkg")).ok()?;
    let t = t.strip_prefix("/user/data").map_or(t.clone(), |rest| Path::new("/data").join(rest));
    let info = eligible(&t, fs::metadata(&t).ok()?.len()).ok()?;
    (info.pkg.title_id() == tid).then(|| info.pkg.content_id().to_string())
}

/// Kraken Mount made this fake install: its hold dir holds the app.pkg link.
pub fn owned(tid: &str) -> bool {
    paths(tid).is_ok_and(|(hold, _)| fs::symlink_metadata(format!("{hold}/app.pkg")).is_ok_and(|m| m.file_type().is_symlink()))
}

/// Bytes the fake install takes on the internal drive: the files `place` writes (the .pkg itself stays on its drive).
pub fn footprint(tid: &str) -> u64 {
    let Ok((hold, _)) = paths(tid) else { return 0 };
    let mut dirs = vec![hold, format!("/system_data/playgo/{tid}"), format!("/user/appmeta/{tid}"), format!("/system_data/priv/appmeta/{tid}")];
    let cid = content_id(tid);
    dirs.extend(cid.iter().map(|c| format!("/user/playgo/app/{c}")));
    let lic = cid.iter().flat_map(|c| ["rif", "idx"].map(|x| format!("/user/license/fake{}.{x}", &c[..19])));
    dirs.iter().map(|d| crate::cache::du(Path::new(d))).sum::<u64>() + lic.filter_map(|f| fs::metadata(f).ok()).map(|m| m.len()).sum::<u64>()
}

/// In app.db, the hold link exists and its d0.pdb exists (ps4mount title_state).
pub fn registered(tid: &str) -> bool {
    crate::register::in_app_db(tid) && fs::symlink_metadata(format!("{HOLD}/{tid}/app.pkg")).is_ok()
        && content_id(tid).is_some_and(|cid| Path::new(&format!("/user/playgo/app/{cid}/00/d0.pdb")).exists())
}

/// Unmount, uninstall from app.db, delete the hold dir; the .pkg is never touched. A mount that stays
/// (busy, foreign) cancels it: the system's uninstall must not run while the folder is reachable (ps4mount).
/// License, appmeta and playgo files are left to the system's uninstall.
pub fn remove(tid: &str, running: &HashSet<String>) -> io::Result<()> {
    let (hold, dst) = paths(tid)?;
    // A real install of the title (its app.pkg is a file, not our link): never uninstalled from here.
    if let Some(p) = crate::installed::copy_in(Path::new("/"), tid) {
        return Err(err(format!("{tid}: installed on the console ({}); not removed", p.display())));
    }
    // A file there is a real package written through our nullfs: remove_dir_all would delete it.
    let pkg = format!("{hold}/app.pkg");
    if fs::symlink_metadata(&pkg).is_ok_and(|m| !m.file_type().is_symlink()) {
        return Err(err(format!("{tid}: {pkg} is a file, not Kraken Mount's link; not removed")));
    }
    {
        let _stack = crate::register::lock_stacks();
        unmount_locked(tid, running.contains(tid))?;
        if let Some(m) = top(&dst).map_err(|e| err(format!("{tid}: {dst}: {e}")))? {
            return Err(err(format!("{tid}: {dst}: still a {} of {} mounted; not removed", m.fstype, m.from)));
        }
    }
    // Only a registration of ours is uninstalled: without our hold link it belongs to someone else.
    // An unreadable app.db stops here, before the hold dir (the proof it is ours) is deleted.
    let in_db = crate::register::app_db_has(tid).map_err(|e| io::Error::new(e.kind(), format!("{tid}: {e}; not removed")))?;
    if owned(tid) && in_db {
        crate::register::uninstall(tid).map_err(|e| io::Error::new(e.kind(), format!("{tid}: {e}")))?;
    }
    match fs::remove_dir_all(&hold) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(io::Error::new(e.kind(), format!("{tid}: remove {hold}: {e}"))),
        _ => Ok(()),
    }
}

/// Shutdown and Stop: unmounts every one of ours; rest mode: those whose hold link target `only` takes.
/// (released, left). Running titles are left.
pub fn release_all(running: &[String], only: impl Fn(&Path) -> bool) -> (usize, usize) {
    let table = match crate::register::mount_table() {
        Ok(t) => t,
        Err(e) => {
            log!("PS4 fake installs: mount table: {e}; none released");
            // Counted as left: eject refuses and rest mode retries.
            return (0, 1);
        }
    };
    // The top layer of each /user/app/<TID>: the table is oldest first.
    let tops: BTreeMap<String, Mnt> = table.into_iter()
        .filter_map(|(on, m)| Some((on.strip_prefix(APP)?.strip_prefix('/')?.to_string(), m))).collect();
    let (mut released, mut left) = (0, 0);
    for (tid, m) in tops {
        if !paths(&tid).is_ok_and(|(hold, _)| ours(&m, &hold)) {
            continue;
        }
        // No link (or an unreadable one): an empty path, which rest mode's filter keeps mounted.
        if !only(&fs::read_link(format!("{HOLD}/{tid}/app.pkg")).unwrap_or_default()) {
            continue;
        }
        let _stack = crate::register::lock_stacks();
        match unmount_locked(&tid, running.contains(&tid)) {
            Ok(()) => released += 1,
            Err(e) => {
                log!("{e}");
                left += 1;
            }
        }
    }
    (released, left)
}
