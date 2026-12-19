//! Storages outside the console's mounted file system (DESIGN.md "Network storages and NTFS"):
//! saved network storages (`net://<id>/<path>`: SMB, FTP, NFS, a paired Dump Forge over FLINK) and
//! NTFS USB volumes read by our own driver (`ntfs://<vol>/<path>`). One set of calls for the Files
//! tab, the install server and the package scan; a local absolute path goes to std::fs.

use std::io;
use std::sync::Arc;

pub mod flink;
pub mod ftp;
pub mod nfs;
pub mod ntfs;
pub mod smb;
pub mod store;

/// One directory entry or stat result.
#[derive(Clone, Debug, Default)]
pub struct Entry {
    pub name: String,
    pub dir: bool,
    pub size: u64,
    /// Unix seconds, 0 when unknown.
    pub mtime: i64,
}

/// A storage's own calls, `rel` is `/`-separated relative to the storage root ("" = root).
pub trait Fs: Send + Sync {
    fn list(&self, rel: &str) -> io::Result<Vec<Entry>>;
    fn stat(&self, rel: &str) -> io::Result<Entry>;
    fn open(&self, rel: &str) -> io::Result<Box<dyn ReadAt>>;
    /// A new file of `size` bytes (NTFS allocates it now); fails when the name exists.
    fn create(&self, rel: &str, size: u64) -> io::Result<Box<dyn WriteSeq>>;
    fn mkdir(&self, rel: &str) -> io::Result<()>;
    /// Same storage, never replaces.
    fn rename(&self, from: &str, to: &str) -> io::Result<()>;
    fn remove(&self, rel: &str) -> io::Result<()>;
    fn rmdir(&self, rel: &str) -> io::Result<()>;
    fn free_space(&self, rel: &str) -> Option<u64>;
    /// Not to be deleted, moved, renamed or replaced as a whole (the root; an SMB share, an NFS export).
    fn is_root(&self, rel: &str) -> bool {
        rel.is_empty()
    }
    /// The share or export `rel` sits under (\"\" when the storage has none): a rename can't cross two.
    fn part(&self, _rel: &str) -> String {
        String::new()
    }
}

/// Whether two paths of one storage sit under one share or export (an unreachable storage counts as yes: the rename reports it).
pub fn same_part(a: &str, b: &str) -> bool {
    match (resolve(a), resolve(b)) {
        (Ok((fs, ra)), Ok((_, rb))) => fs.part(&ra) == fs.part(&rb),
        _ => true,
    }
}

/// Random reads of one open file.
pub trait ReadAt: Send + Sync {
    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<usize>;
    fn size(&self) -> u64;
}

/// A file written front to back; dropped without `finish` = abandoned (the caller removes it).
pub trait WriteSeq: Send {
    fn write(&mut self, buf: &[u8]) -> io::Result<()>;
    fn finish(self: Box<Self>) -> io::Result<()>;
}

/// An open file of any storage, local or not; a network one drops its session on a dead connection.
pub struct Reader(Box<dyn ReadAt>, Owner);

impl Reader {
    pub fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read_at(off, buf).inspect_err(|e| dropped(&self.1, e))
    }
    pub fn size(&self) -> u64 {
        self.0.size()
    }
}

impl kraken_mount_pkg::PRead for Reader {
    fn pread(&self, off: u64, buf: &mut [u8]) -> Result<usize, kraken_mount_pkg::Error> {
        self.read_at(off, buf).map_err(|e| kraken_mount_pkg::Error::Io(e.raw_os_error().unwrap_or(libc::EIO)))
    }
}

/// A network writer that drops its session on a dead connection.
struct Guarded(Box<dyn WriteSeq>, Owner);

impl WriteSeq for Guarded {
    fn write(&mut self, buf: &[u8]) -> io::Result<()> {
        self.0.write(buf).inspect_err(|e| dropped(&self.1, e))
    }
    fn finish(self: Box<Self>) -> io::Result<()> {
        let Guarded(w, who) = *self;
        w.finish().inspect_err(|e| dropped(&who, e))
    }
}

