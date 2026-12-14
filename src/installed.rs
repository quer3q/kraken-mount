//! Games installed on the console (/user/app, extended storage). See DESIGN.md "Installed games".

use std::collections::HashSet;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// One empty file per title whose base install we handed to the installer, removed only on success.
pub const MARKERS: &str = "/data/krakenmount/installing";
/// Kraken Mount's own home-screen tile (register.rs TILE_ID): never a game.
const TILE_ID: &str = "KRKN00001";

/// An installed game.
#[derive(Debug, Clone)]
pub struct Game {
    pub title_id: String,
    pub title_name: String,
    pub version: String,
    pub path: PathBuf,
    /// app.pkg's size, or the ext dir's du
    pub size: u64,
    pub retail: bool,
}

/// An app.pkg head: `\x7FFIH` and a non-zero signed byte at 5 (debug packages carry 0).
pub fn retail_header(head: &[u8]) -> bool {
    head.len() >= 6 && &head[..4] == b"\x7FFIH" && head[5] != 0
}

/// Every installed game: /user/app/<TID> with an app.pkg, then /mnt/ext0|1/user/app/<TID>.
pub fn list() -> Vec<Game> {
    list_in(Path::new("/"))
}

/// The first copy of `tid` under `root` (internal app.pkg, ext0, ext1). Only ENOENT/ENOTDIR is
/// absent: a stat error counts as present, so register never treats a real install as its own.
pub fn copy_in(root: &Path, tid: &str) -> Option<PathBuf> {
    [root.join("user/app").join(tid).join("app.pkg"), root.join("mnt/ext0/user/app").join(tid),
        root.join("mnt/ext1/user/app").join(tid)]
        .into_iter()
        // A symlinked app.pkg is a PS4 fake install (ps4fake.rs), not a copy: a real install's is a regular
        // file on /user, which holds no symlinks.
        .find(|p| match fs::symlink_metadata(p) {
            Ok(m) => !m.file_type().is_symlink(),
            Err(e) => !matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)),
        })
}

/// A copy exists and Kraken Mount has no unfinished install of it.
pub fn is_installed(tid: &str) -> bool {
    installed_in(Path::new("/"), tid)
}

pub fn installed_in(root: &Path, tid: &str) -> bool {
    copy_in(root, tid).is_some() && !marker_in(root, tid).exists()
}

pub fn marker_in(root: &Path, tid: &str) -> PathBuf {
    root.join(MARKERS.trim_start_matches('/')).join(tid)
}

pub fn mark(tid: &str) -> io::Result<()> {
    let p = marker_in(Path::new("/"), tid);
    fs::create_dir_all(MARKERS)?;
    fs::write(&p, b"")
}

pub fn unmark(tid: &str) {
    let p = marker_in(Path::new("/"), tid);
    if let Err(e) = fs::remove_file(&p) {
        if e.kind() != io::ErrorKind::NotFound {
            log!("[installed] {tid}: cannot remove marker {}: {e}", p.display());
        }
    }
}

pub fn marked(tid: &str) -> bool {
    marker_in(Path::new("/"), tid).exists()
}

/// (name, version) from an installed game's appmeta param.json; None for a non-game
/// (`applicationCategoryType` set and not 0); Err for a file that does not parse.
pub fn parse_installed(json: &[u8]) -> io::Result<Option<(String, String)>> {
    let v: serde_json::Value = serde_json::from_slice(json)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("param.json: {e}")))?;
    let cat = &v["applicationCategoryType"];
    if !(cat.is_null() || cat.as_u64() == Some(0)) {
        return Ok(None);
    }
    let (_, name, version) = crate::scan::parse_param(json)?;
    Ok(Some((name, version)))
}

/// Title ids whose appmeta failed to parse, so each is logged once per run.
static LOGGED: Mutex<Option<HashSet<String>>> = Mutex::new(None);

