//! The Files tab: a port of ps5-dump-forge's file manager (core listing.rs, delete.rs). Browse, make
//! a folder, and copy / move / unpack / delete as one job at a time with progress and cancel.
//! Every change goes through `check` / `target`, the port of delete.rs's refusals (DESIGN.md "Files").
use crate::image::{self, Fs};
use serde_json::{json, Value};
use std::fs::{self, File};
use std::io::{self, Error, ErrorKind, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;

/// (HTTP code, message) of a refusal.
pub type Fail = (u16, String);

/// At most this many entries in one listing (ps5-dump-forge's LIST_MAX).
pub const LIST_MAX: usize = 10_000;
/// Copy buffer and unpack read size.
const CHUNK: usize = 4 << 20;
/// A folder holding ShadowMount+ images is searched this far (delete.rs FIND_MAX).
const FIND_MAX: usize = 200_000;

fn refuse(m: impl Into<String>) -> Fail {
    (409, m.into())
}

/// The errno of `e`, Sony's 0x8002xxxx form folded to the low 16 bits (dump-forge durable.rs).
fn errno(e: &Error) -> Option<i32> {
    e.raw_os_error().map(|c| if c as u32 >> 16 == 0x8002 { c & 0xffff } else { c })
}

/// `e` with the path it happened at (same kind), for the log and the job's error.
fn at(p: &Path) -> impl Fn(Error) -> Error + '_ {
    move |e| Error::new(e.kind(), format!("{}: {e}", p.display()))
}

/// `e` as a refusal: 500 with `what` and the error.
fn fail(e: &Error, what: impl std::fmt::Display) -> Fail {
    (500, format!("{what}: {e}"))
}

/// Like [`fail`], but 404 when the path is not there.
fn lookup_fail(e: &Error, what: impl std::fmt::Display) -> Fail {
    (if e.kind() == ErrorKind::NotFound { 404 } else { 500 }, format!("{what}: {e}"))
}

/// A ps5upload_fpkg error as io::Error (its own io error kept).
fn fpkg_io(e: ps5upload_fpkg::Error) -> Error {
    match e {
        ps5upload_fpkg::Error::Io(io) => io,
        other => Error::new(ErrorKind::InvalidData, other.to_string()),
    }
}

// ---- path rules (pure; tested in a scratch file) ----

/// The drives files can be changed on: the internal /data, USB and extended storage.
fn roots() -> Vec<PathBuf> {
    crate::storage::mount_points().into_iter().map(PathBuf::from).collect()
}

fn root_of(p: &Path) -> Option<PathBuf> {
    roots().into_iter().find(|r| p.starts_with(r))
}

/// Why `p` must not be touched, else None. `change`: deleted or moved (a path at, inside or above
/// `protected` is refused); otherwise it is written to (only at or inside `protected` is refused).
/// `protected`: Kraken Mount's mounts and games, built by web.rs.
fn rule(p: &Path, change: bool, protected: &[PathBuf]) -> Option<String> {
    if !p.is_absolute() || p.components().any(|c| !matches!(c, Component::RootDir | Component::Normal(_))) {
        return Some(format!("{}: not a plain absolute path", p.display()));
    }
    let Some(root) = root_of(p) else {
        return Some(format!("{} is outside the drives (/data, /mnt/usbN, /mnt/extN)", p.display()));
    };
    let rel = p.strip_prefix(&root).unwrap_or(p);
    if rel.as_os_str().is_empty() {
        return Some(format!("{} is the root of a drive", p.display()));
    }
    if !crate::storage::is_mounted(&root.to_string_lossy()) {
        return Some(format!("{}: no drive is mounted at {}", p.display(), root.display()));
    }
    // The console's own tree on extended storage (installed games, patches, saves).
    if root.to_string_lossy().starts_with("/mnt/ext") && rel.starts_with("user") {
        return Some(format!("{} belongs to the console (installed games), which is read only", p.display()));
    }
    protected.iter().find(|k| p.starts_with(k) || (change && k.starts_with(p))).map(|k| {
        format!("{} is, or holds, {}, which Kraken Mount has mounted or serves (use the game's own Delete)", p.display(), k.display())
    })
}

/// The stem ShadowMount+ names the mount of `name` by (delete.rs smp_stem), when it mounts it.
fn smp_stem(name: &str) -> Option<&str> {
    let (stem, ext) = name.rsplit_once('.')?;
    ["exfat", "ffpkg", "ffpfs", "ffpfsc"].iter().any(|e| e.eq_ignore_ascii_case(ext)).then_some(stem)
}

/// A rename's new name: one plain component.
fn plain_name(n: &str) -> bool {
    !n.is_empty() && n != "." && n != ".." && !n.contains(['/', '\\', '\0'])
}

/// A relative path inside an image that stays inside the folder it is unpacked to.
fn safe_rel(rel: &str) -> bool {
    !rel.is_empty() && rel.split('/').all(|c| !c.is_empty() && c != "." && c != ".." && !c.contains('\0'))
}

// ---- checks that read the file system ----

/// SMP's mounts, `<stem>_<8 hex>` folders that are mount points (delete.rs smp_mounts). Fails closed.
fn smp_mounted() -> Result<Vec<String>, String> {
    let mut found = Vec::new();
    for dir in ["/mnt/shadowmnt", "/mnt/shadowmnt/pfsc"] {
        let rd = match fs::read_dir(dir) {
            Ok(rd) => rd,
            Err(e) if errno(&e) == Some(libc::ENOENT) => continue,
            Err(e) => return Err(format!("{dir}: {e}")),
        };
        let dev = fs::metadata(dir).map_err(|e| format!("{dir}: {e}"))?.dev();
        for e in rd {
            let e = e.map_err(|e| format!("{dir}: {e}"))?;
            let name = e.file_name().to_string_lossy().into_owned();
            let Some((stem, hex)) = name.rsplit_once('_') else { continue };
            if hex.len() != 8 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                continue;
            }
            match fs::symlink_metadata(e.path()) {
                Ok(m) if m.is_dir() && m.dev() != dev => found.push(stem.to_string()),
                Ok(_) => {}
                Err(e) if errno(&e) == Some(libc::ENOENT) => {}
                Err(e) => return Err(format!("{dir}/{name}: {e}")),
            }
        }
    }
    Ok(found)
}