/// The network session an open file came from (None: local or NTFS), so a dead one is dropped by identity.
type Owner = Option<(String, Arc<dyn Fs>)>;

/// A path of a storage this module serves (`net://` or `ntfs://`), not a local one.
pub fn is_virtual(p: &str) -> bool {
    p.starts_with("net://") || p.starts_with("ntfs://")
}

/// `net://<id>` / `ntfs://<vol>` of a virtual path: two paths with the same one are on one storage.
pub fn storage_of(p: &str) -> Option<&str> {
    let rest = p.strip_prefix("net://").or_else(|| p.strip_prefix("ntfs://"))?;
    let end = rest.find('/').unwrap_or(rest.len());
    Some(&p[..p.len() - rest.len() + end])
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, format!("{what}: not a valid path"))
}

/// (net?, id, rel) of a virtual path; one trailing `/` is dropped, any rel part that is empty, `.`,
/// `..` or holds `\` or NUL is refused.
fn split_virtual(p: &str) -> io::Result<(bool, &str, &str)> {
    let (net, rest) = match p.strip_prefix("net://") {
        Some(r) => (true, r),
        None => (false, p.strip_prefix("ntfs://").ok_or_else(|| invalid(p))?),
    };
    let (id, rel) = rest.split_once('/').unwrap_or((rest, ""));
    let rel = if rel == "/" { rel } else { rel.strip_suffix('/').unwrap_or(rel) };
    let bad = |s: &str| s.is_empty() || s == "." || s == ".." || s.contains(['\\', '\0']);
    if id.is_empty() || (!rel.is_empty() && rel.split('/').any(bad)) {
        return Err(invalid(p));
    }
    Ok((net, id, rel))
}

/// The storage and the relative path of a virtual path.
fn resolve(p: &str) -> io::Result<(Arc<dyn Fs>, String)> {
    let (net, id, rel) = split_virtual(p)?;
    let fs = if net { store::session(id)? } else { ntfs::get(id)? };
    Ok((fs, rel.to_string()))
}

/// A connection-class error: the session is dead, the next call reconnects.
fn dead(e: &io::Error) -> bool {
    use io::ErrorKind::*;
    matches!(e.kind(), ConnectionReset | ConnectionAborted | BrokenPipe | UnexpectedEof | TimedOut | NotConnected | WouldBlock)
}

fn dropped(who: &Owner, e: &io::Error) {
    if let (Some((id, fs)), true) = (who, dead(e)) {
        store::drop_dead(id, fs);
    }
}

/// Runs `f` on a virtual path's storage, dropping a network session that died; also returns that session.
fn on_owned<T>(p: &str, f: impl FnOnce(&dyn Fs, &str) -> io::Result<T>) -> io::Result<(T, Owner)> {
    let (net, id, _) = split_virtual(p)?;
    let (fs, rel) = resolve(p)?;
    let who: Owner = net.then(|| (id.to_string(), fs.clone()));
    f(&*fs, &rel).inspect_err(|e| dropped(&who, e)).map(|t| (t, who))
}

fn on<T>(p: &str, f: impl FnOnce(&dyn Fs, &str) -> io::Result<T>) -> io::Result<T> {
    on_owned(p, f).map(|v| v.0)
}

/// A name a server listed that is one plain component (a crafted `..` or `a/b` would escape a local target).
fn plain(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', '\0'])
}

fn local_entry(name: String, m: &std::fs::Metadata) -> Entry {
    use std::os::unix::fs::MetadataExt;
    Entry { name, dir: m.is_dir(), size: if m.is_dir() { 0 } else { m.len() }, mtime: m.mtime() }
}

/// A listing to show or scan: names that are not one plain component left out.
pub fn list(p: &str) -> io::Result<Vec<Entry>> {
    list_raw(p).map(|v| v.into_iter().filter(|e| plain(&e.name)).collect())
}

