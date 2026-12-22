//! The files a PS4 package install leaves behind, built from plain values (no file I/O): `app.json`, `app.pbm`, `app.xml`,
//! `pfs.pbm`, `d0.pdb`, the patch variants and the license `.rif`/`.idx`. Who writes them where: DESIGN.md "PS4 fake install".
//!
//! Port of ps4mount `src/build.c` (plus `sha256`/`crc32c` of `src/crypto.c` and the param.sfo parser and id checks of `src/pkg.c`),
//! https://github.com/gasb07/ps4mount at d6e444c. Copyright (C) 2026 gasb07. SPDX-License-Identifier: GPL-3.0-or-later.
//! The two `ps4fake/pdb_*_template.bin` files are ps4mount's `tools/` templates.
//!
//! ps4mount took the formats from real installs on FW 13.20. The output is byte-identical to ps4mount's on the host (the
//! test below).

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

const BLK: u64 = 0x10000;
/// A package (or PlayGo inner image) past this is refused: its block bitmap alone would be megabytes.
const MAX_SIZE: u64 = 1 << 40;
/// `app.pbm` of a game and `patch.pbm` of an update (`app_pbm`'s `kind`).
pub const PBM_APP: u32 = 0x11;
pub const PBM_PATCH: u32 = 0x31;
/// `license.dat` and one license slot of a `.rif`.
pub const RIF_SLOT: usize = 0x400;
const IDX_HEAD: usize = 0x20;
const IDX_ENTRY: usize = 0x30;
const PDB_APP: &[u8] = include_bytes!("ps4fake/pdb_app_template.bin");
const PDB_PATCH: &[u8] = include_bytes!("ps4fake/pdb_patch_template.bin");

/// `s` matches `pat`: `A` an uppercase letter, `9` a digit, `X` a letter or digit, anything else itself (ps4mount `id_like`).
/// ps4mount registers no package whose param.sfo ids fail this (TITLE_ID `AAAA99999`, CONTENT_ID as `CONTENT_ID`,
/// APP_VER/VERSION `99.99`): it reports that a damaged param.sfo powered a console off.
pub fn id_like(s: &str, pat: &str) -> bool {
    s.len() == pat.len() && s.bytes().zip(pat.bytes()).all(|(c, p)| match p {
        b'A' => c.is_ascii_uppercase(),
        b'9' => c.is_ascii_digit(),
        b'X' => c.is_ascii_uppercase() || c.is_ascii_digit(),
        _ => c == p,
    })
}

pub const CONTENT_ID: &str = "AA9999-AAAA99999_00-XXXXXXXXXXXXXXXX";

/// A param.sfo's entries as (key, string value; None for an integer). None when an offset or length leaves the
/// file (ps4mount `sfo_parse`).
fn sfo_items(d: &[u8]) -> Option<Vec<(&[u8], Option<&[u8]>)>> {
    let le32 = |at: usize| d.get(at..at + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap()) as usize);
    if d.len() < 20 || &d[..4] != b"\0PSF" {
        return None;
    }
    let (keys, values, count) = (le32(8)?, le32(12)?, le32(16)?);
    // Every entry is checked: a count the file cannot hold is damage, not a cap.
    if count > (d.len() - 20) / 16 {
        return None;
    }
    let cstr = |b: &'_ [u8]| b.iter().position(|&c| c == 0).unwrap_or(b.len());
    let mut out = Vec::new();
    for e in (0..count).map(|i| 20 + i * 16) {
        let (fmt, len) = (u16::from_le_bytes(d.get(e + 2..e + 4)?.try_into().unwrap()), le32(e + 4)?);
        let key = d.get(keys.checked_add(u16::from_le_bytes([d[e], d[e + 1]]) as usize)?..).filter(|k| !k.is_empty())?;
        let value = d.get(values.checked_add(le32(e + 12)?)?..)?.get(..if fmt == 0x404 { 4 } else { len })?;
        out.push((&key[..cstr(key)], (fmt != 0x404).then(|| &value[..cstr(value)])));
    }
    Some(out)
}

