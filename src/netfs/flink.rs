//! A paired Dump Forge over FLINK v2 (ps5-dump-forge-flink), Kraken Mount as the requester only:
//! `pair` runs the commit/reveal pairing, `connect` a control session whose RPCs and data lanes
//! reach the peer's files the way Dump Forge's own client (`connect_fs::ConnectRemote`) does.
use std::io;
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use ps5_dump_forge_flink as fl;
use fl::{kind2, Conn, Control, DataHead, Frame, Me, Receiver, Request, Response, Sender, Session, CHUNK, DEAD_AFTER};
use serde_json::{json, Value};

use super::store::Storage;
use super::{Entry, Fs, ReadAt, WriteSeq};

const KEY_DIR: &str = "/data/krakenmount/connect";
const KEY_FILE: &str = "/data/krakenmount/connect/node.key";
/// Dump Forge's FLINK port.
const PORT: u16 = 9883;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// The peer drops a lane silent for `DEAD_AFTER`; an idle one is kept half that (as Dump Forge).
const LANE_IDLE: Duration = Duration::from_secs(6);
const KEPT_LANES: usize = 8;
/// The peer ends a control session silent for `DEAD_AFTER` (12 s), and its handles with it.
const KEEPALIVE: Duration = Duration::from_secs(4);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn other(msg: impl Into<String>) -> io::Error {
    io::Error::other(msg.into())
}

fn bad(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("flink: {why}"))
}

static KEY_LOCK: Mutex<()> = Mutex::new(());

/// Our identity: `node.key` (32 random bytes, made 0600 on first use; a damaged one is an error,
/// never replaced). The key id is Dump Forge's: BLAKE3 of the secret, first 16 bytes, in hex.
fn me() -> io::Result<Me> {
    let _g = lock(&KEY_LOCK);
    let secret = match std::fs::read(KEY_FILE) {
        Ok(b) => <[u8; 32]>::try_from(b.as_slice())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, format!("{KEY_FILE} is not a node key")))?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let mut b = [0u8; 32];
            std::fs::File::open("/dev/urandom").and_then(|mut f| io::Read::read_exact(&mut f, &mut b))?;
            std::fs::create_dir_all(KEY_DIR)?;
            crate::sys::write_atomic(KEY_FILE, format!("{KEY_FILE}.tmp"), &b, Some(0o600), true)?;
            log!("flink: made {KEY_FILE}");
            b
        }
        Err(e) => return Err(e),
    };
    // `chunk_hash` is BLAKE3 in hex. Port 0: we have no listener (the peer's probes of us fail at once).
    Ok(Me { key_id: fl::chunk_hash(&secret)[..32].to_string(), name: "Kraken Mount".into(), platform: "ps5".into(), port: 0 })
}

/// Dump Forge's `is_local`: private and link-local IPv4, 100.64/10, loopback, IPv6 ULA and
/// link-local, an IPv4-mapped IPv6 as its IPv4 (FLINK authenticates, it doesn't encrypt).
fn is_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => {
            let [a, b, ..] = v.octets();
            v.is_private() || v.is_link_local() || v.is_loopback() || (a == 100 && b & 0xC0 == 64)
        }
        IpAddr::V6(v) => match v.to_ipv4_mapped() {
            Some(v4) => is_local(IpAddr::V4(v4)),
            None => {
                let s = v.segments()[0];
                v.is_loopback() || s & 0xFE00 == 0xFC00 || s & 0xFFC0 == 0xFE80
            }
        },
    }
}

/// `host:port` (0 = 9883), local addresses only.
// ponytail: a host name resolves through the blocking resolver, upgrade if names (not IPs) get used.
fn resolve(host: &str, port: u16) -> io::Result<SocketAddr> {
    let port = if port == 0 { PORT } else { port };
    let addr = (host, port).to_socket_addrs()?.next().ok_or_else(|| other(format!("{host}: no address")))?;
    if !is_local(addr.ip()) {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, format!("{} isn't on a local network", addr.ip())));
    }
    Ok(addr)
}