/// Every name a storage lists, as is: the Files job walkers fail on one that is not plain.
pub fn list_raw(p: &str) -> io::Result<Vec<Entry>> {
    if is_virtual(p) {
        return on(p, |fs, rel| fs.list(rel));
    }
    let mut out = Vec::new();
    for e in std::fs::read_dir(p)? {
        let e = e?;
        // A dangling link still lists, by its own metadata.
        let Ok(m) = std::fs::metadata(e.path()).or_else(|_| e.metadata()) else { continue };
        out.push(local_entry(e.file_name().to_string_lossy().into_owned(), &m));
    }
    Ok(out)
}

/// [`Fs::is_root`] of a virtual path; a storage that can't be reached counts as a root (fails closed).
pub fn is_root(p: &str) -> bool {
    match split_virtual(p) {
        Ok((_, _, rel)) if !rel.is_empty() => on(p, |fs, rel| Ok(fs.is_root(rel))).unwrap_or(true),
        _ => true,
    }
}

pub fn stat(p: &str) -> io::Result<Entry> {
    if is_virtual(p) {
        return on(p, |fs, rel| fs.stat(rel));
    }
    let name = p.trim_end_matches('/').rsplit('/').next().unwrap_or("").to_string();
    Ok(local_entry(name, &std::fs::metadata(p)?))
}

struct LocalRead(std::fs::File, u64);

impl ReadAt for LocalRead {
    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<usize> {
        std::os::unix::fs::FileExt::read_at(&self.0, buf, off)
    }
    fn size(&self) -> u64 {
        self.1
    }
}

struct LocalWrite(std::fs::File);

impl WriteSeq for LocalWrite {
    fn write(&mut self, buf: &[u8]) -> io::Result<()> {
        io::Write::write_all(&mut self.0, buf)
    }
    fn finish(self: Box<Self>) -> io::Result<()> {
        Ok(())
    }
}

/// Opens a virtual or local file.
pub fn open(p: &str) -> io::Result<Reader> {
    if is_virtual(p) {
        let (r, who) = on_owned(p, |fs, rel| fs.open(rel))?;
        return Ok(Reader(r, who));
    }
    let f = std::fs::File::open(p)?;
    let size = f.metadata()?.len();
    Ok(Reader(Box::new(LocalRead(f, size)), None))
}

/// A new file (never replaces: `AlreadyExists`).
pub fn create(p: &str, size: u64) -> io::Result<Box<dyn WriteSeq>> {
    if is_virtual(p) {
        let (w, who) = on_owned(p, |fs, rel| fs.create(rel, size))?;
        return Ok(if who.is_some() { Box::new(Guarded(w, who)) } else { w });
    }
    let f = std::fs::OpenOptions::new().write(true).create_new(true).open(p)?;
    Ok(Box::new(LocalWrite(f)))
}

pub fn mkdir(p: &str) -> io::Result<()> {
    if is_virtual(p) {
        return on(p, |fs, rel| fs.mkdir(rel));
    }
    std::fs::create_dir(p)
}

/// Within one storage only, never replacing.
pub fn rename(from: &str, to: &str) -> io::Result<()> {
    match (is_virtual(from), is_virtual(to)) {
        (false, false) => {
            if std::fs::symlink_metadata(to).is_ok() {
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("{to}: already exists")));
            }
            std::fs::rename(from, to)
        }
        (true, true) if storage_of(from) == storage_of(to) => {
            let (_, _, t) = split_virtual(to)?;
            on(from, |fs, rel| fs.rename(rel, t))
        }
        _ => Err(io::Error::new(io::ErrorKind::Unsupported, "a rename stays on one storage")),
    }
}

pub fn remove(p: &str) -> io::Result<()> {
    if is_virtual(p) {
        return on(p, |fs, rel| fs.remove(rel));
    }
    std::fs::remove_file(p)
}

pub fn rmdir(p: &str) -> io::Result<()> {
    if is_virtual(p) {
        return on(p, |fs, rel| fs.rmdir(rel));
    }
    std::fs::remove_dir(p)
}

pub fn free_space(p: &str) -> Option<u64> {
    if is_virtual(p) {
        return on(p, |fs, rel| Ok(fs.free_space(rel))).ok().flatten();
    }
    crate::storage::space(p).map(|(free, _)| free)
}