/// Refuses an image ShadowMount+ has mounted, or a folder holding one (delete.rs smp_refusal).
fn smp_refusal(real: &Path, dir: bool, verb: &str) -> Option<String> {
    let stems = match smp_mounted() {
        Ok(s) if s.is_empty() => return None,
        Ok(s) => s,
        Err(e) => return Some(format!("can't tell what ShadowMount+ has mounted ({e}); nothing changed")),
    };
    let held = |name: &str| smp_stem(name).is_some_and(|s| stems.iter().any(|m| m == s));
    let why = |image: &Path| Some(format!("ShadowMount+ has {} mounted: stop the game and turn ShadowMount+ off, then {verb} it", image.display()));
    if !dir {
        return real.file_name().and_then(|n| n.to_str()).filter(|n| held(n)).and_then(|_| why(real));
    }
    let (mut todo, mut seen) = (vec![real.to_path_buf()], 0usize);
    while let Some(d) = todo.pop() {
        let rd = match fs::read_dir(&d) {
            Ok(rd) => rd,
            Err(e) => return Some(format!("can't tell whether {} holds an image ShadowMount+ has mounted ({}: {e})", real.display(), d.display())),
        };
        for e in rd {
            seen += 1;
            if seen > FIND_MAX {
                return Some(format!("{} holds more than {FIND_MAX} entries to look through for ShadowMount+ images", real.display()));
            }
            // Fails closed: an entry that can't be read may be a mounted image.
            let (e, t) = match e.and_then(|e| e.file_type().map(|t| (e, t))) {
                Ok(x) => x,
                Err(err) => return Some(format!("can't tell whether {} holds an image ShadowMount+ has mounted ({}: {err})", real.display(), d.display())),
            };
            if t.is_dir() {
                todo.push(e.path());
            } else if t.is_file() && e.file_name().to_str().is_some_and(held) {
                return why(&e.path());
            }
        }
    }
    None
}

/// The first folder under `dir` (links not followed) on another volume (delete.rs mount_inside).
fn mount_inside(dir: &Path, dev: u64) -> io::Result<Option<PathBuf>> {
    for e in fs::read_dir(dir)? {
        let e = e?;
        // DirEntry::metadata is lstat on Unix: a link is never followed here.
        let m = e.metadata()?;
        if !m.is_dir() {
            continue;
        }
        if m.dev() != dev {
            return Ok(Some(e.path()));
        }
        if let Some(m) = mount_inside(&e.path(), dev)? {
            return Ok(Some(m));
        }
    }
    Ok(None)
}

/// `path` as a file or folder that exists, no link: its real path and whether it is a folder. With
/// `change` it is also no drive or volume root, holds no mount, and is none of ShadowMount+'s.
fn check(path: &str, change: bool, verb: &str, protected: &[PathBuf]) -> Result<(PathBuf, bool), Fail> {
    let p = PathBuf::from(path);
    if let Some(m) = rule(&p, change, protected) {
        return Err(refuse(m));
    }
    let meta = fs::symlink_metadata(&p).map_err(|e| lookup_fail(&e, path))?;
    if meta.file_type().is_symlink() {
        return Err(refuse(format!("{path} is a link; pick what it points at instead")));
    }
    if !meta.is_file() && !meta.is_dir() {
        return Err(refuse(format!("{path} is not a file or folder")));
    }
    let real = p.canonicalize().map_err(|e| fail(&e, path))?;
    if let Some(m) = rule(&real, change, protected) {
        return Err(refuse(m));
    }
    let dir = meta.is_dir();
    if change {
        let parent = real.parent().ok_or_else(|| refuse(format!("{path} is the root of a volume")))?;
        let pdev = fs::metadata(parent).map_err(|e| fail(&e, parent.display()))?.dev();
        if pdev != meta.dev() {
            return Err(refuse(format!("{path} is the root of a drive or volume")));
        }
        if dir {
            match mount_inside(&real, meta.dev()) {
                Ok(None) => {}
                Ok(Some(m)) => return Err(refuse(format!("{path} holds {}, where another volume is mounted", m.display()))),
                Err(e) => return Err(fail(&e, format!("reading {path}"))),
            }
        }
        if let Some(m) = smp_refusal(&real, dir, verb) {
            return Err(refuse(m));
        }
    }
    Ok((real, dir))
}

/// Where a new file or folder goes: `to` must not exist ([`place`]).
fn target(to: &str, protected: &[PathBuf]) -> Result<(PathBuf, PathBuf), Fail> {
    let (parent, t) = place(to, protected)?;
    if fs::symlink_metadata(&t).is_ok() {
        return Err(refuse(format!("{to} already exists; nothing is replaced")));
    }
    Ok((parent, t))
}

/// Where a file or folder goes: a name in a folder that exists, on a drive that is not Kraken
/// Mount's. Returns the real parent and the target.
fn place(to: &str, protected: &[PathBuf]) -> Result<(PathBuf, PathBuf), Fail> {
    let p = PathBuf::from(to);
    if let Some(m) = rule(&p, false, protected) {
        return Err(refuse(m));
    }
    let name = match p.components().next_back() {
        Some(Component::Normal(n)) if !n.as_encoded_bytes().contains(&b'\\') => n.to_os_string(),
        _ => return Err(refuse(format!("{to}: not a file or folder name"))),
    };
    let up = p.parent().unwrap_or(Path::new("/"));
    let parent = up.canonicalize().map_err(|e| lookup_fail(&e, up.display()))?;
    if !parent.is_dir() {
        return Err(refuse(format!("{} is not a folder", parent.display())));
    }
    let t = parent.join(name);
    if let Some(m) = rule(&t, false, protected) {
        return Err(refuse(m));
    }
    Ok((parent, t))
}