/// The peer's RPC error as the kind its lead names (connect_fs `NOT_FOUND`, `EXISTS`, `REFUSED`, `BUSY`).
fn answered(e: String) -> io::Error {
    use io::ErrorKind as K;
    for (lead, kind) in [("not_found: ", K::NotFound), ("exists: ", K::AlreadyExists), ("refused: ", K::PermissionDenied), ("busy: ", K::ResourceBusy)] {
        if let Some(rest) = e.strip_prefix(lead) {
            return io::Error::new(kind, rest.to_string());
        }
    }
    if e.starts_with("unknown method") {
        return io::Error::new(K::Unsupported, format!("{e}: update Dump Forge on that device"));
    }
    other(e)
}

/// A handshake refusal's code as a sentence (the kind kept).
fn refusal_text(e: io::Error) -> io::Error {
    let why = match fl::refusal(&e) {
        Some(fl::NOT_PAIRED) => "that device doesn't know this console (any more): forget it here and pair again",
        Some(fl::DENIED) => "the pairing was declined on that device",
        Some(fl::TIMED_OUT) => "nobody answered the pairing on that device in time",
        Some(fl::TOO_MANY_ATTEMPTS) => "too many pairing attempts: try again in 10 minutes",
        Some(fl::BUSY) => "that device has too many pairing requests waiting: try again",
        Some(fl::ALREADY_PAIRED) => "that device has this console paired already: forget it there first",
        Some(code) => return io::Error::new(e.kind(), format!("refused: {code}")),
        None => return e,
    };
    io::Error::new(e.kind(), why)
}

/// One control conn: requests one at a time, the peer's pings answered, its requests refused.
struct Ctl {
    tx: Mutex<Sender>,
    rx: Receiver,
    next: u64,
}

impl Ctl {
    /// Outer error: the conn failed; inner: the peer's answer.
    fn call(&mut self, method: &str, body: Value) -> io::Result<Result<Value, String>> {
        self.next += 1;
        let id = self.next;
        lock(&self.tx).send_frame(&Request { id, method: method.into(), body }.frame()?)?;
        loop {
            match self.rx.recv_control(&self.tx)? {
                Control::Response(r) if r.id == id => return Ok(r.result()),
                Control::Response(_) => {}
                // We serve nothing.
                Control::Request(r) => {
                    let no = Response::new(r.id, Err("refused: Kraken Mount serves no files".into()));
                    lock(&self.tx).send_frame(&no.frame()?)?;
                }
            }
        }
    }
}

impl Drop for Ctl {
    fn drop(&mut self) {
        lock(&self.tx).shutdown();
    }
}

/// A control conn to `addr`, keyed with the saved pairing (`key_id`'s `secret`).
fn dial(addr: SocketAddr, key_id: &str, secret: [u8; 32]) -> io::Result<(Ctl, Session)> {
    let mut conn = Conn::new(TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)?, fl::MAX_CONTROL_BODY, DEAD_AFTER)?;
    conn.set_deadline(Some(Instant::now() + fl::HANDSHAKE_WAIT))?;
    let hs = fl::client_handshake(&mut conn, &me()?, &|k: &str| (k == key_id).then_some(secret), None).map_err(refusal_text)?;
    conn.set_deadline(None)?;
    conn.set_max_body(fl::MAX_RPC_BODY);
    let (tx, rx) = conn.split()?;
    Ok((Ctl { tx: Mutex::new(tx), rx, next: 0 }, hs.session))
}

/// A lane's next answer, the peer's pings skipped (as connect_fs `recv_answer`); its `Error` as
/// the error (`transfer_failed: <why>`).
fn recv_answer(conn: &mut Conn) -> io::Result<Frame> {
    loop {
        let f = conn.recv_frame()?;
        match f.kind {
            kind2::PING | kind2::PONG => {}
            fl::kind::ERROR => {
                let v: Value = serde_json::from_slice(&f.body).unwrap_or_default();
                return Err(other(v["code"].as_str().unwrap_or(fl::TRANSFER_FAILED)));
            }
            _ => return Ok(f),
        }
    }
}

