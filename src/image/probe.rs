//! Reads a game image without attaching it, through ps5-dump-forge's readers: `ps5-dump-forge-pfs`
//! for `.ffpfs` and `.ffpfsc` (`open_ffpfsc`), `ps5upload-fpkg` (`exfat`, `ufs2_source`) for `.exfat`
//! and `.ffpkg`, and its `ps4_pkg` for a PS4 `.pkg`. The scan uses it to check an image and read its
//! `sce_sys/param.json` (or `param.sfo`) before
//! `image::ensure` attaches and mounts it.
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Error, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use ps5upload_fpkg::exfat::ExFatSource;
use ps5upload_fpkg::source::{SourceTree, MAX_PARAM_BYTES};
use ps5upload_fpkg::ufs2_source::Ufs2Source;

use super::Fs;

/// What the image holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Probe {
    /// The game folder inside the (inner) image: "" for its root, else the name of the first folder
    /// directly inside it (sorted) with `eboot.bin` and `sce_sys/param.json` or `param.sfo`.
    pub game: String,
    /// `sce_sys/param.json` of that folder, or its `param.sfo` when the json gives no valid title id
    /// (a PS4 package); read it with `scan::parse_game`.
    pub param: Vec<u8>,
    /// For a `.ffpfsc`: the name of the one image in its root (`PPSA01234.exfat`, `pfs_image.dat`).
    pub inner: Option<String>,
    /// The game folder has `ampr_zstd.index` / `ampr_assets.index` (scan::packing, read from the
    /// image): its rank is known before it is attached.
    pub zstd: bool,
    pub lz4: bool,
}

/// The game folder in a tree's file list: its root, else the first such folder directly inside it.
fn game_of(files: &[String]) -> Option<String> {
    let has = |p: String| files.iter().any(|f| *f == p);
    let is_game = |d: &str| has(format!("{d}eboot.bin")) && (param_of(files, d, "param.json").is_some() || param_of(files, d, "param.sfo").is_some());
    if is_game("") {
        return Some(String::new());
    }
    let mut dirs: Vec<&str> = files.iter().filter_map(|f| f.split_once('/').map(|(d, _)| d))
        .filter(|d| !d.starts_with('.')).collect();
    dirs.sort_unstable();
    dirs.dedup();
    dirs.into_iter().find(|d| is_game(&format!("{d}/"))).map(str::to_string)
}

/// `<d>sce_sys/<name>` in `files`, the exact name first, then any letter case (as `scan::ci_path`).
fn param_of<'a>(files: &'a [String], d: &str, name: &str) -> Option<&'a String> {
    let exact = format!("{d}sce_sys/{name}");
    files.iter().find(|f| **f == exact)
        .or_else(|| files.iter().find(|f| f.strip_prefix(d).is_some_and(|r| r.eq_ignore_ascii_case(&format!("sce_sys/{name}")))))
}

pub(crate) fn open(image: &Path, fs: Fs) -> ps5upload_fpkg::Result<(Box<dyn SourceTree>, Option<String>)> {
    let label = image.display().to_string();
    Ok(match fs {
        Fs::Exfat => (Box::new(ExFatSource::open(image)?), None),
        Fs::Ufs => (Box::new(Ufs2Source::open(image)?), None),
        Fs::Pfs => (Box::new(ps5_dump_forge_pfs::PfsSource::from_reader(Box::new(File::open(image)?), label)?), None),
        Fs::Pfsc => {
            let (tree, info) = ps5_dump_forge_pfs::open_ffpfsc(Box::new(File::open(image)?), &label)?;
            (tree, Some(info.inner_name))
        }
        // The game's files plus the container's sce_sys entries (Files unpack only; a PS4 pkg is never mounted).
        Fs::Ps4Pkg => {
            let f = File::open(image)?;
            let len = f.metadata()?.len();
            let pkg = ps5upload_fpkg::ps4_pkg::Ps4Package::open(Box::new(f), len, "00000000000000000000000000000000", label)?;
            (Box::new(pkg), Some("pfs_image.dat".to_string()))
        }
    })
}