// ---- replace and merge (dump-forge delete.rs plan_merge; tested in a scratch file) ----

struct Step {
    from: PathBuf,
    to: PathBuf,
    /// `to` exists: a file replaced.
    over: bool,
}

#[derive(Default)]
struct Merge {
    steps: Vec<Step>,
    /// Source folders a move empties, deepest first: removed after.
    emptied: Vec<PathBuf>,
}

fn meta(p: &Path) -> Result<fs::Metadata, Fail> {
    fs::symlink_metadata(p).map_err(|e| fail(&e, format!("reading {}", p.display())))
}

/// Only a file over a file and a folder into a folder, never a link or special file.
fn clash(from: &Path, f: &fs::FileType, to: &Path, t: &fs::FileType) -> Option<String> {
    let (a, b) = (from.display(), to.display());
    Some(if t.is_symlink() {
        format!("{b} is a link: nothing is put in its place")
    } else if !t.is_file() && !t.is_dir() {
        format!("{b} is not a file or folder: nothing is put in its place")
    } else if !f.is_file() && !f.is_dir() {
        format!("{a} is not a file or folder: it doesn't replace {b}")
    } else if f.is_file() && t.is_dir() {
        format!("{b} is a folder: a file is not put in its place")
    } else if f.is_dir() && t.is_file() {
        format!("{b} is a file: a folder is not put in its place")
    } else {
        return None;
    })
}

/// A replaced file is deleted in effect: refused as a delete is.
fn replace_refusal(p: &Path, protected: &[PathBuf]) -> Result<(), Fail> {
    check(&p.to_string_lossy(), true, "replace", protected).map(|_| ())
}

/// Plans `from` onto the existing `to`: a file over a file, a folder merged. Every refusal comes
/// before anything changes; `dev`: the drive `to` must be on.
fn merge_plan(from: &Path, to: &Path, dev: u64, protected: &[PathBuf]) -> Result<Merge, Fail> {
    let (f, t) = (meta(from)?, meta(to)?);
    if (f.dev(), f.ino()) == (t.dev(), t.ino()) {
        return Err(refuse(format!("{} is {} itself; nothing to replace", to.display(), from.display())));
    }
    if let Some(m) = clash(from, &f.file_type(), to, &t.file_type()) {
        return Err(refuse(m));
    }
    let mut merge = Merge::default();
    if f.is_file() {
        replace_refusal(to, protected)?;
        merge.steps.push(Step { from: from.into(), to: to.into(), over: true });
        return Ok(merge);
    }
    if from.starts_with(to) {
        return Err(refuse(format!("{} holds {}; it can't be merged into it", to.display(), from.display())));
    }
    merge_dirs(from, to, dev, protected, &mut merge)?;
    Ok(merge)
}

/// [`merge_plan`] for folders, recursing into folders both hold; links moved, never followed.
fn merge_dirs(from: &Path, to: &Path, dev: u64, protected: &[PathBuf], merge: &mut Merge) -> Result<(), Fail> {
    // A folder merged into takes new files: on the same drive, never Kraken Mount's.
    if meta(to)?.dev() != dev {
        return Err(refuse(format!("{} is another drive or volume; nothing is merged into it", to.display())));
    }
    if let Some(m) = rule(to, false, protected) {
        return Err(refuse(m));
    }
    let mut entries = Vec::new();
    let rd = |e: Error| fail(&e, format!("reading {}", from.display()));
    for e in fs::read_dir(from).map_err(rd)? {
        let e = e.map_err(rd)?;
        let kind = e.file_type().map_err(rd)?;
        entries.push((e.file_name(), kind));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, kind) in entries {
        let (s, t) = (from.join(&name), to.join(&name));
        let tm = match fs::symlink_metadata(&t) {
            Ok(m) => m,
            Err(e) if errno(&e) == Some(libc::ENOENT) => {
                merge.steps.push(Step { from: s, to: t, over: false });
                continue;
            }
            Err(e) => return Err(fail(&e, format!("reading {}", t.display()))),
        };
        if let Some(m) = clash(&s, &kind, &t, &tm.file_type()) {
            return Err(refuse(m));
        }
        if kind.is_dir() {
            merge_dirs(&s, &t, dev, protected, merge)?;
            continue;
        }
        let sm = meta(&s)?;
        if (sm.dev(), sm.ino()) == (tm.dev(), tm.ino()) {
            return Err(refuse(format!("{} is {} itself; nothing to replace", t.display(), s.display())));
        }
        replace_refusal(&t, protected)?;
        merge.steps.push(Step { from: s, to: t, over: true });
    }
    merge.emptied.push(from.into());
    Ok(())
}

/// Whether `to` is `from` under a name differing only in case (a case-insensitive drive finds one
/// at the other; a hard link listed under its own name is not that).
fn recased(from: &Path, to: &Path) -> bool {
    let (Some(a), Some(b)) = (from.file_name(), to.file_name()) else { return false };
    let same = |m: &fs::Metadata, n: &fs::Metadata| (m.dev(), m.ino()) == (n.dev(), n.ino());
    from.parent() == to.parent()
        && a != b
        && a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
        && fs::symlink_metadata(from).is_ok_and(|m| fs::symlink_metadata(to).is_ok_and(|n| same(&m, &n)))
        && fs::read_dir(to.parent().unwrap_or(Path::new("/"))).is_ok_and(|mut rd| rd.all(|e| e.is_ok_and(|e| e.file_name() != b)))
}