/// The peer's own refusal on a lane (the lane itself is fine to blame on nothing else).
fn transfer_failed(e: &io::Error) -> bool {
    e.to_string().starts_with(fl::TRANSFER_FAILED)
}

/// One session with a paired Dump Forge.
struct Inner {
    /// `net://<id>`, for the log.
    id: String,
    addr: SocketAddr,
    key_id: String,
    secret: [u8; 32],
    session: Session,
    ctl: Mutex<Ctl>,
    /// Idle read lanes (a lane carries reads only, or writes only, from its first request).
    lanes: Mutex<Vec<(Conn, Instant)>>,
    /// The control conn failed: every call says NotConnected, so `store` reconnects.
    dead: AtomicBool,
}

impl Inner {
    fn call(&self, method: &str, body: Value) -> io::Result<Value> {
        if self.dead.load(Ordering::SeqCst) {
            return Err(io::Error::new(io::ErrorKind::NotConnected, "the connection to the device was lost"));
        }
        match lock(&self.ctl).call(method, body) {
            Ok(answer) => answer.map_err(answered),
            Err(e) => {
                self.dead.store(true, Ordering::SeqCst);
                log!("flink {} ({}): {method}: {e}", self.id, self.addr);
                Err(e)
            }
        }
    }

    fn path_call(&self, method: &str, rel: &str) -> io::Result<Value> {
        self.call(method, json!({ "path": rel }))
    }

    /// A new data lane under the session (connect_fs `join_lane`, lane 1 as Dump Forge).
    fn join(&self) -> io::Result<Conn> {
        let mut c = Conn::new(TcpStream::connect_timeout(&self.addr, CONNECT_TIMEOUT)?, fl::MAX_BODY, DEAD_AFTER)?;
        fl::client_join(&mut c, &self.session, 1)?;
        Ok(c)
    }

    /// Up to `CHUNK` bytes at `off` of read handle `h` on a kept or new lane (connect_fs
    /// `send_read`/`recv_read`: `Data` head checked, BLAKE3-checked).
    fn read(&self, h: u64, off: u64, len: u64) -> io::Result<Vec<u8>> {
        let kept = {
            let mut l = lock(&self.lanes);
            l.retain(|(_, t)| t.elapsed() < LANE_IDLE);
            l.pop()
        };
        let mut conn = match kept {
            Some((c, _)) => c,
            None => self.join()?,
        };
        let req = Request { id: 0, method: "read".into(), body: json!({ "handle": h, "offset": off, "len": len }) };
        conn.send_frame(&req.frame()?)?;
        let f = recv_answer(&mut conn)?;
        if f.kind != kind2::DATA {
            return Err(bad("wanted Data"));
        }
        let (head, bytes) = fl::parse_data(&f)?;
        if (head.job, head.file, head.offset) != (h, 0, off) || bytes.len() as u64 > len {
            return Err(bad("stray Data"));
        }
        if fl::chunk_hash(bytes) != head.hash {
            return Err(bad("a chunk's hash doesn't match"));
        }
        let bytes = bytes.to_vec();
        let mut l = lock(&self.lanes);
        if l.len() < KEPT_LANES {
            l.push((conn, Instant::now()));
        }
        Ok(bytes)
    }
}

/// Keeps the session up with an `info` every `KEEPALIVE` (a call under way keeps it up itself);
/// ends with the session.
// ponytail: the session stays open while the storage is cached (one conn on the peer), no idle close.
fn keepalive(w: Weak<Inner>) {
    loop {
        std::thread::sleep(KEEPALIVE);
        let Some(i) = w.upgrade() else { return };
        if i.dead.load(Ordering::SeqCst) {
            return;
        }
        let Ok(mut ctl) = i.ctl.try_lock() else { continue };
        if let Err(e) = ctl.call("info", Value::Null) {
            i.dead.store(true, Ordering::SeqCst);
            log!("flink {} ({}): keepalive: {e}", i.id, i.addr);
            return;
        }
    }
}