/// `list` under `root` (a fake tree in tests).
pub fn list_in(root: &Path) -> Vec<Game> {
    let mut out: Vec<Game> = Vec::new();
    let bases = [(root.join("user/app"), true), (root.join("mnt/ext0/user/app"), false),
        (root.join("mnt/ext1/user/app"), false)];
    for (base, internal) in bases {
        let Ok(rd) = fs::read_dir(&base) else { continue };
        for entry in rd.flatten() {
            let Some(tid) = entry.file_name().to_str().map(str::to_owned) else { continue };
            if !crate::scan::valid_tid(&tid) || tid == TILE_ID || out.iter().any(|g| g.title_id == tid)
                || marker_in(root, &tid).exists()
            {
                continue;
            }
            let dir = entry.path();
            let pkg = dir.join("app.pkg");
            // A PS4 fake install (ps4fake.rs): see `copy_in`.
            if fs::symlink_metadata(&pkg).is_ok_and(|m| m.file_type().is_symlink()) {
                continue;
            }
            let size = match fs::metadata(&pkg) {
                Ok(m) => m.len(),
                // No app.pkg in /user/app: Kraken's staging or an ext install's stub.
                Err(e) if internal && matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)) => continue,
                // Present, as in `copy_in`, size unknown. ponytail: logged on every pass while it lasts.
                Err(e) if internal => {
                    log!("[installed] {tid}: cannot stat {}: {e}", pkg.display());
                    0
                }
                // ponytail: an ext copy is du-walked on every scan pass.
                Err(_) => crate::cache::du(&dir),
            };
            let meta = root.join("user/appmeta").join(&tid).join("param.json");
            let mut parsed = fs::read(&meta).and_then(|j| parse_installed(&j));
            // A PS4 install may have no param.json, or only a gameIntent one: its param.sfo names it. Last, the
            // clear param.sfo entry of its own app.pkg (extended-storage installs on FW 13.60 had neither appmeta file).
            // ponytail: for such a title the app.pkg's entry table is read on every pass.
            if parsed.is_err() {
                let sfo = [root.join("user/appmeta").join(&tid).join("param.sfo"),
                    root.join("system_data/priv/appmeta").join(&tid).join("param.sfo")].iter()
                    .find_map(|p| fs::read(p).and_then(|b| crate::scan::parse_sfo(&b)).ok())
                    .or_else(|| crate::scan::cnt_file(&pkg, "param.sfo").and_then(|b| crate::scan::parse_sfo(&b).ok())
                        .filter(|(id, ..)| *id == tid));
                if let Some((_, name, version)) = sfo {
                    parsed = Ok(Some((name, version)));
                }
            }
            let (title_name, version) = match parsed {
                Ok(Some(nv)) => nv,
                Ok(None) => continue,
                // Still listed (rank 0), so no FPKG of it mounts over the install. ponytail: the title
                // id stands in for the name, and a non-game app without a readable appmeta counts as a game.
                Err(e) => {
                    let mut seen = LOGGED.lock().unwrap_or_else(|p| p.into_inner());
                    if seen.get_or_insert_with(HashSet::new).insert(tid.clone()) {
                        log!("[installed] {tid}: no name or version, {}: {e}", meta.display());
                    }
                    (tid.clone(), String::new())
                }
            };
            out.push(Game { title_id: tid, title_name, version, path: dir, size, retail: retail_of(&pkg) });
        }
    }
    out
}

/// Whether `pkg`'s head says a debug FPKG; None when unreadable (scan.rs keeps the stamp's kind).
pub fn debug_of(pkg: &Path) -> Option<bool> {
    let mut head = [0u8; 8];
    fs::File::open(pkg).and_then(|mut f| f.read_exact(&mut head)).ok()?;
    Some(&head[..4] == b"\x7FFIH" && head[5] == 0)
}

/// `retail_header` of the first 8 bytes of `pkg`; false when it cannot be read.
pub fn retail_of(pkg: &Path) -> bool {
    let mut head = [0u8; 8];
    fs::File::open(pkg).and_then(|mut f| f.read_exact(&mut head)).is_ok() && retail_header(&head)
}
