//! FTP storages over ps5-dump-forge-ftp. Root = the server's `/`.
use std::io::{self, Write};
use std::sync::Arc;

use ps5_dump_forge_ftp as ftp;

use super::store::Storage;
use super::{Entry, Fs, ReadAt, WriteSeq};

struct Ftp {
    /// Listings, stats and reads share this one; an upload gets a session of its own.
    main: ftp::Session,
    host: String,
    port: u16,
    user: String,
    pass: String,
}

fn abs(rel: &str) -> String {
    format!("/{rel}")
}

fn entry(e: ftp::Entry) -> Entry {
    Entry { name: e.name, dir: e.dir, size: if e.dir { 0 } else { e.size }, mtime: e.mtime.unwrap_or(0) }
}

impl Fs for Ftp {
    fn list(&self, rel: &str) -> io::Result<Vec<Entry>> {
        // A link (or any type but file and folder) is left out: a copy or delete walk never enters one.
        Ok(self.main.list(&abs(rel))?.into_iter().filter(|e| !e.link).map(entry).collect())
    }
    fn stat(&self, rel: &str) -> io::Result<Entry> {
        if rel.is_empty() {
            return Ok(Entry { dir: true, ..Default::default() });
        }
        Ok(entry(self.main.stat(&abs(rel))?))
    }
    fn open(&self, rel: &str) -> io::Result<Box<dyn ReadAt>> {
        let e = self.main.stat(&abs(rel))?;
        if e.dir {
            return Err(io::Error::new(io::ErrorKind::IsADirectory, format!("{rel}: a folder")));
        }
        Ok(Box::new(FtpRead { s: self.main.clone(), path: abs(rel), size: e.size }))
    }
    fn create(&self, rel: &str, _size: u64) -> io::Result<Box<dyn WriteSeq>> {
        if rel.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "no file name"));
        }
        let s = ftp::Session::connect(&self.host, self.port, &self.user, &self.pass)?;
        match s.stat(&abs(rel)) {
            Ok(_) => return Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("{rel}: already exists"))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        Ok(Box::new(FtpWrite(s.store(&abs(rel))?)))
    }
    fn mkdir(&self, rel: &str) -> io::Result<()> {
        self.main.mkdir(&abs(rel))
    }
    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        self.main.rename(&abs(from), &abs(to))
    }
    fn remove(&self, rel: &str) -> io::Result<()> {
        self.main.remove(&abs(rel))
    }
    fn rmdir(&self, rel: &str) -> io::Result<()> {
        self.main.rmdir(&abs(rel))
    }
    fn free_space(&self, _rel: &str) -> Option<u64> {
        None // FTP has no portable free-space call
    }
}

// ponytail: every read is a REST + RETR on the shared control connection; reads of one server serialize.
struct FtpRead {
    s: ftp::Session,
    path: String,
    size: u64,
}

impl ReadAt for FtpRead {
    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<usize> {
        let len = (self.size.saturating_sub(off)).min(buf.len() as u64) as usize;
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

struct FtpWrite(ftp::Upload);

impl WriteSeq for FtpWrite {
    fn write(&mut self, buf: &[u8]) -> io::Result<()> {
        self.0.write_all(buf)
    }
    fn finish(self: Box<Self>) -> io::Result<()> {
        self.0.finish()
    }
}

pub fn connect(s: &Storage) -> io::Result<Arc<dyn Fs>> {
    let port = if s.port == 0 { ftp::DEFAULT_PORT } else { s.port };
    let main = ftp::Session::connect(&s.host, port, &s.user, &s.pass)?;
    Ok(Arc::new(Ftp { main, host: s.host.clone(), port, user: s.user.clone(), pass: s.pass.clone() }))
}