/// Reconnects with the saved record (`{id: peer key id, secret, platform}`) and the node key.
pub fn connect(s: &Storage) -> io::Result<Arc<dyn Fs>> {
    let id = format!("net://{}", s.id);
    let key_id = s.flink["id"].as_str().unwrap_or_default().to_string();
    let secret = (s.flink["secret"].as_str())
        .and_then(fl::unhex::<32>)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "the pairing record is damaged: pair again"))?;
    let addr = resolve(&s.host, s.port)?;
    let (ctl, session) = dial(addr, &key_id, secret).inspect_err(|e| log!("flink {id} ({addr}): {e}"))?;
    let lanes = Mutex::new(Vec::new());
    let inner = Arc::new(Inner { id, addr, key_id, secret, session, ctl: Mutex::new(ctl), lanes, dead: AtomicBool::new(false) });
    let w = Arc::downgrade(&inner);
    std::thread::Builder::new().name("flink-keep".into()).spawn(move || keepalive(w))?;
    Ok(Arc::new(FlinkFs(inner)))
}

struct FlinkFs(Arc<Inner>);

/// An entry from `stat`/`fs_list` (connect_fs `FsStat`: dir, size, mtime_ns, link).
fn entry(name: &str, v: &Value) -> Entry {
    let mtime = v["mtime_ns"].as_u64().map_or(0, |ns| (ns / 1_000_000_000) as i64);
    Entry { name: name.to_string(), dir: v["dir"].as_bool() == Some(true), size: v["size"].as_u64().unwrap_or(0), mtime }
}

/// A listed entry we can use: not a link (the peer never follows one), a FIFO/device or a non-UTF-8 name.
fn listed(e: &Value) -> Option<Entry> {
    let skip = ["link", "special", "bad_name"].iter().any(|k| e[*k].as_bool() == Some(true));
    Some(entry(e["name"].as_str().filter(|_| !skip)?, e))
}

/// The hidden name a new file is written under, renamed to `rel` once complete: the peer keeps
/// a created file only once renamed (an unrenamed one goes 60 s after its session ends).
fn part_name(rel: &str) -> String {
    match rel.rsplit_once('/') {
        Some((dir, name)) => format!("{dir}/.{name}.kraken-part"),
        None => format!(".{rel}.kraken-part"),
    }
}

impl FlinkFs {
    fn entries(&self, rel: &str) -> io::Result<Vec<Value>> {
        let mut v = self.0.path_call("fs_list", rel)?;
        match v.get_mut("entries").map(Value::take) {
            Some(Value::Array(a)) => Ok(a),
            _ => Err(bad("fs_list gave no entries")),
        }
    }

    /// AlreadyExists when `rel` is there (the peer's create, rename and move refuse it too; asked
    /// first so a copy doesn't fail at its end).
    fn vacant(&self, rel: &str) -> io::Result<()> {
        match self.0.path_call("stat", rel) {
            Ok(_) => Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("{rel} exists"))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }
}

impl Fs for FlinkFs {
    fn list(&self, rel: &str) -> io::Result<Vec<Entry>> {
        Ok(self.entries(rel)?.iter().filter_map(listed).collect())
    }

    fn stat(&self, rel: &str) -> io::Result<Entry> {
        let v = self.0.path_call("stat", rel)?;
        if v["link"].as_bool() == Some(true) {
            return Err(io::Error::new(io::ErrorKind::Unsupported, format!("{rel} is a link")));
        }
        Ok(entry(rel.rsplit('/').next().unwrap_or(""), &v))
    }

    fn open(&self, rel: &str) -> io::Result<Box<dyn ReadAt>> {
        let v = self.0.path_call("read_open", rel)?;
        let handle = v["handle"].as_u64().ok_or_else(|| bad("read_open gave no handle"))?;
        Ok(Box::new(File { fs: self.0.clone(), handle, size: v["size"].as_u64().unwrap_or(0) }))
    }

