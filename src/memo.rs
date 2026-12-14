//! Disk copy of the scan's read memos (DESIGN.md "Fast start"): a start reads a package or image again
//! only when it changed. One entry per (kind, path), served only for the same size and mtime.
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::Mutex;
use std::time::SystemTime;

use serde_json::{json, Map, Value};

pub const PATH: &str = "/data/krakenmount/scan_memo.json";
/// Bumped when a stored value changes shape.
const V: u64 = 1;
/// Over this many entries a save drops the ones not used this run (deleted or unplugged sources).
const MAX: usize = 4096;

/// A file's (size, mtime seconds, mtime nanoseconds).
pub type Stamp = (u64, i64, u32);

pub fn stamp(size: u64, mtime: SystemTime) -> Stamp {
    match mtime.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => (size, d.as_secs() as i64, d.subsec_nanos()),
        Err(e) => (size, -(e.duration().as_secs() as i64), e.duration().subsec_nanos()),
    }
}

struct Memo {
    entries: Map<String, Value>,
    /// The language tag the entries were parsed in; save writes it, not the console's current one.
    lang: &'static str,
    used: HashSet<String>,
    dirty: bool,
}

static MEMO: Mutex<Option<Memo>> = Mutex::new(None);

/// The entries of a memo file; none unless it parses and was written by this format, this version and in
/// this title language (stored names are in it).
fn parse(bytes: &[u8], lang: &str) -> Map<String, Value> {
    let v: Value = serde_json::from_slice(bytes).unwrap_or_default();
    if v["v"] != V || v["ver"] != env!("CARGO_PKG_VERSION") || v["lang"] != lang {
        return Map::new();
    }
    v["e"].as_object().cloned().unwrap_or_default()
}

/// The value of entry `e` (`[size, secs, nanos, value]`) when it was stored for `st`.
fn hit(e: &Value, st: Stamp) -> Option<Value> {
    (e[0].as_u64() == Some(st.0) && e[1].as_i64() == Some(st.1) && e[2].as_u64() == Some(st.2 as u64))
        .then(|| e.get(3).cloned()).flatten()
}

fn key(kind: &str, path: &Path) -> Option<String> {
    // A non-UTF-8 path is not memoized: its lossy form could name another file.
    Some(format!("{kind}|{}", path.to_str()?))
}

fn with<T>(f: impl FnOnce(&mut Memo) -> T) -> T {
    let mut g = MEMO.lock().unwrap_or_else(|e| e.into_inner());
    // A missing or unreadable file is an empty memo: every read is a cold one.
    f(g.get_or_insert_with(|| {
        let lang = crate::i18n::title_tag();
        Memo { lang, entries: fs::read(PATH).map(|b| parse(&b, lang)).unwrap_or_default(), used: HashSet::new(), dirty: false }
    }))
}

/// The value stored for `path` as `kind`, when the file still has size and mtime `st`.
pub fn get(kind: &str, path: &Path, st: Stamp) -> Option<Value> {
    let k = key(kind, path)?;
    with(|m| {
        let v = hit(m.entries.get(&k)?, st)?;
        m.used.insert(k);
        Some(v)
    })
}

/// Stores `v` for `path` as `kind`; on disk at the next `save`.
pub fn put(kind: &str, path: &Path, st: Stamp, v: Value) {
    let Some(k) = key(kind, path) else { return };
    with(|m| {
        m.entries.insert(k.clone(), json!([st.0, st.1, st.2, v]));
        m.used.insert(k);
        m.dirty = true;
    })
}

/// Writes the memo when it changed (the end of a scan). ponytail: a failed write is logged and tried
/// again only after the next `put`.
pub fn save() {
    let text = with(|m| {
        if !std::mem::take(&mut m.dirty) {
            return None;
        }
        if m.entries.len() > MAX {
            let used = &m.used;
            m.entries.retain(|k, _| used.contains(k));
        }
        Some(json!({"v": V, "ver": env!("CARGO_PKG_VERSION"), "lang": m.lang, "e": m.entries}).to_string())
    });
    if let Some(Err(e)) = text.map(|t| crate::sys::write_atomic(PATH, format!("{PATH}.tmp"), t.as_bytes(), None, false)) {
        log!("{PATH}: cannot write the scan memo: {e}");
    }
}

/// `n` strings of a stored array; None for any other shape.
pub fn strs(v: &Value, n: usize) -> Option<Vec<String>> {
    let a = v.as_array().filter(|a| a.len() == n)?;
    a.iter().map(|s| s.as_str().map(str::to_owned)).collect()
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 || !s.is_ascii() {
        return None;
    }
    (0..s.len() / 2).map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()).collect()
}
