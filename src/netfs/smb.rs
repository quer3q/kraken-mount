//! SMB2 storages over ps5-dump-forge-smb. Root = the shares, `<share>/<path>` below.
use std::io;
use std::sync::Arc;

use ps5_dump_forge_smb as smb;

use super::store::Storage;
use super::{Entry, Fs, ReadAt, WriteSeq};

struct Smb(smb::Session);

fn entry(e: smb::Entry) -> Entry {
    Entry { name: e.name, dir: e.dir, size: if e.dir { 0 } else { e.size }, mtime: e.mtime }
}

/// (share, path inside it); a root `rel` has no share.
fn split(rel: &str) -> (&str, &str) {
    rel.split_once('/').unwrap_or((rel, ""))
}

/// A path inside a share: the root and a bare share are not something to create, rename or delete.
fn inside(rel: &str) -> io::Result<(&str, &str)> {
    match split(rel) {
        (_, "") => Err(io::Error::new(io::ErrorKind::InvalidInput, "a share can't be changed here")),
        sp => Ok(sp),
    }
}

impl Fs for Smb {
    fn list(&self, rel: &str) -> io::Result<Vec<Entry>> {
        if rel.is_empty() {
            let names = self.0.shares()?;
            return Ok(names.into_iter().map(|name| Entry { name, dir: true, ..Default::default() }).collect());
        }
        let (share, path) = split(rel);
        // A reparse point (link, junction) is left out: a copy or delete walk never enters one.
        Ok(self.0.list(share, path)?.into_iter().filter(|e| !e.link).map(entry).collect())
    }
    fn stat(&self, rel: &str) -> io::Result<Entry> {
        if rel.is_empty() {
            return Ok(Entry { dir: true, ..Default::default() });
        }
        let (share, path) = split(rel);
        let mut e = entry(self.0.stat(share, path)?);
        if path.is_empty() {
            e.name = share.to_string();
        }
        Ok(e)
    }
    fn open(&self, rel: &str) -> io::Result<Box<dyn ReadAt>> {
        let (share, path) = inside(rel)?;
        Ok(Box::new(SmbRead(self.0.open(share, path)?)))
    }
    fn create(&self, rel: &str, _size: u64) -> io::Result<Box<dyn WriteSeq>> {
        let (share, path) = inside(rel)?;
        Ok(Box::new(SmbWrite { f: self.0.create_file(share, path)?, pos: 0 }))
    }
    fn mkdir(&self, rel: &str) -> io::Result<()> {
        let (share, path) = inside(rel)?;
        self.0.mkdir(share, path)
    }
    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        let ((a, f), (b, t)) = (inside(from)?, inside(to)?);
        if !a.eq_ignore_ascii_case(b) {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "SMB can't move between shares"));
        }
        self.0.rename(a, f, t)
    }
    fn remove(&self, rel: &str) -> io::Result<()> {
        let (share, path) = inside(rel)?;
        self.0.remove(share, path)
    }
    fn rmdir(&self, rel: &str) -> io::Result<()> {
        let (share, path) = inside(rel)?;
        self.0.rmdir(share, path)
    }
    fn free_space(&self, rel: &str) -> Option<u64> {
        let (share, path) = split(rel);
        (!share.is_empty()).then(|| self.0.free_space(share, path).ok()).flatten()
    }
    fn is_root(&self, rel: &str) -> bool {
        !rel.contains('/')
    }
    fn part(&self, rel: &str) -> String {
        split(rel).0.to_ascii_lowercase()
    }
}

struct SmbRead(smb::File);

impl ReadAt for SmbRead {
    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read_at(off, buf)
    }
    fn size(&self) -> u64 {
        self.0.size()
    }
}

struct SmbWrite {
    f: smb::File,
    pos: u64,
}

impl WriteSeq for SmbWrite {
    fn write(&mut self, buf: &[u8]) -> io::Result<()> {
        self.f.write_at(self.pos, buf)?;
        self.pos += buf.len() as u64;
        Ok(())
    }
    fn finish(self: Box<Self>) -> io::Result<()> {
        self.f.flush()
    }
}

pub fn connect(s: &Storage) -> io::Result<Arc<dyn Fs>> {
    let port = if s.port == 0 { smb::DEFAULT_PORT } else { s.port };
    Ok(Arc::new(Smb(smb::Session::connect(&s.host, port, &s.user, &s.pass)?)))
}