    // The size is not used: the peer has no preallocation.
    fn create(&self, rel: &str, _size: u64) -> io::Result<Box<dyn WriteSeq>> {
        self.vacant(rel)?;
        let tmp = part_name(rel);
        let v = self.0.path_call("create", &tmp).map_err(|e| match e.kind() {
            // Left by a copy whose session died (the peer drops it 60 s later, or never after a restart).
            io::ErrorKind::AlreadyExists => io::Error::new(e.kind(), format!("{tmp} is left from an earlier copy; delete it and try again")),
            _ => e,
        })?;
        let handle = v["handle"].as_u64().ok_or_else(|| bad("create gave no handle"))?;
        let fs = self.0.clone();
        Ok(Box::new(Writer { fs, handle, tmp, rel: rel.into(), off: 0, buf: Vec::new(), lane: None, sent: None, done: false, last: Instant::now() }))
    }

    fn mkdir(&self, rel: &str) -> io::Result<()> {
        match self.0.path_call("mkdir", rel)?["created"].as_bool() {
            Some(true) => Ok(()),
            _ => Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("{rel} exists"))),
        }
    }

    /// The peer's own Move to (`move_path`; `rename` is only for files this session created). It
    /// may copy across the peer's drives: on a conn of its own, so the shared one never waits.
    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        self.vacant(to)?;
        let (mut ctl, _) = dial(self.0.addr, &self.0.key_id, self.0.secret)?;
        ctl.call("move_path", json!({ "from": from, "to": to, "replace": false }))?.map(drop).map_err(answered)
    }

    /// The peer's own Delete (`delete_path`; `remove` is only for files this session created).
    fn remove(&self, rel: &str) -> io::Result<()> {
        if self.0.path_call("stat", rel)?["dir"].as_bool() == Some(true) {
            return Err(io::Error::new(io::ErrorKind::IsADirectory, format!("{rel} is a folder")));
        }
        self.0.path_call("delete_path", rel).map(drop)
    }

    /// `delete_path` takes a whole folder: only an empty one is handed to it.
    // ponytail: listed, then deleted: a file put in between goes too.
    fn rmdir(&self, rel: &str) -> io::Result<()> {
        if !self.entries(rel)?.is_empty() {
            return Err(io::Error::new(io::ErrorKind::DirectoryNotEmpty, format!("{rel} is not empty")));
        }
        self.0.path_call("delete_path", rel).map(drop)
    }

    fn free_space(&self, rel: &str) -> Option<u64> {
        self.0.path_call("free", rel).ok()?["free"].as_u64()
    }
}

/// A peer file open for reading (`read_open`'s handle, closed on drop).
struct File {
    fs: Arc<Inner>,
    handle: u64,
    size: u64,
}

impl ReadAt for File {
    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<usize> {
        let len = (buf.len() as u64).min(CHUNK).min(self.size.saturating_sub(off));
        if len == 0 {
            return Ok(0);
        }
        let got = match self.fs.read(self.handle, off, len) {
            // A kept lane the peer closed meanwhile: once more on another (as Dump Forge).
            Err(e) if !transfer_failed(&e) => self.fs.read(self.handle, off, len)?,
            r => r?,
        };
        buf[..got.len()].copy_from_slice(&got);
        Ok(got.len())
    }

    fn size(&self) -> u64 {
        self.size
    }
}

impl Drop for File {
    fn drop(&mut self) {
        let _ = self.fs.call("read_close", json!({ "handle": self.handle }));
    }
}

/// A new peer file: `CHUNK` writes on one write lane, one in flight (connect_fs `send_write`/
/// `recv_written`), then sync, close and the rename to its name; removed when dropped unfinished.
// ponytail: no `reattach` when the session drops mid-file (Dump Forge resumes), the copy fails instead.
struct Writer {
    fs: Arc<Inner>,
    handle: u64,
    tmp: String,
    rel: String,
    off: u64,
    buf: Vec<u8>,
    lane: Option<Conn>,
    /// The offset of the write sent and not yet confirmed.
    sent: Option<u64>,
    done: bool,
    /// The last write sent: the peer drops a lane silent for 12 s, so a slow source joins a fresh one.
    last: Instant,
}