// ---- listing and mkdir ----

/// The Files tab's listing: `path` empty = the drives, else a folder at or inside one (a port of
/// listing::list_dir: folders first, then by name; names that are not UTF-8 left out). `mounted`: at a
/// `protected` path, or an image ShadowMount+ has mounted (listing.rs smp_marked; links never marked).
pub fn list(path: &str, protected: &[PathBuf]) -> Result<Value, Fail> {
    if path.is_empty() {
        let entries: Vec<Value> = crate::storage::drives().iter().map(|d| json!({
            "name": d.label, "path": d.mount, "dir": true, "size": null, "mtime": null, "link": false,
            "image": false, "mounted": false, "total": d.total, "free": d.free,
        })).collect();
        return Ok(json!({"path": null, "parent": null, "entries": entries, "truncated": false, "free": null, "total": null}));
    }
    let dir = PathBuf::from(path);
    if !dir.is_absolute() || dir.components().any(|c| !matches!(c, Component::RootDir | Component::Normal(_))) {
        return Err((400, "path: expected a plain absolute path".into()));
    }
    let real = dir.canonicalize().map_err(|e| lookup_fail(&e, path))?;
    let Some(root) = root_of(&real) else { return Err((403, format!("{path} is outside the drives"))) };
    if !crate::storage::is_mounted(&root.to_string_lossy()) {
        return Err((404, format!("{path}: no drive is mounted at {}", root.display())));
    }
    let rd = fs::read_dir(&real).map_err(|e| fail(&e, path))?;
    let (mut entries, mut truncated) = (Vec::new(), false);
    for e in rd.flatten() {
        let Ok(name) = e.file_name().into_string() else { continue };
        if entries.len() == LIST_MAX {
            truncated = true;
            break;
        }
        let full = dir.join(&name);
        let link = e.file_type().is_ok_and(|t| t.is_symlink());
        // A link shows what it points at; a dangling one, itself.
        let Ok(m) = fs::metadata(&full).or_else(|_| e.metadata()) else { continue };
        entries.push((name, full, m, link));
    }
    entries.sort_by(|a, b| b.2.is_dir().cmp(&a.2.is_dir()).then_with(|| a.0.cmp(&b.0)));
    // Mounts that can't be read mark every image (fails closed).
    let smp = smp_mounted();
    if let Err(e) = &smp {
        log!("files: list {path}: {e}; every image shown as mounted");
    }
    let smp_held = |name: &str| smp_stem(name).is_some_and(|s| smp.as_ref().map_or(true, |m| m.iter().any(|x| x == s)));
    let entries: Vec<Value> = entries.into_iter().map(|(name, full, m, link)| json!({
        "name": name, "path": full.to_string_lossy(), "dir": m.is_dir(), "size": (!m.is_dir()).then_some(m.len()),
        "mtime": m.mtime(), "link": link, "image": !m.is_dir() && (image::is_image(&full)
            || full.extension().is_some_and(|e| e.eq_ignore_ascii_case("pkg")) && image::ps4_magic(&full)),
        "mounted": protected.iter().any(|k| *k == full || *k == real.join(&name)) || (!link && !m.is_dir() && smp_held(&name)),
    })).collect();
    // ponytail: "" (the drives) above a drive, else the folder above as typed.
    let parent = if real == root { String::new() } else { dir.parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default() };
    let (free, total) = crate::storage::space(&real).unzip();
    Ok(json!({"path": path, "parent": parent, "entries": entries, "truncated": truncated, "free": free, "total": total}))
}

/// The path and, when it resolves, where it leads (a symlink can point onto a drive): what eject_guard checks.
fn eject_paths(p: &str) -> Vec<PathBuf> {
    let p = Path::new(p);
    let real = p.canonicalize().ok().or_else(|| Some(p.parent()?.canonicalize().ok()?.join(p.file_name()?)));
    std::iter::once(p.to_path_buf()).chain(real).collect()
}

/// 409 while an eject releases the drive under one of `paths`.
fn eject_guard(paths: &[PathBuf]) -> Result<(), Fail> {
    if paths.iter().any(|p| crate::install::ejecting(p)) {
        return Err((409, "the drive is being ejected".into()));
    }
    Ok(())
}

pub fn mkdir(path: &str, protected: &[PathBuf]) -> Result<(), Fail> {
    eject_guard(&eject_paths(path))?;
    let r = target(path, &job_guard(protected)).and_then(|(_, t)| fs::create_dir(&t).map_err(|e| fail(&e, path)));
    match &r {
        Ok(()) => log!("files: made folder {path}"),
        Err((code, m)) => log!("files: mkdir {path} failed ({code}): {m}"),
    }
    r
}

/// `protected` plus the running job's paths: mkdir and rename stay out from under its feet.
fn job_guard(protected: &[PathBuf]) -> Vec<PathBuf> {
    let mut guard = protected.to_vec();
    if let Some(j) = job().as_ref().filter(|j| j.state == "running") {
        for p in [&j.from, &j.to].into_iter().filter(|p| !p.is_empty()).map(PathBuf::from) {
            // Also as resolved: the job ran on real paths, a request may name them through a link.
            let real = p.parent().and_then(|d| d.canonicalize().ok()).zip(p.file_name()).map(|(d, n)| d.join(n));
            guard.extend(real);
            guard.push(p);
        }
    }
    guard
}

