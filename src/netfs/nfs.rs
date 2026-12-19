//! NFS storages over ps5-dump-forge-nfs (v4.1, else v3). Root = the exports: `<export path without
//! the leading />/...`; a server whose only export is `/` (v4 pseudo-fs) shows its tree directly.
use std::io;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use ps5_dump_forge_nfs as nfs;

use super::store::Storage;
use super::{Entry, Fs, ReadAt, WriteSeq};

struct Nfs(nfs::Session);

fn abs(rel: &str) -> String {
    format!("/{rel}")
}

fn entry(e: nfs::Entry) -> Entry {
    let mtime = e.mtime.and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs() as i64);
    Entry { name: e.name, dir: e.dir, size: if e.dir { 0 } else { e.size }, mtime }
}

impl Fs for Nfs {
    fn list(&self, rel: &str) -> io::Result<Vec<Entry>> {
        let dirs = |names: Vec<String>| names.into_iter().map(|name| Entry { name, dir: true, ..Default::default() }).collect();
        if !rel.is_empty() {
            return match self.0.list(&abs(rel)) {
                Ok(v) => Ok(v.into_iter().filter(real).map(entry).collect()),
                // A folder above an export (/srv of /srv/nfs) that v3 can't list: the exports below it.
                Err(e) => under(&self.0.exports().unwrap_or_default(), rel).map(dirs).ok_or(e),
            };
        }
        let exports = self.0.exports()?;
        if exports.iter().any(|e| e == "/") {
            return Ok(self.0.list("/")?.into_iter().filter(real).map(entry).collect());
        }
        Ok(under(&exports, "").map(dirs).unwrap_or_default())
    }
    fn stat(&self, rel: &str) -> io::Result<Entry> {
        if rel.is_empty() {
            return Ok(Entry { dir: true, ..Default::default() });
        }
        Ok(entry(self.0.stat(&abs(rel))?))
    }
    fn open(&self, rel: &str) -> io::Result<Box<dyn ReadAt>> {
        let e = self.0.stat(&abs(rel))?;
        if e.dir {
            return Err(io::Error::new(io::ErrorKind::IsADirectory, format!("{rel}: a folder")));
        }
        Ok(Box::new(NfsRead { s: self.0.clone(), path: abs(rel), size: e.size }))
    }
    fn create(&self, rel: &str, _size: u64) -> io::Result<Box<dyn WriteSeq>> {
        Ok(Box::new(NfsWrite { f: self.0.create(&abs(rel))?, pos: 0 }))
    }
    fn mkdir(&self, rel: &str) -> io::Result<()> {
        self.0.mkdir(&abs(rel))
    }
    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        self.0.rename_no_replace(&abs(from), &abs(to))
    }
    fn remove(&self, rel: &str) -> io::Result<()> {
        self.0.remove(&abs(rel))
    }
    fn rmdir(&self, rel: &str) -> io::Result<()> {
        self.0.rmdir(&abs(rel))
    }
    fn free_space(&self, rel: &str) -> Option<u64> {
        (!rel.is_empty()).then(|| self.0.free_space(&abs(rel)).ok()).flatten()
    }
    fn is_root(&self, rel: &str) -> bool {
        rel.is_empty() || self.0.exports().map_or(true, |ex| at_or_above(&ex, rel))
    }
    fn part(&self, rel: &str) -> String {
        // The longest export that holds `rel`.
        let ex = self.0.exports().unwrap_or_default();
        ex.iter()
            .map(|e| e.trim_matches('/'))
            .filter(|e| rel == *e || rel.strip_prefix(*e).is_some_and(|r| e.is_empty() || r.starts_with('/')))
            .max_by_key(|e| e.len())
            .unwrap_or_default()
            .to_string()
    }
}

struct NfsRead {
    s: nfs::Session,
    path: String,
    size: u64,
}

impl ReadAt for NfsRead {
    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<usize> {
        let len = self.size.saturating_sub(off).min(buf.len() as u64) as usize;
        if len == 0 {
            return Ok(0);
        }
        let got = self.s.read_at(&self.path, off, len)?;
        let n = got.len().min(len);
        buf[..n].copy_from_slice(&got[..n]);
        Ok(n)
    }
    fn size(&self) -> u64 {
        self.size
    }
}

struct NfsWrite {
    f: nfs::File,
    pos: u64,
}

impl WriteSeq for NfsWrite {
    fn write(&mut self, buf: &[u8]) -> io::Result<()> {
        self.f.write_at(self.pos, buf)?;
        self.pos += buf.len() as u64;
        Ok(())
    }
    fn finish(self: Box<Self>) -> io::Result<()> {
        self.f.sync()
    }
}

/// A file or folder: a link or a device is left out, so a copy or delete walk never enters or opens one.
fn real(e: &nfs::Entry) -> bool {
    !e.link && !e.special
}

/// Whether `rel` (not "") is an export or a folder above one.
fn at_or_above(exports: &[String], rel: &str) -> bool {
    exports.iter().map(|e| e.trim_matches('/')).any(|e| e == rel || e.strip_prefix(rel).is_some_and(|r| r.starts_with('/')))
}

/// The next path parts of the exports below `rel` ("" = root), one entry per name; None when none is below it.
fn under(exports: &[String], rel: &str) -> Option<Vec<String>> {
    let pre = if rel.is_empty() { String::new() } else { format!("{rel}/") };
    let mut v: Vec<String> = exports
        .iter()
        .filter_map(|e| e.trim_matches('/').strip_prefix(pre.as_str()).and_then(|r| r.split('/').next()).filter(|n| !n.is_empty()).map(str::to_string))
        .collect();
    v.sort();
    v.dedup();
    (!v.is_empty()).then_some(v)
}

pub fn connect(s: &Storage) -> io::Result<Arc<dyn Fs>> {
    let port = (s.port != 0).then_some(s.port);
    Ok(Arc::new(Nfs(nfs::Session::connect(&s.host, port)?)))
}