/// The `DataOk` of the write at `off` of `handle`, if one is in flight.
fn confirm(lane: &mut Conn, handle: u64, sent: Option<u64>) -> io::Result<()> {
    let Some(off) = sent else { return Ok(()) };
    let f = recv_answer(lane)?;
    let ok = (f.kind == kind2::DATA_OK).then(|| serde_json::from_slice::<fl::DataOk>(&f.body).ok()).flatten();
    match ok {
        Some(ok) if (ok.job, ok.file, ok.offset) == (handle, 0, off) => Ok(()),
        _ => Err(bad("wanted the write's DataOk")),
    }
}

impl Writer {
    /// `buf` sent as the next write, the one before it confirmed first.
    fn send(&mut self) -> io::Result<()> {
        let lane = match self.lane.as_mut() {
            Some(l) => l,
            None => self.lane.insert(self.fs.join()?),
        };
        confirm(lane, self.handle, self.sent.take())?;
        let lane = if self.last.elapsed() >= LANE_IDLE { self.lane.insert(self.fs.join()?) } else { lane };
        let body = json!({ "handle": self.handle, "offset": self.off, "len": self.buf.len() });
        lane.send_frame(&Request { id: 0, method: "write".into(), body }.frame()?)?;
        let head = DataHead { job: self.handle, file: 0, offset: self.off, hash: fl::chunk_hash(&self.buf), stat: None };
        lane.send_data(&head, &self.buf)?;
        self.sent = Some(self.off);
        self.last = Instant::now();
        self.off += self.buf.len() as u64;
        self.buf.clear();
        Ok(())
    }
}

impl WriteSeq for Writer {
    fn write(&mut self, mut data: &[u8]) -> io::Result<()> {
        while !data.is_empty() {
            let n = (CHUNK as usize - self.buf.len()).min(data.len());
            self.buf.extend_from_slice(&data[..n]);
            data = &data[n..];
            if self.buf.len() == CHUNK as usize {
                self.send()?;
            }
        }
        Ok(())
    }

    fn finish(mut self: Box<Self>) -> io::Result<()> {
        if !self.buf.is_empty() {
            self.send()?;
        }
        if let Some(lane) = self.lane.as_mut() {
            confirm(lane, self.handle, self.sent.take())?;
        }
        self.lane = None;
        let h = json!({ "handle": self.handle });
        self.fs.call("sync", h.clone())?;
        self.fs.call("close", h)?;
        match self.fs.call("rename", json!({ "from": self.tmp, "to": self.rel })) {
            // Renamed, the folder's sync failed after it: the file is in place.
            Err(e) if e.to_string().starts_with("unsynced: ") => log!("flink {}: {}: {e}", self.fs.id, self.rel),
            r => drop(r?),
        }
        self.done = true;
        Ok(())
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        if !self.done {
            self.lane = None;
            // The peer removes an open or closed file this session created.
            let _ = self.fs.path_call("remove", &self.tmp);
        }
    }
}

// ---- Pairing: one at a time, its state for GET /api/network ----

#[derive(Default)]
struct Pairing {
    address: String,
    check: Option<String>,
    state: &'static str,
    error: Option<String>,
    id: Option<String>,
    /// Shut by `cancel_pair`.
    stream: Option<TcpStream>,
    /// Which `pair` call this is: an old thread still connecting after Cancel never touches a newer one.
    gen: u64,
}

static GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn mine(p: &mut Option<Pairing>, gen: u64) -> Option<&mut Pairing> {
    p.as_mut().filter(|p| p.gen == gen)
}

static PAIRING: Mutex<Option<Pairing>> = Mutex::new(None);

fn running(p: &Option<Pairing>) -> bool {
    p.as_ref().is_some_and(|p| matches!(p.state, "connecting" | "waiting"))
}