/// Renames `path` to `name` in its folder now, refused as a move is (never a replace).
pub fn rename(path: &str, name: &str, protected: &[PathBuf]) -> Result<(), Fail> {
    if !plain_name(name) {
        return Err((400, format!("{name:?}: expected one plain file or folder name")));
    }
    eject_guard(&eject_paths(path))?;
    let guard = job_guard(protected);
    let to = Path::new(path).parent().unwrap_or(Path::new("/")).join(name);
    let to = to.to_string_lossy();
    let r = plan("move", path, &to, false, &guard).and_then(|p| match p {
        Plan::Move(from, to, way) => move_now(&from, &to, &way).map(|_| to).map_err(|e| {
            (if e.kind() == ErrorKind::AlreadyExists { 409 } else { 500 }, format!("renaming {path} to {name}: {e}"))
        }),
        _ => Err((500, "bad plan".into())),
    });
    match r {
        Ok(ref to) => log!("files: renamed {path} -> {}", to.display()),
        Err((code, ref m)) => log!("files: rename {path} -> {name} failed ({code}): {m}"),
    }
    r.map(|_| ())
}

// ---- the job ----

#[derive(Clone)]
struct Job {
    id: u64,
    op: &'static str,
    from: String,
    to: String,
    /// running | done | error | cancelled
    state: &'static str,
    done_bytes: u64,
    total_bytes: u64,
    done_files: u64,
    total_files: u64,
    current: String,
    error: Option<String>,
}

/// The running job, or the last one until the next starts. ponytail: one job at a time.
static JOB: Mutex<Option<Job>> = Mutex::new(None);
static CANCEL: AtomicBool = AtomicBool::new(false);
static NEXT: AtomicU64 = AtomicU64::new(1);

fn job() -> std::sync::MutexGuard<'static, Option<Job>> {
    JOB.lock().unwrap_or_else(|e| e.into_inner())
}

fn with(f: impl FnOnce(&mut Job)) {
    if let Some(j) = job().as_mut() {
        f(j);
    }
}

pub fn status() -> Value {
    match job().as_ref() {
        None => Value::Null,
        Some(j) => json!({
            "id": j.id, "op": j.op, "from": j.from, "to": j.to, "state": j.state, "done_bytes": j.done_bytes,
            "total_bytes": j.total_bytes, "done_files": j.done_files, "total_files": j.total_files,
            "current": j.current, "error": j.error,
        }),
    }
}

/// Whether a job runs: quit refuses then.
pub fn active() -> bool {
    job().as_ref().is_some_and(|j| j.state == "running")
}

/// Whether the running job writes or removes (a move or delete source) at, under or above `path` (the scan's stability check).
pub fn writing(path: &Path) -> bool {
    job().as_ref().is_some_and(|j| {
        let near = |p: &str| !p.is_empty() && (path.starts_with(p) || Path::new(p).starts_with(path));
        j.state == "running" && (near(&j.to) || (matches!(j.op, "move" | "delete") && near(&j.from)))
    })
}

pub fn cancel() -> bool {
    let running = active();
    if running {
        CANCEL.store(true, Ordering::SeqCst);
    }
    running
}

fn cancelled() -> io::Result<()> {
    if CANCEL.load(Ordering::SeqCst) {
        return Err(Error::new(ErrorKind::Interrupted, "stopped"));
    }
    Ok(())
}

/// Files and bytes under `p` (regular files only, links not followed). `strict`: a link or special
/// file, which a copy skips, is an error (a move across drives would lose it).
fn tally(p: &Path, strict: bool) -> io::Result<(u64, u64)> {
    cancelled()?;
    let m = fs::symlink_metadata(p).map_err(at(p))?;
    if m.is_file() {
        return Ok((1, m.len()));
    }
    let (mut n, mut b) = (0, 0);
    if m.is_dir() {
        for e in fs::read_dir(p).map_err(at(p))? {
            let (fn_, fb) = tally(&e.map_err(at(p))?.path(), strict)?;
            n += fn_;
            b += fb;
        }
    } else if strict {
        return Err(Error::other(format!("{} is a link or special file, which a copy to another drive skips; nothing moved", p.display())));
    }
    Ok((n, b))
}

/// Refuses a copy of `bytes` the drive of `to` has no room for.
fn room(to: &Path, bytes: u64) -> io::Result<()> {
    // ponytail: a merge counts every byte, also those of the files it replaces.
    match crate::storage::space(to.parent().unwrap_or(Path::new("/"))) {
        Some((free, _)) if free < bytes => Err(Error::new(ErrorKind::StorageFull, format!("{}: not enough free space", to.display()))),
        _ => Ok(()),
    }
}

/// Copies a file to `dst`, made with O_EXCL (never over what appeared since the plan); a failure
/// removes only the file this made.
fn copy_file(src: &Path, dst: &Path) -> io::Result<()> {
    with(|j| j.current = src.to_string_lossy().into_owned());
    let mut r = File::open(src).map_err(at(src))?;
    // The source's mode: an eboot.bin that loses its exec bit fails to spawn (errno 13).
    let mode = r.metadata().map_err(at(src))?.mode() & 0o7777;
    let mut w = std::os::unix::fs::OpenOptionsExt::mode(fs::OpenOptions::new().write(true).create_new(true), mode)
        .open(dst).map_err(at(dst))?;
    let mut buf = vec![0u8; CHUNK];
    let copied = (|| {
        loop {
            cancelled()?;
            let n = r.read(&mut buf).map_err(at(src))?;
            if n == 0 {
                break;
            }
            w.write_all(&buf[..n]).map_err(at(dst))?;
            with(|j| j.done_bytes += n as u64);
        }
        w.sync_all().map_err(at(dst))
    })();
    if copied.is_err() {
        drop(w);
        cleanup(dst);
        return copied;
    }
    with(|j| j.done_files += 1);
    Ok(())
}