fn read(image: &Path, fs: Fs) -> io::Result<Probe> {
    let bad = |m: String| Error::new(ErrorKind::InvalidData, m);
    // The readers start their messages with the path; the scan's log line has it already.
    let label = format!("{}: ", image.display());
    let (mut tree, inner) = open(image, fs).map_err(|e| match e {
        ps5upload_fpkg::Error::Io(io) => io,
        other => {
            let m = other.to_string();
            bad(m.strip_prefix(&label).map(str::to_string).unwrap_or(m))
        }
    })?;
    let files: Vec<String> = tree.files().iter().map(|f| f.path.clone()).collect();
    let game = game_of(&files).ok_or_else(|| bad("no game folder (eboot.bin + sce_sys/param.json or param.sfo) in the image".into()))?;
    let prefix = if game.is_empty() { String::new() } else { format!("{game}/") };
    // The file's bytes (capped); an I/O error stays one, so probe() retries it next pass.
    let mut get = |path: &String| -> io::Result<Vec<u8>> {
        let size = tree.files().iter().find(|f| f.path == *path).map_or(0, |f| f.size);
        if size > MAX_PARAM_BYTES {
            return Err(bad(format!("{path}: {size} bytes")));
        }
        tree.read(path).map_err(|e| match e {
            ps5upload_fpkg::Error::Io(io) => io,
            e => bad(format!("{path}: {e}")),
        })
    };
    // param.json when scan::parse_param accepts it (a PS4 package's holds no titleId), else param.sfo, else
    // the param.json bytes (their error shows).
    let json = param_of(&files, &prefix, "param.json").map(&mut get).transpose()?;
    let param = match (json, param_of(&files, &prefix, "param.sfo")) {
        (Some(j), _) if crate::scan::parse_param(&j).is_ok() => j,
        (j, Some(sfo)) => match get(sfo) {
            Ok(s) => s,
            Err(e) => j.ok_or(e)?,
        },
        (Some(j), None) => j,
        (None, None) => return Err(bad("no sce_sys/param.json or param.sfo".into())),
    };
    let has = |name: &str| files.iter().any(|f| *f == format!("{prefix}{name}"));
    let (zstd, lz4) = (has("ampr_zstd.index"), has("ampr_assets.index"));
    Ok(Probe { game, param, inner, zstd, lz4 })
}

type Key = (PathBuf, u64, (i64, u32));

/// One probe per (path, size, mtime), bad-image errors included: an image is walked again only
/// when it changes, not every scan pass.
static CACHE: OnceLock<Mutex<HashMap<Key, Result<Probe, (ErrorKind, String)>>>> = OnceLock::new();

/// The game in `image` (format `fs`), read without attaching it. `size` and `mtime` (seconds, nanoseconds) are the file's.
pub fn probe(image: &Path, fs: Fs, size: u64, mtime: (i64, u32)) -> io::Result<Probe> {
    let key = (image.to_path_buf(), size, mtime);
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(r) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return r.clone().map_err(|(k, m)| Error::new(k, m));
    }
    // The disk memo (memo.rs): a start walks an unchanged image's file list again only on a miss.
    let st = (size, mtime.0, mtime.1);
    let stored = crate::memo::get("probe", image, st).and_then(|v| Some(Probe {
        game: v["game"].as_str()?.to_owned(),
        param: crate::memo::unhex(v["param"].as_str()?)?,
        inner: match &v["inner"] {
            serde_json::Value::Null => None,
            i => Some(i.as_str()?.to_owned()),
        },
        zstd: v["zstd"].as_bool()?,
        lz4: v["lz4"].as_bool()?,
    }));
    let cold = stored.is_none();
    let r = match stored {
        Some(p) => Ok(p),
        None => read(image, fs),
    };
    // ponytail: only a good read goes to disk; a bad image is walked again once per start.
    if let (true, Ok(p)) = (cold, &r) {
        crate::memo::put("probe", image, st, serde_json::json!({
            "game": p.game, "param": crate::memo::hex(&p.param), "inner": p.inner, "zstd": p.zstd, "lz4": p.lz4,
        }));
    }
    // An OS error (USB hiccup, drive spinning up) is retried next pass; a bad or truncated image is kept.
    if r.as_ref().err().is_none_or(|e| e.raw_os_error().is_none()) {
        let mut cache = cache.lock().unwrap_or_else(|e| e.into_inner());
        // An older version of the same file is not read again.
        cache.retain(|k, _| k.0 != key.0);
        cache.insert(key, r.as_ref().map(Probe::clone).map_err(|e| (e.kind(), e.to_string())));
    }
    r
}

#[cfg(test)]
mod tests {
    use super::game_of;

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn root_first_then_sorted_folder() {
        assert_eq!(game_of(&v(&["eboot.bin", "sce_sys/param.json", "B/eboot.bin", "B/sce_sys/param.json"])), Some(String::new()));
        assert_eq!(game_of(&v(&["A/eboot.bin", "A/SCE_SYS/Param.JSON"])), Some("A".into()));
        assert_eq!(game_of(&v(&["EBOOT.BIN", "sce_sys/param.json"])), None);
        assert_eq!(game_of(&v(&["B/eboot.bin", "B/sce_sys/param.json", "A/eboot.bin", "A/sce_sys/param.json"])), Some("A".into()));
        assert_eq!(game_of(&v(&["A/eboot.bin", "B/eboot.bin", "B/sce_sys/param.json"])), Some("B".into()));
        assert_eq!(game_of(&v(&["A/B/eboot.bin", "A/B/sce_sys/param.json", ".x/eboot.bin", ".x/sce_sys/param.json"])), None);
        assert_eq!(game_of(&v(&["eboot.bin", "sce_sys/param.sfo"])), Some(String::new()));
    }
}