/// The id fields the system parses, checked before anything is written or registered (ps4mount `sfo_check`, which
/// reports that a damaged param.sfo powered a console off): TITLE_ID and CONTENT_ID well formed and the package
/// header's, APP_VER and VERSION `99.99` when present, every add-on service id blank or `AA9999-AAAA99999_00`.
/// Ok: APP_VER, "01.00" when absent (ps4mount `place_files`). Err: the first bad field.
pub fn sfo_check(sfo: &[u8], pkg: &Pkg) -> Result<String, String> {
    let items = sfo_items(sfo).ok_or("param.sfo is damaged")?;
    fn text(v: Option<&[u8]>) -> Option<&str> {
        v.and_then(|b| core::str::from_utf8(b).ok())
    }
    let get = |key: &str| items.iter().find(|(k, _)| *k == key.as_bytes()).map(|(_, v)| text(*v));
    for (key, pat, want) in [("TITLE_ID", "AAAA99999", Some(pkg.title_id())), ("CONTENT_ID", CONTENT_ID, Some(pkg.content_id())),
        ("APP_VER", "99.99", None), ("VERSION", "99.99", None)] {
        match get(key) {
            None if want.is_none() => {}
            None => return Err(format!("{key} is missing")),
            Some(v) if !v.is_some_and(|v| id_like(v, pat)) => return Err(format!("{key} is malformed")),
            Some(v) if want.is_some() && v != want => return Err(format!("{key} is not the package header's")),
            Some(_) => {}
        }
    }
    for (key, v) in &items {
        if key.starts_with(b"SERVICE_ID_ADDCONT_ADD_") && !text(*v).is_some_and(|v| v.is_empty() || id_like(v, "AA9999-AAAA99999_00")) {
            return Err(format!("{} is malformed", String::from_utf8_lossy(key)));
        }
    }
    Ok(get("APP_VER").flatten().unwrap_or("01.00").into())
}

/// What the builders need of a PS4 package header. Only `new`/`parse` make one, so the content id is safe in a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pkg {
    content_id: String,
    pkg_size: u64,
    pfs_offset: u64,
    pfs_size: u64,
    digest: [u8; 32],
}

impl Pkg {
    /// None for a content id that is not `CONTENT_ID`-shaped or sizes that do not fit each other.
    pub fn new(content_id: &str, pkg_size: u64, pfs_offset: u64, pfs_size: u64, digest: [u8; 32]) -> Option<Pkg> {
        let fits = pkg_size <= MAX_SIZE && pfs_offset.checked_add(pfs_size).is_some_and(|end| end <= pkg_size);
        (id_like(content_id, CONTENT_ID) && fits).then(|| Pkg { content_id: content_id.into(), pkg_size, pfs_offset, pfs_size, digest })
    }

    /// From the first 0x1000 bytes of the file (ps4mount `pkg_open`). The caller compares `pkg_size` with the file's length.
    pub fn parse(head: &[u8]) -> Option<Pkg> {
        if head.len() < 0x1000 || &head[..4] != b"\x7FCNT" {
            return None;
        }
        let be64 = |at: usize| u64::from_be_bytes(head[at..at + 8].try_into().unwrap());
        let cid = core::str::from_utf8(&head[0x40..0x64]).ok()?;
        Pkg::new(cid, be64(0x430), be64(0x410), be64(0x418), head[0xfe0..0x1000].try_into().unwrap())
    }

    pub fn content_id(&self) -> &str {
        &self.content_id
    }

    pub fn title_id(&self) -> &str {
        &self.content_id[7..16]
    }

    pub fn pkg_size(&self) -> u64 {
        self.pkg_size
    }
}

/// The update side of a title (ps4mount `patch_ref_t`): `ver` its APP_VER, `url` its path, `json` its `app_json`.
pub struct Patch<'a> {
    pub pkg: &'a Pkg,
    pub playgo: &'a [u8],
    pub ver: &'a str,
    pub url: &'a str,
    pub json: &'a [u8],
}