/// Copies `src` to `dst`, which must not exist (mkdir and O_EXCL fail on what appeared since the
/// plan); a failure removes only what this made. A link or special file is skipped, never followed.
fn copy_tree(src: &Path, dst: &Path) -> io::Result<()> {
    let m = fs::symlink_metadata(src).map_err(at(src))?;
    if m.is_file() {
        return copy_file(src, dst);
    }
    if !m.is_dir() {
        return Ok(());
    }
    fs::create_dir(dst).map_err(at(dst))?;
    let r = fs::read_dir(src).map_err(at(src)).and_then(|rd| {
        rd.into_iter().try_for_each(|e| {
            let e = e.map_err(at(src))?;
            copy_tree(&e.path(), &dst.join(e.file_name()))
        })
    });
    if r.is_err() {
        cleanup(dst);
    }
    r
}

/// Removes a file or folder bottom-up, links not followed, no other volume entered.
fn remove_tree(p: &Path) -> io::Result<()> {
    cancelled()?;
    let m = fs::symlink_metadata(p).map_err(at(p))?;
    if !m.is_dir() {
        with(|j| {
            j.current = p.to_string_lossy().into_owned();
            j.done_files += 1;
        });
        return fs::remove_file(p).map_err(at(p));
    }
    for e in fs::read_dir(p).map_err(at(p))? {
        let e = e.map_err(at(p))?;
        let em = e.metadata().map_err(at(&e.path()))?;
        if em.is_dir() && em.dev() != m.dev() {
            return Err(Error::other(format!("{}: another volume is mounted here", e.path().display())));
        }
        remove_tree(&e.path())?;
    }
    fs::remove_dir(p).map_err(at(p))
}

/// Deletes `p` unless it became a volume's root since the plan (a mount there is never emptied).
fn delete(p: &Path) -> io::Result<()> {
    let dir = p.parent().unwrap_or(Path::new("/"));
    if fs::symlink_metadata(p).map_err(at(p))?.dev() != fs::metadata(dir).map_err(at(dir))?.dev() {
        return Err(Error::other(format!("{} is now the root of a volume; nothing deleted", p.display())));
    }
    remove_tree(p)
}

fn unpack(image: &Path, fs_: Fs, dst: &Path) -> io::Result<()> {
    let mut tree = image::open(image, fs_).map_err(fpkg_io)?.0;
    let files: Vec<(String, u64)> = tree.files().iter().map(|f| (f.path.clone(), f.size)).collect();
    let dirs = tree.empty_dirs().to_vec();
    if let Some(p) = files.iter().map(|f| &f.0).chain(&dirs).find(|p| !safe_rel(p)) {
        return Err(Error::new(ErrorKind::InvalidData, format!("{p:?}: a path that leaves the folder")));
    }
    let total: u64 = files.iter().map(|f| f.1).sum();
    with(|j| {
        j.total_bytes = total;
        j.total_files = files.len() as u64;
    });
    let parent = dst.parent().unwrap_or(Path::new("/"));
    if crate::storage::space(parent).is_some_and(|(f, _)| f < total) {
        return Err(Error::new(ErrorKind::StorageFull, "not enough free space"));
    }
    fs::create_dir(dst).map_err(at(dst))?;
    // Only the folder this made is removed on a failure, never one that appeared since the plan.
    let r = unpack_into(&mut *tree, &files, &dirs, dst);
    if r.is_err() {
        cleanup(dst);
    }
    r
}

fn unpack_into(tree: &mut dyn ps5upload_fpkg::source::SourceTree, files: &[(String, u64)], dirs: &[String], dst: &Path) -> io::Result<()> {
    for (rel, size) in files {
        cancelled()?;
        with(|j| j.current = rel.clone());
        let out = dst.join(rel);
        if let Some(d) = out.parent() {
            fs::create_dir_all(d).map_err(at(d))?;
        }
        // 0777 as a title's own files: an eboot.bin or .sprx without the exec bit fails to spawn (errno 13).
        let mut w = std::os::unix::fs::OpenOptionsExt::mode(fs::OpenOptions::new().write(true).create_new(true), 0o777)
            .open(&out).map_err(at(&out))?;
        let mut off = 0u64;
        while off < *size {
            cancelled()?;
            let part = tree.read_range(rel, off, CHUNK.min((*size - off) as usize)).map_err(fpkg_io)?;
            if part.is_empty() {
                return Err(Error::new(ErrorKind::UnexpectedEof, format!("{rel}: ends at {off} of {size}")));
            }
            w.write_all(&part).map_err(at(&out))?;
            off += part.len() as u64;
            with(|j| j.done_bytes += part.len() as u64);
        }
        w.sync_all().map_err(at(&out))?;
        with(|j| j.done_files += 1);
    }
    for d in dirs {
        let d = dst.join(d);
        fs::create_dir_all(&d).map_err(at(&d))?;
    }
    Ok(())
}

enum Plan {
    /// A merge when the target exists (`replace`).
    Copy(PathBuf, PathBuf, Option<Merge>),
    Move(PathBuf, PathBuf, Way),
    Unpack(PathBuf, Fs, PathBuf),
    Delete(PathBuf),
}

enum Way {
    New,
    /// A case-only rename.
    Recase,
    Merge(Merge),
    /// To another drive: copied (a merge when the target exists), then the original deleted.
    Copy(Option<Merge>),
}

/// A rename across devices panics the PS5 kernel (dump-forge finalize.rs): checked right before each.
fn same_dev(from: &Path, to: &Path) -> io::Result<()> {
    let dir = to.parent().unwrap_or(Path::new("/"));
    if fs::symlink_metadata(from).map_err(at(from))?.dev() != fs::metadata(dir).map_err(at(dir))?.dev() {
        return Err(Error::other(format!("{} and {} are on different drives; nothing moved", from.display(), dir.display())));
    }
    Ok(())
}