/// Asks the Dump Forge at `host:port` (0 = 9883) to pair, on thread "pair"; its user approves
/// there while `pairing_json` shows the check number to compare.
pub fn pair(host: &str, port: u16) -> Result<(), (u16, String)> {
    let host = host.trim().to_string();
    if host.is_empty() || host.contains(|c: char| c.is_whitespace() || c == '/') {
        return Err((400, "bad address".into()));
    }
    if let Some(ip) = host.parse::<IpAddr>().ok().filter(|ip| !is_local(*ip)) {
        return Err((400, format!("{ip} isn't on a local network")));
    }
    let port = if port == 0 { PORT } else { port };
    // Refused before the peer saves anything: a pairing we couldn't keep would block every retry (already_paired).
    if !super::store::can_pair(&host, port) {
        return Err((409, "at most 9 storages: forget one first".into()));
    }
    let mut p = lock(&PAIRING);
    if running(&p) {
        return Err((409, "a pairing is running".into()));
    }
    let gen = GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    *p = Some(Pairing { address: format!("{host}:{port}"), state: "connecting", gen, ..Default::default() });
    drop(p);
    let spawned = std::thread::Builder::new().name("pair".into()).spawn(move || {
        let r = pair_now(&host, port, gen);
        let mut p = lock(&PAIRING);
        let Some(p) = mine(&mut p, gen) else { return };
        p.stream = None;
        // A pairing done as Cancel came is saved on both sides: it says done.
        if p.state == "cancelled" && r.is_err() {
            return;
        }
        match r {
            Ok(id) => (p.state, p.id) = ("done", Some(id)),
            Err(e) => {
                log!("flink: pairing with {}: {e}", p.address);
                p.state = if fl::refusal(&e) == Some(fl::DENIED) { "denied" } else { "failed" };
                p.error = Some(refusal_text(e).to_string());
            }
        }
    });
    spawned.map(drop).map_err(|e| {
        lock(&PAIRING).take();
        (500, format!("can't start the pairing: {e}"))
    })
}

/// Dump Forge's `pair_now`: the handshake (the check number shown once known), then one request
/// the peer answers once it has saved the pairing; then our record.
fn pair_now(host: &str, port: u16, gen: u64) -> io::Result<String> {
    let addr = resolve(host, port)?;
    let stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)?;
    match mine(&mut lock(&PAIRING), gen) {
        Some(p) if p.state == "connecting" => p.stream = Some(stream.try_clone()?),
        _ => return Err(other("cancelled")),
    }
    let mut conn = Conn::new(stream, fl::MAX_CONTROL_BODY, DEAD_AFTER)?;
    // The peer times its user out at PAIR_WAIT (60 s) and says so; this bounds a silent one.
    conn.set_deadline(Some(Instant::now() + fl::PAIR_WAIT + Duration::from_secs(5)))?;
    let mut on_check = |check: &str| {
        if let Some(p) = mine(&mut lock(&PAIRING), gen).filter(|p| p.state == "connecting") {
            (p.check, p.state) = (Some(check.to_string()), "waiting");
        }
    };
    let hs = fl::client_handshake(&mut conn, &me()?, &|_: &str| None, Some(&mut on_check))?;
    let secret = hs.new_secret.ok_or_else(|| other("the device did not pair"))?;
    conn.set_deadline(None)?;
    conn.set_max_body(fl::MAX_RPC_BODY);
    let (tx, rx) = conn.split()?;
    Ctl { tx: Mutex::new(tx), rx, next: 0 }.call("info", Value::Null)?.map_err(answered)?;
    let record = json!({ "id": hs.peer.key_id, "secret": fl::hex(&secret), "platform": hs.peer.platform });
    // An empty peer name falls back to the host there, which may be longer than a storage name.
    let name: String = hs.peer.name.chars().filter(|c| !c.is_control()).collect();
    let name = if name.trim().is_empty() { host.chars().take(40).collect() } else { name };
    let id = super::store::add_paired(&name, host, port, record).map_err(|(_, e)| other(e))?;
    log!("flink: paired with {} ({addr}) as net://{id}", hs.peer.name);
    Ok(id)
}

pub fn cancel_pair() {
    let mut p = lock(&PAIRING);
    if running(&p) {
        if let Some(p) = p.as_mut() {
            p.state = "cancelled";
            if let Some(s) = p.stream.take() {
                let _ = s.shutdown(std::net::Shutdown::Both);
            }
        }
    }
}

pub fn pairing_json() -> Value {
    lock(&PAIRING).as_ref().map_or(Value::Null, |p| {
        json!({ "address": p.address, "check": p.check, "state": p.state, "error": p.error, "id": p.id })
    })
}