fn le16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn le32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn le64(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

fn put(b: &mut [u8], at: usize, v: &[u8]) {
    b[at..at + v.len()].copy_from_slice(v);
}

fn blocks(size: u64) -> u64 {
    size.div_ceil(BLK)
}

/// `app.json` (and `patch.json`); `url` is the package path as the console sees it.
pub fn app_json(pkg: &Pkg, url: &str) -> Vec<u8> {
    let digest: String = pkg.digest.iter().map(|b| format!("{b:02X}")).collect();
    let mut esc = String::new();
    for c in url.chars() {
        if (c as u32) < 0x20 {
            esc += &format!("\\u{:04x}", c as u32);
            continue;
        }
        if matches!(c, '/' | '"' | '\\') {
            esc.push('\\');
        }
        esc.push(c);
    }
    let size = pkg.pkg_size;
    format!("{{\"numberOfSplitFiles\":1,\"originalFileSize\":{size},\"packageDigest\":\"{digest}\",\
        \"pieces\":[{{\"fileOffset\":0,\"fileSize\":{size},\"url\":\"{esc}\"}}]}}").into_bytes()
}

/// `nbits` set bits, most significant first.
fn put_bitmap(out: &mut Vec<u8>, nbits: u64) {
    out.resize(out.len() + nbits.div_ceil(8) as usize, 0xff);
    if nbits % 8 != 0 {
        *out.last_mut().unwrap() = 0xff << (8 - nbits % 8);
    }
}

fn put_sha_trailer(out: &mut Vec<u8>) {
    let h = sha256(out);
    out.extend_from_slice(&h);
}

/// `app.pbm` / `patch.pbm` (the `.backup` is the same bytes); `kind` is `PBM_APP` or `PBM_PATCH`.
pub fn app_pbm(pkg: &Pkg, app_ver: &str, kind: u32) -> Vec<u8> {
    let nblk = blocks(pkg.pkg_size);
    let mut hdr = [0u8; 0x100];
    put(&mut hdr, 0, b"pdbm");
    put(&mut hdr, 4, pkg.title_id().as_bytes());
    let ver = app_ver.as_bytes();
    put(&mut hdr, 0x0e, &ver[..ver.len().min(5)]);
    put(&mut hdr, 0x14, &0x990u32.to_le_bytes());
    put(&mut hdr, 0x18, &0x10000u32.to_le_bytes());
    put(&mut hdr, 0x1e, &kind.to_le_bytes());
    put(&mut hdr, 0x22, &nblk.to_le_bytes());
    put(&mut hdr, 0x60, &pkg.digest);
    put(&mut hdr, 0xa0, &1u32.to_le_bytes());
    put(&mut hdr, 0xa8, &0x100u32.to_le_bytes());
    put(&mut hdr, 0xac, &(nblk.div_ceil(8) as u32).to_le_bytes());
    let mut out = hdr.to_vec();
    put_bitmap(&mut out, nblk);
    put_sha_trailer(&mut out);
    out
}

/// A table of playgo-chunk.dat: (offset, size) pair `idx` at 0xC0 (4 scenario attrs, 5 scenario chunks, 7 inner mchunk attrs).
fn playgo_table(pg: &[u8], idx: usize) -> Option<&[u8]> {
    if pg.len() < 0x100 || &pg[..4] != b"plgo" {
        return None;
    }
    let (off, size) = (le32(pg, 0xc0 + idx * 8)? as usize, le32(pg, 0xc4 + idx * 8)? as usize);
    pg.get(off..off.checked_add(size)?)
}

pub fn playgo_chunk_count(pg: &[u8]) -> u16 {
    le16(pg, 0x0a).filter(|_| pg.len() >= 0x10).unwrap_or(1)
}

/// `app.xml` / `patch.xml` from the package's playgo-chunk.dat; None when that is unusable.
pub fn app_xml(pg: &[u8]) -> Option<Vec<u8>> {
    let (scen, list) = (playgo_table(pg, 4)?, playgo_table(pg, 5)?);
    let (chunks, scenarios) = (playgo_chunk_count(pg), le16(pg, 0x0e)? as usize);
    let mut s = format!("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<psproject fmt=\"playgo-status\" version=\"1000\">\
        <chunk_status chunk_count=\"{chunks}\"><chunks language_mask=\"18446744073709551615\">");
    for i in 0..chunks {
        s += &format!("<chunk id=\"{i}\" locus=\"3\" req_locus=\"3\"/>");
    }
    s += "</chunks><scenarios>";
    for a in scen.chunks_exact(32).take(scenarios) {
        let (first, count) = (le32(a, 0x10)? as usize / 2, le16(a, 0x16)? as usize);
        s += "<scenario>";
        for (i, id) in (first..first + count).map_while(|n| le16(list, n * 2)).enumerate() {
            s += &format!("{}{id}", if i > 0 { " " } else { "" });
        }
        s += "</scenario>";
        // Scenarios all read one id table, so a crafted file could grow this to GiBs.
        if s.len() > 8 << 20 {
            return None;
        }
    }
    s += "</scenarios></chunk_status></psproject>";
    Some(s.into_bytes())
}

/// Total size of the inner image's mchunks; None when the table is missing, empty or absurd.
fn playgo_inner_size(pg: &[u8]) -> Option<u64> {
    let total = playgo_table(pg, 7)?.chunks_exact(16).try_fold(0u64, |t, e| t.checked_add(le64(e, 8)?))?;
    (total != 0 && total <= MAX_SIZE).then_some(total)
}

/// `/system_data/playgo/<TID>/pfs.pbm` (the `.backup` is the same bytes); None when a playgo-chunk.dat is unusable.
pub fn pfs_pbm(pkg: &Pkg, pg: &[u8], patch: Option<&Patch>) -> Option<Vec<u8>> {
    let mut hdr = [0u8; 0x100];
    put(&mut hdr, 0, b"ppbm");
    put(&mut hdr, 4, pkg.title_id().as_bytes());
    if let Some(p) = patch {
        put(&mut hdr, 0x0e, &p.ver.as_bytes()[..p.ver.len().min(5)]);
    }
    put(&mut hdr, 0x14, &[0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x01, 0x02, 0x00, 0x00, 0x00]);
    let sides: Vec<(&Pkg, &[u8])> = core::iter::once((pkg, pg)).chain(patch.map(|p| (p.pkg, p.playgo))).collect();
    let mut bits = Vec::new();
    for (i, (pk, playgo)) in sides.iter().enumerate() {
        let b = [blocks(pk.pfs_size), blocks(playgo_inner_size(playgo)?)];
        let h = 0x22 + i * 0x20;
        put(&mut hdr, h, &blocks(pk.pkg_size).to_le_bytes());
        put(&mut hdr, h + 8, &(pk.pfs_offset / BLK).to_le_bytes());
        put(&mut hdr, h + 16, &b[0].to_le_bytes());
        put(&mut hdr, h + 24, &b[1].to_le_bytes());
        bits.extend(b);
    }
    // the last patch count is 48-bit: the app digest starts right after it
    for (i, (pk, _)) in sides.iter().enumerate() {
        put(&mut hdr, 0x60 + i * 0x20, &pk.digest);
    }
    let mut off = 0x100usize;
    for (i, b) in bits.iter().enumerate() {
        let n = b.div_ceil(8) as usize;
        put(&mut hdr, 0xc0 + i * 16, &1u64.to_le_bytes());
        put(&mut hdr, 0xc8 + i * 16, &(off as u32).to_le_bytes());
        put(&mut hdr, 0xcc + i * 16, &(n as u32).to_le_bytes());
        off = (off + n).next_multiple_of(16);
    }
    let mut out = hdr.to_vec();
    for b in bits {
        put_bitmap(&mut out, b);
        out.resize(out.len().next_multiple_of(16), 0);
    }
    put_sha_trailer(&mut out);
    Some(out)
}

/// The template's record list with `ov` (key, data) replacing records, then a CRC32C trailer.
fn pdb_from_template(t: &[u8], ov: &[(u32, &[u8])]) -> Vec<u8> {
    let mut out = t[..4].to_vec();
    let mut off = 4;
    while off + 12 <= t.len() - 4 {
        let (key, l) = (le32(t, off).unwrap(), le32(t, off + 4).unwrap() as usize);
        let data = ov.iter().rev().find(|o| o.0 == key).map_or(&t[off + 12..off + 12 + l], |o| o.1);
        out.extend_from_slice(&key.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(data);
        off += 12 + l;
    }
    let crc = crc32c(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    out
}

/// "01.04" -> 0x0104 (both parts read as hex, as ps4mount's `ver_int`).
fn ver_int(ver: &str) -> [u8; 4] {
    let hex = |s: Option<&str>| {
        let s = s.unwrap_or("");
        u32::from_str_radix(&s[..s.bytes().take_while(u8::is_ascii_hexdigit).count().min(8)], 16).unwrap_or(0)
    };
    (hex(Some(ver)) << 8 | hex(ver.get(3..))).to_le_bytes()
}

/// Every chunk at locus 3 (on disk): the loci bytes and the (chunk, locus) list.
fn chunk_lists(pg: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let chunks = playgo_chunk_count(pg);
    (vec![3; chunks as usize], (0..chunks).flat_map(|i| [i.to_le_bytes(), 3u16.to_le_bytes()].concat()).collect())
}

/// `/user/playgo/app/<CID>/00/d0.pdb` (d1.pdb is the same bytes). `ver` is the effective APP_VER (the update's when
/// there is one), `url` the game package path, `app_json` its `app_json`.
pub fn pdb(pkg: &Pkg, ver: &str, url: &str, app_json: &[u8], pg: &[u8], patch: Option<&Patch>) -> Vec<u8> {
    let (loci, list) = chunk_lists(pg);
    let size = (pkg.pkg_size + patch.map_or(0, |p| p.pkg.pkg_size)).to_le_bytes();
    let vi = ver_int(ver);
    pdb_from_template(PDB_APP, &[
        (0xf4241, pkg.content_id.as_bytes()),
        (0xf424d, b""), (0xf4260, b""),
        (0xf430b, &loci), (0xf430c, &list),
        (0xf42a6, url.as_bytes()), (0xf42a7, app_json),
        (0xf42a9, patch.map_or(b"", |p| p.url.as_bytes())), (0xf42aa, patch.map_or(b"", |p| p.json)),
        (0xf42ab, ver.as_bytes()), (0xf42bb, &vi),
        (0xf4246, &size), (0xf4247, &size), (0xf4248, &size), (0xf4249, &size),
    ])
}

/// `/user/playgo/patch/<CID>/00/00.00/d0.pdb` (d1.pdb is the same bytes).
pub fn patch_pdb(patch: &Patch) -> Vec<u8> {
    let (loci, _) = chunk_lists(patch.playgo);
    let size = patch.pkg.pkg_size.to_le_bytes();
    let base_ref = format!("0000000000000000-{}", patch.pkg.content_id);
    pdb_from_template(PDB_PATCH, &[
        (0xf4241, patch.pkg.content_id.as_bytes()),
        (0xf424d, b""),
        (0xf430b, &loci),
        (0xf42a6, patch.url.as_bytes()), (0xf42a7, patch.json),
        (0xf42ab, patch.ver.as_bytes()), (0xf42ba, patch.ver.as_bytes()),
        (0xf4246, &size), (0xf4247, &size), (0xf4248, &size), (0xf4249, &size),
        (0xf431b, base_ref.as_bytes()),
    ])
}

/// `/user/license/fake<CID[:19]>.rif` and `.idx`: the current files (`old`, when both exist) with the slot of the
/// package's content id added or replaced. One pair holds the game and its add-ons, a 0x400 header then one slot each.
pub fn license(old: Option<(&[u8], &[u8])>, pkg: &Pkg, license_dat: &[u8; RIF_SLOT]) -> (Vec<u8>, Vec<u8>) {
    let (prefix, label) = (&pkg.content_id.as_bytes()[..19], &pkg.content_id.as_bytes()[20..]);
    // The old files count only when they are this prefix's and hold every slot they list.
    let (old_rif, old_idx, count) = old.and_then(|(r, x)| {
        let count = le32(x, 4)? as usize;
        let whole = r.len() / RIF_SLOT > count && x.len().saturating_sub(IDX_HEAD) / IDX_ENTRY >= count;
        (r.len() >= RIF_SLOT && x.len() >= IDX_HEAD && &r[..4] == b"rifa" && &x[..4] == b"ridx" && &r[4..23] == prefix && whole)
            .then_some((r, x, count))
    }).unwrap_or((&[], &[], 0));
    let old_label = |i: usize| &old_idx[IDX_HEAD + i * IDX_ENTRY..][..16];
    let slot = (0..count).find(|&i| old_label(i) == label).unwrap_or(count);
    let total = count.max(slot + 1);

    let mut rif = vec![0u8; RIF_SLOT];
    put(&mut rif, 0, b"rifa");
    put(&mut rif, 4, prefix);
    let mut idx = vec![0u8; IDX_HEAD];
    put(&mut idx, 0, b"ridx");
    put(&mut idx, 4, &(total as u32).to_le_bytes());
    idx[8] = 1;
    put(&mut idx, 9, prefix);
    for i in 0..total {
        rif.extend_from_slice(if i == slot { license_dat } else { &old_rif[RIF_SLOT * (i + 1)..][..RIF_SLOT] });
        let mut e = [0u8; IDX_ENTRY];
        put(&mut e, 0, if i == slot { label } else { old_label(i) });
        put(&mut e, 0x10, &((RIF_SLOT * (i + 1)) as u64).to_le_bytes());
        put(&mut e, 0x18, &(RIF_SLOT as u64).to_le_bytes());
        e[0x20] = 1;
        idx.extend_from_slice(&e);
    }
    (rif, idx)
}

/// CRC-32C (Castagnoli, reflected 0x82F63B78).
fn crc32c(data: &[u8]) -> u32 {
    !data.iter().fold(!0u32, |mut crc, &b| {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0x82f6_3b78 & 0u32.wrapping_sub(crc & 1));
        }
        crc
    })
}

/// SHA-256 (FIPS 180-4), written out because the crate takes no dependencies.
fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98, 0x12835b01,
        0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc,
        0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147,
        0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116, 0x1e376c08,
        0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208,
        0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    let mut msg = data.to_vec();
    msg.push(0x80);
    msg.resize((msg.len() + 8).next_multiple_of(64) - 8, 0);
    msg.extend_from_slice(&(data.len() as u64 * 8).to_be_bytes());
    for block in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, c) in block.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes(c.try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let t1 = hh.wrapping_add(s1).wrapping_add((e & f) ^ (!e & g)).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let t2 = s0.wrapping_add((a & b) ^ (a & c) ^ (b & c));
            (hh, g, f, e, d, c, b, a) = (g, f, e, d.wrapping_add(t1), c, b, a, t1.wrapping_add(t2));
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *x = x.wrapping_add(y);
        }
    }
    let mut out = [0u8; 32];
    for (o, x) in out.chunks_exact_mut(4).zip(h) {
        o.copy_from_slice(&x.to_be_bytes());
    }
    out
}