/// Renames `from` to `to` on one device, never over what is at `to` (AlreadyExists). FreeBSD has
/// no no-replace rename: a file goes by link(2) + unlink, a folder onto an empty folder made first.
fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    same_dev(from, to)?;
    let exists = || Error::new(ErrorKind::AlreadyExists, format!("{} already exists; nothing is replaced", to.display()));
    let kind = fs::symlink_metadata(from).map_err(at(from))?.file_type();
    if kind.is_dir() {
        // rename(2) replaces only an empty folder, so the one made here reserves `to`.
        fs::create_dir(to).map_err(|e| if errno(&e) == Some(libc::EEXIST) { exists() } else { at(to)(e) })?;
        let Err(e) = fs::rename(from, to) else { return Ok(()) };
        // Not empty any more: someone else's files went in; kept.
        if fs::remove_dir(to).is_err() || !matches!(errno(&e), Some(libc::EEXIST | libc::ENOTEMPTY)) {
            return Err(at(from)(e));
        }
    } else if kind.is_file() {
        match fs::hard_link(from, to) {
            Ok(()) => return fs::remove_file(from).map_err(|e| {
                let _ = fs::remove_file(to);
                at(from)(e)
            }),
            Err(e) if errno(&e) == Some(libc::EEXIST) => return Err(exists()),
            Err(_) => {}
        }
    }
    // ponytail: a link, a drive without link(2) (exFAT) or a folder over an empty one refused: an entry made at `to` between this look and the rename is replaced; no atomic way on FreeBSD.
    if fs::symlink_metadata(to).is_ok() {
        return Err(exists());
    }
    fs::rename(from, to).map_err(at(from))
}

/// A move: renames, or a copy then a delete across drives. A merge that fails part way says how much
/// moved, and that stays.
fn move_now(from: &Path, to: &Path, way: &Way) -> io::Result<()> {
    match way {
        Way::New => rename_new(from, to),
        Way::Recase => {
            // Through a temp name: a case-insensitive drive may take the direct rename for a no-op.
            let tmp = from.with_file_name(format!(".kraken-rename-{}", std::process::id()));
            rename_new(from, &tmp)?;
            rename_new(&tmp, to).map_err(|e| match rename_new(&tmp, from) {
                Ok(()) => e,
                Err(_) => Error::new(e.kind(), format!("{e}; {} is left as {}", from.display(), tmp.display())),
            })
        }
        Way::Merge(m) => {
            for (n, s) in m.steps.iter().enumerate() {
                // A Stop between steps leaves the entries moved so far where they are.
                cancelled()?;
                with(|j| j.current = s.from.to_string_lossy().into_owned());
                // A replaced file is the user's choice; a new name is never put over what appeared.
                let r = if s.over { same_dev(&s.from, &s.to).and_then(|_| fs::rename(&s.from, &s.to)) } else { rename_new(&s.from, &s.to) };
                r.map_err(|e| Error::new(e.kind(), format!("moving {} to {}: {e}; {n} of {} entries were moved before it and stay", s.from.display(), s.to.display(), m.steps.len())))?;
                with(|j| j.done_files += 1);
            }
            m.emptied.iter().try_for_each(|d| {
                fs::remove_dir(d).map_err(|e| Error::new(e.kind(), format!("moved everything in {} to {}, but removing {}: {e}", from.display(), to.display(), d.display())))
            })
        }
        Way::Copy(merge) => {
            // Copied in full first; the original goes only after (never a cross-device rename).
            copy_all(from, to, merge, true)?;
            // A Stop as the copy ended keeps both; one during the delete leaves the original partial, the copy whole.
            cancelled()?;
            CANCEL.store(false, Ordering::SeqCst);
            delete(from).map_err(|e| Error::other(format!("copied {} to {}, but deleting the original stopped part way: {e}", from.display(), to.display())))
        }
    }
}

/// Counts and checks room for `from`, then copies it (`merge`'s steps when set); `strict`: see [`tally`].
fn copy_all(from: &Path, to: &Path, merge: &Option<Merge>, strict: bool) -> io::Result<()> {
    let (n, b) = tally(from, strict)?;
    with(|j| (j.total_files, j.total_bytes) = (n, b));
    room(to, b)?;
    match merge {
        Some(m) => copy_merge(m),
        None => copy_tree(from, to),
    }
}

/// Copies a merge's steps; a replaced file is written beside it, then renamed over it. A failure
/// removes what the step it stopped in made; what was copied before stays.
fn copy_merge(m: &Merge) -> io::Result<()> {
    for (n, s) in m.steps.iter().enumerate() {
        let r = if s.over {
            let tmp = s.to.with_file_name(format!(".kraken-copy-{}", std::process::id()));
            copy_file(&s.from, &tmp).and_then(|_| {
                fs::rename(&tmp, &s.to).map_err(|e| {
                    cleanup(&tmp);
                    at(&s.to)(e)
                })
            })
        } else {
            copy_tree(&s.from, &s.to)
        };
        if let Err(e) = r {
            return Err(match n {
                0 => e,
                _ if e.kind() == ErrorKind::Interrupted => e,
                _ => Error::new(e.kind(), format!("{e}; {n} of {} entries were copied before it and stay", m.steps.len())),
            });
        }
    }
    Ok(())
}

fn run(plan: &Plan) -> io::Result<()> {
    // A Stop during the plan (start keeps it): nothing has changed yet.
    cancelled()?;
    match plan {
        Plan::Delete(p) => {
            let (n, b) = tally(p, false)?;
            with(|j| (j.total_files, j.total_bytes) = (n, b));
            delete(p)
        }
        Plan::Move(from, to, way) => {
            with(|j| j.total_files = match way {
                Way::Merge(m) => m.steps.len() as u64,
                _ => 1,
            });
            move_now(from, to, way)?;
            with(|j| j.done_files = j.total_files);
            Ok(())
        }
        Plan::Copy(from, to, merge) => {
            copy_all(from, to, merge, false)
        }
        Plan::Unpack(image, fs_, to) => unpack(image, *fs_, to),
    }
}

