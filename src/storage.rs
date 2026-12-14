//! Drives (internal, USB, extended) and default scan roots (DESIGN.md).
use std::ffi::CString;
use std::path::Path;

pub struct Drive {
    pub mount: String,
    pub label: String,
    /// "internal" | "usb" | "ext"
    pub kind: &'static str,
    pub total: u64,
    pub free: u64,
}

const USB: usize = 8;
const EXT: usize = 2;

fn statfs(path: impl AsRef<Path>) -> Option<libc::statfs> {
    let p = CString::new(path.as_ref().as_os_str().as_encoded_bytes()).ok()?;
    let mut fs: libc::statfs = unsafe { std::mem::zeroed() };
    (unsafe { libc::statfs(p.as_ptr(), &mut fs) } == 0).then_some(fs)
}

fn sizes(f: &libc::statfs) -> (u64, u64) {
    (f.f_bavail.max(0) as u64 * f.f_bsize as u64, f.f_blocks as u64 * f.f_bsize as u64)
}

/// (free, total) bytes of the volume holding `path` (statfs: adapted for the PS5 libc in compat.c).
pub fn space(path: impl AsRef<Path>) -> Option<(u64, u64)> {
    statfs(path).map(|f| sizes(&f))
}

/// Every mount point drives can have: /data, then /mnt/usbN and /mnt/extN, present or not.
pub fn mount_points() -> Vec<String> {
    std::iter::once("/data".to_string()).chain(slots()).collect()
}

/// /mnt/usbN then /mnt/extN, present or not.
fn slots() -> impl Iterator<Item = String> {
    (0..USB).map(|i| format!("/mnt/usb{i}")).chain((0..EXT).map(|i| format!("/mnt/ext{i}")))
}

fn on_name(fs: &libc::statfs) -> String {
    let b: Vec<u8> = fs.f_mntonname.iter().take_while(|&&c| c != 0).map(|&c| c as u8).collect();
    String::from_utf8_lossy(&b).into_owned()
}

/// A statfs that reports `path` itself as the mount point (an empty /mnt/usbN reports /mnt).
fn mounted(path: &str) -> Option<libc::statfs> {
    statfs(path).filter(|fs| on_name(fs) == path)
}

pub fn drives() -> Vec<Drive> {
    let mk = |mount: String, label: String, kind, fs: Option<libc::statfs>| {
        let (free, total) = fs.as_ref().map_or((0, 0), sizes);
        Drive { mount, label, kind, total, free }
    };
    let mut v = vec![mk("/data".into(), "Internal".into(), "internal", statfs("/data"))];
    for i in 0..USB {
        let m = format!("/mnt/usb{i}");
        if let Some(fs) = mounted(&m) {
            v.push(mk(m, format!("USB {}", i + 1), "usb", Some(fs)));
        }
    }
    for i in 0..EXT {
        let m = format!("/mnt/ext{i}");
        if let Some(fs) = mounted(&m) {
            v.push(mk(m, format!("Extended {}", i + 1), "ext", Some(fs)));
        }
    }
    v
}

/// The drive slot `path` is on when a drive is mounted there, else /data. One statfs: called per source per pass.
pub fn drive_of(path: &Path) -> String {
    let p = path.to_string_lossy();
    slots()
        .find(|m| p == m.as_str() || p.starts_with(&format!("{m}/")))
        .filter(|m| mounted(m).is_some())
        .unwrap_or_else(|| "/data".into())
}

/// The roots the scan walks: `scan_paths`, or every default when empty, without the roots on an
/// empty USB/extended slot (a plain folder on the system disk there).
pub fn scan_roots(scan_paths: &[String]) -> Vec<String> {
    let present = mounted_aliases();
    owned_roots(scan_paths).into_iter().filter(|r| root_present(r, &present)).collect()
}

/// The roots for ownership/delete-safety checks: like `scan_roots`, but an unplugged drive's stay.
pub fn owned_roots(scan_paths: &[String]) -> Vec<String> {
    if scan_paths.is_empty() { all_default_roots() } else { scan_paths.to_vec() }
}

/// Every default root (SMP SM_DEFAULT_SCAN_PATHS_INITIALIZER order), drive plugged in or not: /api/scanpath saves these, so a drive plugged in
/// later is still scanned.
pub fn all_default_roots() -> Vec<String> {
    let ext: Vec<String> = (0..EXT).map(|i| format!("/mnt/ext{i}")).collect();
    let usb: Vec<String> = (0..USB).map(|i| format!("/mnt/usb{i}")).collect();
    let mut all = vec!["/data/homebrew".to_string(), "/data/etaHEN/games".to_string()];
    for m in &ext {
        all.push(format!("{m}/homebrew"));
        all.push(format!("{m}/etaHEN/games"));
    }
    all.extend(usb.iter().map(|m| format!("{m}/homebrew")));
    all.extend(usb.iter().map(|m| format!("{m}/etaHEN/games")));
    all.extend(usb.iter().cloned());
    all.extend(ext.iter().cloned());
    all
}

/// False for a root on a USB or extended slot with no drive in it (`present`: mounted_aliases).
pub fn root_present(root: &str, present: &[String]) -> bool {
    let on = |m: &String| root == m || root.starts_with(&format!("{m}/"));
    slots().find(on).is_none_or(|m| present.contains(&m))
}

/// USB drives and the USB extended storage (/mnt/ext0) can be ejected; /mnt/ext1 is the M.2 slot
/// (SMP sm_usb_mount_path).
pub fn ejectable(mount: &str) -> bool {
    mount == "/mnt/ext0" || (0..USB).any(|i| mount == format!("/mnt/usb{i}"))
}

/// A title whose /system_ex/app/<TID> stack reads from an ejectable drive, directly or through an
/// image mount (`images`: image::mounts). `table`: web::mount_table.
pub fn usb_backed(tid: &str, table: &[(String, String, u64)], images: &[(std::path::PathBuf, std::path::PathBuf)]) -> bool {
    let app = format!("/system_ex/app/{tid}");
    // A pkg game's stack is its /data cache; ng reads the .pkg itself from its source.
    table.iter().any(|(on, from, _)| *on == app && on_ejectable(Path::new(from), images))
        || crate::cache::pkg_source(tid).is_some_and(|p| on_ejectable(Path::new(&p), images))
        // A PS4 fake install: /user/app/<TID> reads the package its hold link points at (rest mode stops such a game too).
        || crate::ps4fake::mounted(tid) && crate::ps4fake::package(tid).is_some_and(|p| on_ejectable(&p, images))
}

/// Whether a drive is mounted at `mount` itself (an unplugged /mnt/usbN is a plain folder on the system disk).
pub fn is_mounted(mount: &str) -> bool {
    mount == "/data" || mounted(mount).is_some()
}

/// `p` is on an ejectable drive, directly or inside an image mount whose image file is (nesting followed).
pub fn on_ejectable(p: &Path, images: &[(std::path::PathBuf, std::path::PathBuf)]) -> bool {
    fn on_drive(p: &Path, images: &[(std::path::PathBuf, std::path::PathBuf)], depth: u32) -> bool {
        p.ancestors().any(|a| a.to_str().is_some_and(ejectable))
            || depth < 4 && images.iter().any(|(mp, img)| p.starts_with(mp) && on_drive(img, images, depth + 1))
    }
    on_drive(p, images, 0)
}

/// The USB/extended slots with a drive mounted.
pub fn mounted_aliases() -> Vec<String> {
    slots().filter(|m| mounted(m).is_some()).collect()
}