/// HMAC-SHA256 with a key of at most 64 bytes (all callers here pass 32).
fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let (mut ipad, mut opad) = ([0x36u8; 64], [0x5Cu8; 64]);
    for (i, k) in key.iter().enumerate() {
        ipad[i] ^= k;
        opad[i] ^= k;
    }
    let inner = sha256(&[&ipad[..], msg].concat());
    sha256(&[&opad[..], &inner].concat())
}

/// Whether a PS4 package's outer PFS superblock `sb` (>= 0x5A0 bytes at the image offset) is signed with the key of the
/// all-zero passcode, i.e. fake-signed. `flags` is the image table's flags (be64 at 0x408). Port of ps5upload-fpkg
/// `ps4_pkg.rs` `package_key` + `outer_keys` (signature_ok), which refuses other passcodes the same way.
pub fn zero_passcode_signed(content_id: &str, flags: u64, sb: &[u8]) -> bool {
    const NEW_CRYPT: u64 = 0x2000_0000_0000_0000;
    const SEED_AT: usize = 0x370;
    const ICV_AT: usize = 0x380;
    const ICV_REGION: usize = 0x5A0;
    if sb.len() < ICV_REGION {
        return false;
    }
    let mut cid = [0u8; 48];
    let n = content_id.len().min(48);
    cid[..n].copy_from_slice(&content_id.as_bytes()[..n]);
    let ekpfs = sha256(&[&sha256(&1u32.to_be_bytes())[..], &sha256(&cid), b"00000000000000000000000000000000"].concat());
    let seed = &sb[SEED_AT..SEED_AT + 16];
    let base = if flags & NEW_CRYPT != 0 { hmac_sha256(&ekpfs, seed) } else { ekpfs };
    let sign = hmac_sha256(&base, &[&2u32.to_le_bytes()[..], seed].concat());
    let mut region = sb[..ICV_REGION].to_vec();
    region[ICV_AT..ICV_AT + 32].fill(0);
    hmac_sha256(&sign, &region)[..] == sb[ICV_AT..ICV_AT + 32]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unhex(s: &str) -> [u8; 32] {
        core::array::from_fn(|i| u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).unwrap())
    }

    /// Expected bytes: ps4mount's own build.c (d6e444c) compiled on the host and run on the Moving Out 2 (CUSA34285) game
    /// and update packages; the `in_*` files are their playgo-chunk.dat entries and a synthetic license.dat (1024 bytes,
    /// `(i * 31 + 7) & 255`; the harness was fed it in place of the game's, so no real license is in the repo).
    #[test]
    fn matches_ps4mount() {
        macro_rules! fx {
            ($n:literal) => {
                &include_bytes!(concat!("ps4fake/test/", $n))[..]
            };
        }
        let cid = "UP4064-CUSA34285_00-MOVINGOUT2000000";
        let dir = "/data/homebrew/Moving Out 2 Deluxe Edition/Moving Out 2_CUSA34285_";
        let (url, purl) = (format!("{dir}Game_v1.01[9.0].pkg"), format!("{dir}Patch_v1.04[9.0].pkg"));
        let app = Pkg::new(cid, 1287061504, 10485760, 1276575744,
            unhex("0c94130c0977d2760f120572479fb9be5a23ee268ebc851ca7a17d5d37938d94")).unwrap();
        let pat = Pkg::new(cid, 1311703040, 3670016, 1308033024,
            unhex("6c1526e8adebc0f6b9469ecd56e25ef2188ccd7b199ca3ac241e07466af6aed3")).unwrap();
        let (pg, ppg) = (fx!("in_playgo.dat"), fx!("in_patch_playgo.dat"));
        let lic: &[u8; RIF_SLOT] = fx!("in_license.dat").try_into().unwrap();

        // The header fields land where `parse` reads them; a bad content id or size is refused.
        let mut head = vec![0u8; 0x1000];
        put(&mut head, 0, b"\x7FCNT");
        put(&mut head, 0x40, cid.as_bytes());
        put(&mut head, 0x410, &10485760u64.to_be_bytes());
        put(&mut head, 0x418, &1276575744u64.to_be_bytes());
        put(&mut head, 0x430, &1287061504u64.to_be_bytes());
        put(&mut head, 0xfe0, &app.digest);
        assert_eq!(Pkg::parse(&head), Some(app.clone()));
        assert_eq!(app.title_id(), "CUSA34285");
        assert!(Pkg::new("UP4064-CUSA34285_00-../../../../etc0", 1, 0, 1, [0; 32]).is_none());
        assert!(Pkg::new(cid, 10, 8, 4, [0; 32]).is_none());
        assert!(Pkg::new(cid, u64::MAX, 0, 1, [0; 32]).is_none());

        assert_eq!(sha256(b"abc"), unhex("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"));
        assert_eq!(crc32c(b"123456789"), 0xe306_9283);

        // Game only.
        let json = app_json(&app, &url);
        assert_eq!(json, fx!("app.json"));
        assert_eq!(app_pbm(&app, "01.00", PBM_APP), fx!("app.pbm"));
        assert_eq!(app_xml(pg).unwrap(), fx!("app.xml"));
        assert_eq!(pfs_pbm(&app, pg, None).unwrap(), fx!("pfs.pbm"));
        assert_eq!(pdb(&app, "01.00", &url, &json, pg, None), fx!("d0.pdb"));
        let (rif, idx) = license(None, &app, lic);
        assert_eq!((&rif[..], &idx[..]), (fx!("fake.rif"), fx!("fake.idx")));
        // An add-on of the same prefix takes a second slot; the game again replaces its own.
        let dlc = Pkg::new("UP4064-CUSA34285_00-ADDON00000000001", 1, 0, 1, [0; 32]).unwrap();
        let (rif2, idx2) = license(Some((&rif, &idx)), &dlc, lic);
        assert_eq!((&rif2[..], &idx2[..]), (fx!("fake2.rif"), fx!("fake2.idx")));
        assert_eq!(license(Some((&rif2, &idx2)), &app, lic), (rif2.clone(), idx2.clone()));
        // Files of another prefix, or a rif shorter than its slots, are started over.
        assert_eq!(license(Some((&rif2[..0x500], &idx2)), &app, lic), (rif.clone(), idx.clone()));
        assert_eq!(license(Some((&rif2, &idx2[..10])), &app, lic), (rif.clone(), idx.clone()));
        let other = Pkg::new("UP4064-CUSA00002_00-MOVINGOUT2000000", 1, 0, 1, [0; 32]).unwrap();
        assert_eq!(license(Some((&rif2, &idx2)), &other, lic).1.len(), IDX_HEAD + IDX_ENTRY);

        // Game with its update.
        let pjson = app_json(&pat, &purl);
        assert_eq!(pjson, fx!("patch.json"));
        assert_eq!(app_pbm(&pat, "01.04", PBM_PATCH), fx!("patch.pbm"));
        assert_eq!(app_xml(ppg).unwrap(), fx!("app.xml"));
        let patch = Patch { pkg: &pat, playgo: ppg, ver: "01.04", url: &purl, json: &pjson };
        assert_eq!(pfs_pbm(&app, pg, Some(&patch)).unwrap(), fx!("pfs_patched.pbm"));
        assert_eq!(pdb(&app, "01.04", &url, &json, pg, Some(&patch)), fx!("d0_patched.pdb"));
        assert_eq!(patch_pdb(&patch), fx!("patch_d0.pdb"));

        // param.sfo: the ids must be well formed and the header's (ps4mount sfo_check); a cut file is refused.
        let sfo = |items: &[(&str, Option<&str>)]| {
            let (mut tab, mut keys, mut vals) = (Vec::new(), Vec::new(), Vec::new());
            for (k, v) in items {
                let (fmt, data) = v.map_or((0x404u16, vec![1, 0, 0, 0]), |v| (0x204, [v.as_bytes(), &[0]].concat()));
                tab.extend_from_slice(&(keys.len() as u16).to_le_bytes());
                tab.extend_from_slice(&fmt.to_le_bytes());
                for n in [data.len(), data.len(), vals.len()] {
                    tab.extend_from_slice(&(n as u32).to_le_bytes());
                }
                keys.extend_from_slice(&[k.as_bytes(), &[0]].concat());
                vals.extend_from_slice(&data);
            }
            let mut out = b"\0PSF\x01\x01\0\0".to_vec();
            for n in [20 + tab.len(), 20 + tab.len() + keys.len(), items.len()] {
                out.extend_from_slice(&(n as u32).to_le_bytes());
            }
            [out, tab, keys, vals].concat()
        };
        let good = [("APP_VER", Some("01.04")), ("ATTRIBUTE", None), ("CONTENT_ID", Some(cid)),
            ("SERVICE_ID_ADDCONT_ADD_1", Some("")), ("TITLE_ID", Some("CUSA34285")), ("VERSION", Some("01.00"))];
        assert_eq!(sfo_check(&sfo(&good), &app), Ok("01.04".into()));
        assert_eq!(sfo_check(&sfo(&good[1..5]), &app), Ok("01.00".into()));
        let bad = |at: usize, v: Option<&'static str>| {
            let mut items = good;
            items[at].1 = v;
            sfo_check(&sfo(&items), &app).unwrap_err()
        };
        assert_eq!(bad(0, Some("1.04")), "APP_VER is malformed");
        assert_eq!(bad(0, None), "APP_VER is malformed");
        assert_eq!(bad(2, Some("UP4064-CUSA34285_00-MOVINGOUT200000 ")), "CONTENT_ID is malformed");
        assert_eq!(bad(2, Some("UP4064-CUSA34285_00-MOVINGOUT2000001")), "CONTENT_ID is not the package header's");
        assert_eq!(bad(3, Some("../../x")), "SERVICE_ID_ADDCONT_ADD_1 is malformed");
        assert_eq!(bad(4, Some("CUSA34286")), "TITLE_ID is not the package header's");
        assert_eq!(bad(5, Some("01.0x")), "VERSION is malformed");
        assert_eq!(sfo_check(&sfo(&good[..4]), &app).unwrap_err(), "TITLE_ID is missing");
        let whole = sfo(&good);
        assert_eq!(sfo_check(&whole[..whole.len() - 3], &app).unwrap_err(), "param.sfo is damaged");
        assert_eq!(sfo_check(&whole[1..], &app).unwrap_err(), "param.sfo is damaged");

        // A playgo-chunk.dat that is cut or not one gives no file instead of a wrong one.
        assert!(app_xml(&pg[..0xff]).is_none() && app_xml(&[0; 0x200]).is_none());
        assert!(pfs_pbm(&app, &pg[..0x150], None).is_none());
    }
}