/// Removes what a failed or stopped job made at `p`, a stop notwithstanding; a failure is logged.
fn cleanup(p: &Path) {
    CANCEL.store(false, Ordering::SeqCst);
    if let Err(e) = remove_tree(p) {
        log!("files: removing {} after a failed or stopped job: {e}", p.display());
    }
}

/// Checks, then starts `op` (copy | move | unpack | delete) on a thread; `done` runs when it ends.
/// `replace`: copy and move go over a target of the same kind (a file replaced, a folder merged).
pub fn start(op: &str, from: &str, to: &str, replace: bool, protected: &[PathBuf], done: impl FnOnce() + Send + 'static) -> Result<(), Fail> {
    let op: &'static str = match op {
        "copy" => "copy",
        "move" => "move",
        "unpack" => "unpack",
        "delete" => "delete",
        _ => return Err((400, "op: expected copy, move, unpack or delete".into())),
    };
    // Resolved before the job lock (it may touch a slow drive); checked under it, see web.rs eject.
    let paths: Vec<PathBuf> = eject_paths(from).into_iter().chain(eject_paths(to)).collect();
    let id = NEXT.fetch_add(1, Ordering::SeqCst);
    if crate::shutdown::sleeping() {
        return Err((409, "the console is going to rest mode; try again after it wakes".into()));
    }
    // Reserved before the checks (they may walk a big folder): a second start finds it running.
    let prev = {
        let mut slot = job();
        if slot.as_ref().is_some_and(|j| j.state == "running") {
            return Err((409, "a file job is running; wait for it or stop it first".into()));
        }
        eject_guard(&paths)?;
        slot.replace(Job { id, op, from: from.into(), to: to.into(), state: "running", done_bytes: 0, total_bytes: 0,
            done_files: 0, total_files: 0, current: String::new(), error: None })
    };
    // Cleared here, not after the plan: a Stop during a long plan still stops the job.
    CANCEL.store(false, Ordering::SeqCst);
    let plan = plan(op, from, to, replace, protected).inspect_err(|(code, m)| {
        log!("files: {op} {from} -> {to} refused ({code}): {m}");
        *job() = prev;
    })?;
    // Rest mode sets sleeping before it cancels: a sleep during the planning is seen here.
    if crate::shutdown::sleeping() {
        *job() = None;
        return Err((409, "the console is going to rest mode; try again after it wakes".into()));
    }
    log!("files: {op} {from}{}{to}", if to.is_empty() { "" } else { " -> " });
    let (from, to) = (from.to_string(), to.to_string());
    let spawned = std::thread::Builder::new().name("files".into()).spawn(move || {
        let r = run(&plan);
        let (state, error) = match &r {
            Ok(()) => ("done", None),
            Err(e) if e.kind() == ErrorKind::Interrupted => ("cancelled", None),
            Err(e) => ("error", Some(e.to_string())),
        };
        match &error {
            Some(e) => log!("files: {op} {from} -> {to} failed: {e}"),
            None => log!("files: {op} {from}: {state}"),
        }
        with(|j| {
            j.state = state;
            j.error = error;
            if state == "done" {
                j.done_bytes = j.total_bytes;
            }
        });
        done();
    });
    if let Err(e) = spawned {
        log!("files: {op}: can't start the job thread: {e}");
        with(|j| {
            j.state = "error";
            j.error = Some(e.to_string());
        });
        return Err((500, format!("can't start the job: {e}")));
    }
    Ok(())
}

/// The checks of one operation, all before anything changes. `replace`: see [`start`].
fn plan(op: &str, from: &str, to: &str, replace: bool, protected: &[PathBuf]) -> Result<Plan, Fail> {
    match op {
        "delete" => Ok(Plan::Delete(check(from, true, "delete", protected)?.0)),
        "copy" | "move" | "unpack" => {
            let change = op == "move";
            // Reading a game Kraken Mount serves is fine; only a move changes the source.
            let (src, dir) = check(from, change, op, if change { protected } else { &[] })?;
            let (parent, dst) = if op == "unpack" { target(to, protected)? } else { place(to, protected)? };
            if dst.starts_with(&src) {
                return Err(refuse(format!("{from} can't go into itself ({to})")));
            }
            let dev = |p: &Path| fs::metadata(p).map(|m| m.dev()).map_err(|e| fail(&e, p.display()));
            // A cross-device rename can panic the PS5 kernel: another drive is a copy, then a delete.
            let cross = change && dev(&src)? != dev(&parent)?;
            // An existing target: a case-only rename, refused, or (replace) replaced / merged into.
            let exists = fs::symlink_metadata(&dst).is_ok();
            let merge = match exists {
                true if op == "move" && recased(&src, &dst) => None,
                true if !replace => return Err(refuse(format!("{to} already exists; nothing is replaced"))),
                true => Some(merge_plan(&src, &dst, dev(&parent)?, protected)?),
                false => None,
            };
            match op {
                "copy" => Ok(Plan::Copy(src, dst, merge)),
                "move" => {
                    let way = match merge {
                        _ if cross => Way::Copy(merge),
                        Some(m) => Way::Merge(m),
                        None if exists => Way::Recase,
                        None => Way::New,
                    };
                    Ok(Plan::Move(src, dst, way))
                }
                _ => match image::fs_of(&src).or_else(|| image::ps4_magic(&src).then_some(image::Fs::Ps4Pkg)).filter(|_| !dir) {
                    Some(f) => Ok(Plan::Unpack(src, f, dst)),
                    None => Err((400, format!("{from} is not a .exfat, .ffpkg, .ffpfs, .ffpfsc image or PS4 .pkg"))),
                },
            }
        }
        _ => Err((400, "bad op".into())),
    }
}
