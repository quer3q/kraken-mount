# Kraken Mount design

A Rust PS5 ELF payload (`src/`). It finds games on the internal SSD and on USB/extended drives,
keeps a per-game cache on the internal SSD, registers each game on the home screen and, at
launch, overlays the game's fakelib and the shared ampr-emu-ng dir on the sandbox's system libs.
The ampr-emu-ng runtime is NOT built here: its released `libSceAmpr.sprx` is bundled from
`vendor/ampr-emu-ng/` (`VERSION`, `SHA256SUMS` from the GitHub release, checked by `ps5/build.sh`)
and installed into `/data/krakenmount/ampr/` at start.
Two third-party emulators are bundled the same way (released files, `VERSION` and `SHA256SUMS` from
their GitHub releases, checked by `ps5/build.sh`; GPL-3.0, `THIRD_PARTY_NOTICES`): drakmor's dlc_emu
(`vendor/dlc_emu/`: `libSceAppContent.sprx`, `libSceNpEntitlementAccess.sprx`, `libSceGameUpdate.sprx`)
and pgo_stub (`vendor/pgo_stub/`: `libScePlayGo.sprx`). They are embedded in the payload and written
only into a cache's `fakelib/`, never into `/data/krakenmount/ampr/`.
`crates/kraken-mount-pkg` reads debug FPKGs (the reader plus its Kraken block decoder, module `decoder`). Its module `ps4fake`
(port of ps4mount `src/build.c`) builds the files a PS4 package install leaves behind (`app.json`, `app.pbm`, `app.xml`, `pfs.pbm`,
`d0.pdb`, the patch variants, the license `.rif`/`.idx`) from plain values, with no file I/O; its test compares them byte for byte with
ps4mount's own output. `src/ps4fake.rs` calls it (PS4 fake install, below); `sfo_check` (the ids of a package's `param.sfo` against its header, ps4mount `pkg.c` `sfo_parse`) and `id_like` are the checks that run before anything is written.

## Supported sources (nothing else)
- **FPKG**: a dump-forge debug `.pkg` file directly in a scan root.
  Sparse layout extents (holes: a kind-0x40 boundary up to the next boundary) are read as zeros.
- **Folder**: a directory directly in a scan root with `eboot.bin` and `sce_sys/param.json` (or `sce_sys/param.sfo`, for a PS4 title; `scan::is_game_dir`).
  Letter case (`scan::ci_path`, SMP `resolve_sce_sys_file`): every read of a source's `sce_sys` file (game-folder
  check, `param.json`, the cache inputs, register's copies, `/icon` and `/pic`, an image's probe and mount
  check) takes the exact name first (one stat), else each path part in any ASCII case (one readdir per
  part). `eboot.bin` stays exact, as SMP (`EBOOT.BIN` is no game). A pkg's own entries are looked up exact.
  Register's copies write lowercase names; of two names that differ only in case, the lowercase one is copied.
  Packing: `ampr_zstd.index` present = zstd, else `ampr_assets.index` = lz4, else plain.
- **Image**: a `.exfat` (exfatfs), `.ffpkg` (UFS), `.ffpfs` (PFS) or `.ffpfsc` (PFS container holding
  one more image) file, any case, directly in a scan root (or one folder below, as the others), as made by
  SMP's tools. Read first without attaching it (`image::probe`, see Images), then mounted read-only; the game
  folder is the image root when it has `eboot.bin` + `sce_sys/param.json` (or `param.sfo`), else the first such folder directly
  inside it (sorted). From then on it is a
  **Folder** source (`Source.path` = that folder in the mount, `Source.image` = the image file,
  `Source.size` = the image size, `drive` = the image's drive).
- **PS4 title** (`CUSA` id, `scan::ps4`; folders and images SMP's way): a folder with `eboot.bin` + `sce_sys/param.sfo`, or an image holding one (Images). A PS4 base `.pkg` is a **PS4 fake install** source when it passes the checks below,
  else an install-only Install tab row (kind `game`). Kraken never mounts a PS4 PFS or LVD itself (it fails, and one option set panics the kernel);
  the Files tab can unpack a `.pkg` into a folder (`Fs::Ps4Pkg`, `image::ps4_magic`). Title id, name and version come from `param.sfo` (`scan::parse_sfo`:
  TITLE_ID, TITLE, APP_VER). `scan::parse_game` takes bytes by `\0PSF` magic, else `param.json`; `scan::read_game` reads a game folder: when
  `param.json` gives no valid titleId (a PS4 pkg's `sce_sys/param.json` holds only `gameIntent`) and a `param.sfo` exists,
  the sfo decides. A PS4 title has no ampr-emu-ng, no dlc_emu/pgo_stub, no fakelib overlay, no NSFS redirects, no snd0info. Its patch and
  DLC `.pkg` files go to the Install tab (the console installer; Kraken never unpacks a patch). A PS4 patch needs the base installed: on a title only registered by Kraken the installer fails with 0x80020002, so it is refused as for PS5. A folder registers and launches (trophies of a PS4 folder fail with 0x80551618); install, patch and DLC go through the installer.
- **PS4 fake install** (`Kind::Ps4Pkg`, rank 1 like `Kind::Pkg`, port of ps4mount; source = the `.pkg`): a PS4 base `.pkg` (`\x7FCNT`, `PkgKind::Base`, `CUSA` id) in a scan
  root whose `ps4fake::eligible` holds: header parses and `pkg_size` equals the file length (a cut copy never registers), `param.sfo` ids pass
  `kraken_mount_pkg::ps4fake::sfo_check` (TITLE_ID, CONTENT_ID, APP_VER, VERSION shaped and equal to the header's; ps4mount: a damaged sfo has
  powered a console off), `license.dat` decrypts to 0x400 bytes (retail packages fail by the same key test), `playgo-chunk.dat` builds `app.xml`/`pfs.pbm` and the `param.sfo` CATEGORY starts with `gd` (`ps4fake::read`).
  Also required: no real install (`installed::copy_in` None) and no `/user/patch/<TID>`. Memoized by (path, size, mtime); a package failing any check stays
  the install-only row, its reason in `error`. Files, mounts and flow: see Flow, Paths and Register. Name and version from `param.sfo`; the package also stays in `packages`
  (the Install tab). Two such base packages of one title id (equal rank, #170): the higher `APP_VER` (`MM.mm`, compared numerically; an unparsable one loses to a parsable one; equal keeps scan order) is the source, the other a duplicate; a nested one never beats a holder (`scan::claim_with`, only this call site passes the tie-break, PS5 ties are unchanged). `ps4fake::place` writes each file as `<name>.new` and renames it over the final name; `META` and `changeinfo` entries over 8 MiB are skipped with a log line (`scan::cnt_file_capped`; `cnt_file` caps at 32 MiB). `place` refuses and `remove` returns an error (hold dir kept) when app.db cannot be read (`register::app_db_has`). A patch for a fake-installed title is not supported (refused on the Install tab as for a PS5 patch: the title is not installed); DLC goes
  to the console installer. A base package and a merged base + update package both register, launch and register their trophies.
  The content_uri (`app.json`, `d0.pdb`) is the package's path when it begins with a prefix the launch check accepts (`/mnt/usb`, `/mnt/disc/`, `/user/`,
  `/host`, `/mnt/ext0/ps5`; `/data` is named `/user/data`), else the mount point `/user/app/<TID>/app.pkg` (`ps4fake::accepted_content_uri`): from the
  M.2 drive (`/mnt/ext1`) its own path failed at launch with an empty content_uri (0x80b2150f), the mount point launches.
- Any drive. The cache is always on the internal SSD.
- **Installed**: a game installed on the console (`/user/app/<TID>` or `/mnt/ext{0,1}/user/app/<TID>`, see
  Installed games). Never registered by Kraken Mount; it keeps a fakelib-only cache for the launch overlay. With
  `ampr_installed` (per title) an internal debug FPKG install is a pkg source instead: built from its `app.pkg` and
  only mounted at `/system_ex/app/<TID>` (see Flow). An FPKG game, or a patch/DLC `.pkg` in a scan root, can be installed from the web UI (Install).

## Images (`src/image.rs`, port of SMP `sm_image.c` / `sm_mount_device.c`, LVD backend only)
- `Fs::Ps4Pkg`: a `.pkg` starting with `\x7FCNT` (a PS5 one is an FPKG). Never an image source: `image::fs_of` does not return it, so the scan
  never mounts it. It only names the reader (`ps5upload-fpkg` `ps4_pkg`) for the Files tab's Unpack.
- Profile (SMP `get_image_mount_profile` and helpers): *nested* = a `.ffpfsc` container or a PFS image
  inside one; *legacy* = nested, or the image is not under `/data` or `/user`.
  | | LVD type | sector | secondary unit | attach flags | nmount flags |
  |---|---|---|---|---|---|
  | `.exfat` | 5, legacy 0 | 512 | 0x10000 | 0x1c | RDONLY |
  | `.ffpkg` | 5, legacy 7 | 4096 | 0x10000, legacy = sector | 0x1c, legacy 0x1e | RDONLY, legacy +NOATIME |
  | `.ffpfs` | 5 | 4096 | 0x10000, legacy = sector | 0x1c | RDONLY |
  | `.ffpfsc` (outer) | 9 (AcO) | 4096 | sector | 0x1c | RDONLY |
  | PFS inside `.ffpfsc` | 8 (AcI) | 4096 | sector | 0x1c | RDONLY |

  The default sector is the image's `image_sector` setting (by file name, any case; SMP's), else the table's.
  A non-nested image takes the backing filesystem's block size (statfs `f_bsize`, else `f_iosize`) as sector
  when smaller than that. Attach: `/dev/lvdctl` ioctl `0xC0286D00` (V0, one file layer, no bitmap);
  wait up to 10 s for `/dev/lvdN`.
- nmount options (SMP's, without `force`; `sys::nmount_opt` passes SMP's `errmsg` buffer for every nmount, its text added to the error): ufs `budgetid=game,async,noatime,automounted`;
  exfatfs `budgetid=game,large=yes,timezone=static,async,noatime,ignoreacl,automounted`; pfs (both PFS
  formats) `sigverify=0,mkeymode=AC,budgetid=game,playgo=0,disc=0,ekpfs=<64 zeros>,async,noatime,automounted`.
  Mount point `/mnt/krakenmount/[pfsc_]<stem>_<fnv1a32(image path)>` (stem: 27 ASCII alnum/`-`/`_` at
  most; `pfsc_` for a `.ffpfsc`), verified by statfs (mounted from `/dev/lvdN`). Cluster check (SMP `validate_mounted_image`): a mounted
  filesystem block (`f_bsize`, else `f_iosize`) below the LVD sector is refused (unmounted, an error naming
  the `image_sector` entry that fits). Any failure detaches the unit (see Release for the detach rules; a unit
  whose `/dev/lvdN` never appeared is detached unconditionally). A failed unmount of the refused mount detaches
  nothing: the state file is written so a later release retries it. After `release_all` (`shutdown::stopping`)
  no image is mounted (an error; checked again after the LVD node wait, then the new unit is detached).
  A mount of an image whose last unit is still pending detach is deferred (an error, not remembered: tried
  again next pass).
- Probe (`src/image/probe.rs`, before any attach): ps5-dump-forge's readers open the image file itself:
  `ps5-dump-forge-pfs` for `.ffpfs` (`PfsSource`) and `.ffpfsc` (`open_ffpfsc`: exactly one image in the
  container's root, `.exfat`/`.ffpkg`/`.ufs2`/`.ffpfs` or `pfs_image.dat`), `ps5upload-fpkg` for `.exfat`
  (`exfat::ExFatSource`) and `.ffpkg` (`ufs2_source::Ufs2Source`). From the file list: the game folder (root
  first, else the first folder directly inside, sorted, with `eboot.bin` + `sce_sys/param.json` or `param.sfo`) and that
  folder's `param.json`, else its `param.sfo` (at most `MAX_PARAM_BYTES`). One probe per (path, size, mtime), bad-image errors
  included (an I/O error is retried next pass): an image is walked again only when it changes. A probe or `param.json` error is a scan error of the image file;
  it is never attached.
- `.ffpfsc`: the container is mounted, then the inner image the probe named, in that mount (`pfs_image.dat`
  or a name without a known extension is PFS, `.ufs2` is UFS). The game folder is in that inner mount.
- After the mount, the probe's game folder must hold `eboot.bin` + `sce_sys/param.json` (or `param.sfo`); else (the reader
  and the filesystem disagree) the image's mounts are released and it is a scan error. Any failed mount
  (that one, an attach or nmount error, a `.ffpfsc` whose inner image does not mount) releases what it
  attached and is remembered per (path, size, mtime): the same file is not attached again for 10 minutes
  (the same scan error is reported meanwhile); a changed file is tried at once.
- `/data/krakenmount/images/<mount name>` = `<unit>\n<image path>`: a later copy of the payload reuses a
  live mount of the same image; a dead one (drive unplugged, back after rest mode: statfs fails or its root
  is unreadable) or someone else's at that path is released and mounted again in the same pass. A dead
  mount and a failed mount's leftovers are released with the real mount table (`image::release_tree`: the
  `/system_ex/app/<TID>` stacks on it first); a title with a live `/mnt/sandbox/<TID>_<n>` keeps it. A dead
  mount that fails to release or remount is tried again next pass, not after the 10 minutes.
- Scan: an image still being written (stability) is neither probed nor attached; its title id is that of a
  cache whose stamp source is in its mount point. An image whose title id is already held by a source it
  cannot beat (claim's rule; its packing read from the probe: `ampr_zstd.index` / `ampr_assets.index` in the
  game folder) is a duplicate without being attached (`Source.path` = where its folder would be mounted).
- Release (`image::release_unused`, every pass after the scan, before the games are processed; a mount under a
  running title's `/system_ex/app/<TID>` stack, or holding such an inner image, stays: a running homebrew's title
  is never touched): every
  mount of ours not used by a game (its image mount and the mount of its folder), non-image duplicate, unstable image
  or scan error of this pass, nor holding such a mount, is released by `image::release_tree`: the images
  mounted from inside it first, then the `/system_ex/app/<TID>` stacks on it (`register::unmount_title`,
  never MNT_FORCE), then unmount (never MNT_FORCE), LVD detach (`0xC0286D01`), state file and dir removed.
  The unit detached is the live mount's `/dev/lvdN`, or the recorded one for a dead mount only when the mount
  table still lists the mount point from that `/dev/lvdN` (attached this boot; table unreadable or another
  source = logged, not detached). Nothing mounted there: the record may predate a reboot (its unit now another
  image's or the system's), so it is dropped without a detach. Before each detach (SMP
  `detach_target_is_released_or_reused`): `/dev/lvdN`'s identity (st_dev, st_ino, st_rdev, read before the
  unmount) must be unchanged and no mount in the table may use it; else it is no longer ours and is not
  detached (no node at release = logged, not detached). A failed detach (or an unreadable table) is kept in
  memory and retried at the start of every `release_unused`, 30 tries at most (then logged: attached until
  reboot); a payload restart forgets it.
  Busy = logged with what holds it (SMP `sm_mount_diag`: every mount made from the mount point or under it,
  e.g. `/system_ex/app/<TID>` stacks or an inner image; none = an open file), retried next pass. So a moved image's cache sees its old folder gone and relinks (`Fresh::Moved`),
  and an image that loses its title to a later source is released.
- Eject: the image mounts whose image is on the drive are released (`release_tree`) before the IPMI eject; so are the PS4 fake installs whose package is on it or whose hold link does not read (`ps4fake::release_all`, never forced; an unreadable mount table counts as one left, so eject refuses).
- `/app0` of an image game is read-only (writes fail with EROFS), as in SMP's default `read_only`.
  `fix_access` skips the image tree (chmod cannot succeed there). Web: `"image"` in a game's JSON (`ps4: bool` for a CUSA title), the
  badge is the image's extension (`EXFAT`, `FFPKG`, `FFPFS`, `FFPFSC`), its pills start on the card's second
  row. The library's Images chip (before Duplicates) lists the image games (every chip but All shows only
  while it has games); the other kind chips leave them out. The game sheet's Path, Hide and Delete name the image file.
  A gameless or unreadable image is a scan error (log only). The game size in `/api/sizes` is the image size.
- Hide, `games/uninstall` and `/api/delete` go by `Source::origin` (the image file, not its mount folder):
  `exclude` gets the image path; Delete releases its mounts (`release_tree`, busy = 500, the file stays),
  then deletes the file.
- ponytail: no MD backend, no `image_sector` autotune (SMP writes one after a refused cluster check), no PFS GDDR5 metadata-cache ioctl (SMP's
  `nested_pfs_index_cache`, off by default there too), one game per `.ffpfsc`, an image refused by the cluster
  check waits out the 10 minutes after an `image_sector` change (unless the file changes), and an image replaced in place while mounted keeps serving
  the old file until it is released (unplug, move, or a payload restart after a reboot).

## Paths
| Path | What |
|---|---|
| `/data/krakenmount/config.toml` | settings (created with defaults on first start; read every scan pass, a failed read keeps the last settings) |
| `/data/krakenmount/caches/<TID>/` | per-game cache |
| `/data/krakenmount/ampr.bundled` | `<version> <len> <crc32>` of the `libSceAmpr.sprx` we last wrote, bundled or downloaded (v0.4.0 builds wrote `<len> <crc32>`: ours, version unknown; outside `ampr/`, whose files all go into fakelib) |
| `/data/krakenmount/ampr/` | ampr-emu-ng files (`libSceAmpr.sprx`, ...), copied on top of every game's `fakelib/` in its cache (folder: `inject_ampr`; installed: `ampr_installed`, per title `Settings::ng_installed`) (chmod 0777 at start; a `libkernel.sprx` there is never copied and logs a warning) |
| `/data/krakenmount/kraken.log` | log (setting `log`); each line starts with the UTC time and the milliseconds since boot (`2026-11-19 20:51:03Z [10643021] `); starts over past 1 MiB, no kept copy |
| `/data/krakenmount/kraken-mount.elf` | self copy the tile starts (Dump Forge style, below) |
| `/data/krakenmount/bundle/` | the pushed ELF's assets, written by stage 2 and read by stage 1 (`main::bundled`): `libSceAmpr.sprx`, `ampr-emu-ng.VERSION`, the 3 dlc_emu files, `dlc_emu.VERSION`, `libScePlayGo.sprx`, `pgo_stub.VERSION`, `icon0.png`; protected in the Files tab like the self copy |
| `/data/krakenmount/fan_stock` | the console's own fan target (text, one number), read before the first fan write of a run when it is not a value we wrote; 91 when missing |
| `/system_data/krakenmount/app/<TID>/` | PS4 fake install hold dir (`ps4fake::HOLD`; under /system_data because /user holds no symlinks): `app.pkg` (a symlink to the `.pkg`), `app.json`, `app.pbm`(+`.backup`), `app.xml`; nullfs-mounted over `/user/app/<TID>`. Beside it the files a PS4 install leaves (`/user/appmeta/<TID>`, `/system_data/priv/appmeta/<TID>`, `/user/license/fake<P>.rif`/`.idx`, `/system_data/playgo/<TID>/pfs.pbm`, `/user/playgo/app/<CID>/00/d0.pdb`+`d1.pdb`), all written by `ps4fake::place`; only the hold dir is deleted by Kraken |
| `/data/krakenmount/scan_memo.json` | disk copy of the scan's read memos (`src/memo.rs`, Fast start): `{v, ver, lang, e: {"<kind>\|<path>": [size, mtime secs, mtime nanos, value]}}`; written through `.tmp` + rename at the end of a scan that added an entry; ignored when missing, corrupt, of another format `v`, payload version or title language |
| `/data/krakenmount/last_pass.json` | the last full pass's library (Fast start): `{key: {v, ver, lang, paths, depth, backports}, games, duplicates, packages, ready: [TID]}`; written through `.tmp` + rename after a full pass when it changed; ignored when missing, corrupt or written for another `key` |
| `/data/krakenmount/network.json` | saved network storages (0600; passwords and the FLINK pairing secrets in it, never returned by the API), see Network storages and NTFS |
| `/data/krakenmount/connect/node.key` | this console's FLINK identity for Dump Forge pairing (32 random bytes, 0600, made on first use) |
| `/data/krakenmount/installing/<TID>` | empty marker of a base install handed to the console installer and not reported done yet (Installed games) |

## Drives and scan roots (`src/storage.rs`)
Drives: `/data` (label "Internal") always, plus each of `/mnt/usb0..7` ("USB n+1") and
`/mnt/ext0..1` ("Extended n") that is a mount point (statfs `f_mntonname == path`). The Storage screen groups them in
three tabs: Console (`/data`, `/mnt/ext1`), USB (`/mnt/usbN`, `/mnt/ext0` and NTFS volumes) and Network (saved storages);
see "Network storages and NTFS".
Default scan roots: SMP `SM_DEFAULT_SCAN_PATHS_INITIALIZER` order, only for drives present
(`/data/homebrew`, `/data/etaHEN/games`, ext `homebrew`/`etaHEN/games`, usb `homebrew`, usb `etaHEN/games`,
usb roots, ext roots). `scanpath=` lines in config replace them.
A dir named `backports` in a scan root is never a game.
Depth (`scan::candidates`, `scan_depth`, default 2; SMP: 1 = a root's entries, 2 = also each subfolder's): a subfolder is
read down to `scan_depth` levels unless it is a game folder, `backports` (any case), a dot entry, a scan root, or under
`/data/krakenmount` or `/mnt/krakenmount` (caches, image mounts). A drive root (`/mnt/<x>`) goes one level less (min 1).
Every root's own entries come first, in root order, then all nested ones; a nested source never
beats a title already held (`claim`), so an old copy in a subfolder cannot take over. A path already listed in this
pass is not listed again.
Installed games (`installed::list`, once per pass) are claimed before any root entry (rank 0, see Flow): a source
`{path: /user/app/<TID> or /mnt/extN/user/app/<TID>, kind: Installed, size, drive}` whose backport is
looked up in `<root>/backports/<TID>*` of the first scan root (or /data/homebrew), then the other roots and
/data/homebrew (`backport_for`). A title with a marker claims nothing as
installed (its FPKG keeps winning), except the title of the base install running now (`scan`'s `installing`, from
`install::busy_tid`): that id is reserved at rank 0 with no source, so its FPKG is `duplicate` and not registered
again mid-install.
Patch and DLC packages: every stable `.pkg` candidate, cached or not, is classified first (`pkg_class`, SMP
`parse_package`, memoized per size+mtime; I/O errors not memoized): `cnt_offset` reads the outer header
(`\x7FFIH` v3: LE u64 at 0x58; `\x7FLIH` v1: LE u64 at 0x30, a delta; `\x7FCNT`: 0), `classify` the CNT header
(content id at 0x40, type BE u32 at 0x74, flags at 0x78, container type at 4): type 0x1B/0x1C/0x21 = DLC; a delta,
category `gp`/`gpd`/`ps5dp` (param.sfo CATEGORY) or the SMP patch flag mask (minus the media-remaster exception)
= patch; else base. The flag mask gives patch only when the CATEGORY is not a base one (`gd`/`gde`/`gdc`/`gdp`): a
base category with patch flags is a base game (SMP marks that kind not confident and skips it; here it stays the FPKG
path, as on main). Delta and category `gp`/`gpd`/`ps5dp` still give patch. A patch or DLC goes to `ScanResult.packages` (never `errors`, never a Library game, a patch cached as
a game by an older build included: its old cache and registration stay, since auto-remove needs the source gone; same
candidate rules, `exclude` and stability wait); title id = content id chars 7..16; name/version from the pkg's
param.json, else sfo TITLE/APP_VER, else the title id and "". A base or unclassified `.pkg` goes the FPKG path as
before, except a `.pkg` with `\x7FCNT` magic (`image::ps4_magic`): a PS4 patch/DLC and a PS4 base go to `packages` as above (a base as `PkgKind::Base`; one passing `ps4fake::eligible` is also a `Kind::Ps4Pkg` game source, else install-only). ponytail: SMP's confidence check (known type set, category agreeing with the kind) is not ported.
Title name (`scan::parse_param`, as Dump Forge's gameTitle): the `localizedParameters` `titleName` in the
console language (`i18n::title_tag`: `SCE_SYSTEM_PARAM_LANG_*` -> its param.json tag, all 31 languages,
en-US when unreadable), else the same language in another region (es-419 -> es-ES), else the default
language's, else en-US, else any, else the title id; blank names skipped. Read at each parse, so a language
change shows on the next scan (an unbuilt pkg's memoized read keeps its first language until it changes).
It is display only: UI, sort order, toasts, logs.
Eject (`POST /api/eject`): `/mnt/usb0..7` and `/mnt/ext0` are ejectable (`/mnt/ext1` is the M.2 slot,
SMP `sm_usb_mount_path`). The request goes to the system automounter over IPMI to `SceAutoMounterIpc`
in `ps5/usb.c` (`km_usb_eject`, a port of SMP `sm_usb.c`), which checks the mount still has the
source and fsid seen at request time; the payload never unmounts the drive itself. Refused (409)
while a scan/build or a game runs, a Files job runs, or a running/queued install's source is on the drive;
while it runs, `install::enqueue` refuses packages from that drive (409, `install::hold_drive`).

## Settings (`src/config.rs`, file `/data/krakenmount/config.toml`)
A flat TOML subset: `key = value` with strings, `true`/`false`, integers and arrays of strings; `#` comments.
| Key | Default | Meaning |
|---|---|---|
| `scanpath` | (defaults above) | array of paths; replaces the default scan roots. A root on a USB or extended slot with no drive in it is skipped by the scan (`storage::root_present`) |
| `exclude` | [] | array of absolute paths (trailing `/` trimmed, duplicates dropped); a source at an entry or under it (whole path components, `scan::excluded`) is skipped by the scan before duplicate detection, never listed or descended into (an excluded root is not opened) unless an `include` entry lies under it (see `include`): not in games, duplicates, errors or unstable, never built or registered. An excluded title that is still registered stays registered (as SMP removing a manual source). Edited by `/api/v1/manual/{add,remove}` and `/api/v1/games/uninstall` |
| `include` | [] | array of absolute paths, same format as `exclude`; takes a path back from an `exclude` entry above it: the most specific entry of the two lists covering a path decides (most path components), `exclude` on a tie (so Hide of an included path still hides it). An entry not under any `exclude` entry changes nothing |
| `inject_ampr` | true | copy `/data/krakenmount/ampr/*` on top of a folder game's fakelib; pkg games always get it (pkg mode exists only in ampr-emu-ng) (a change only refreshes `fakelib/`) |
| `ampr_installed` | false | installed games run through ampr-emu-ng (per title: `Settings::ng_installed`, the title's `ampr_installed_on`/`ampr_installed_off` entry, else this). An internal debug FPKG install (`/user/app/<TID>/app.pkg` whose first 8 bytes read as a debug header, `installed::debug_of`; a pass that cannot read them keeps the kind of the cache's stamp, so one bad read never flips the title and rebuilds it; `install::enqueue` refuses its `app.pkg` (409, already installed)) is then a pkg source (`scan::installed_pkg`, see Installed games): ng's pkg mode from its `app.pkg`, our cache mounted at `/system_ex/app/<TID>`, the console's registration kept; a switch rebuilds its cache (stamp `kind` changes). A retail or extended-storage install stays native and gets `/data/krakenmount/ampr/*` on top of its fakelib; off: none copied and the system's `libSceAmpr.sprx` runs: the backport's is dropped from the cache `fakelib/` (ampr state `"drop"`, SMP removes it from an installed PPR package's backport fakelib), and the install's own copy in `/app0` is hidden at launch by an NSFS redirect (see Launch). `inject_ampr` stays folder-only, a Kraken-mounted pkg always gets ng (a change only refreshes `fakelib/`). An internal debug FPKG install whose `app.pkg` carries its own ampr emulator (`libSceAmpr.sprx`, any case, in its `fakelib/` or `fakelib2/`: `cache::pkg_own_ampr`, memoized by size and mtime in `scan::own_ampr`; an unreadable one keeps the cache stamp's kind, as `debug_of`) is a pkg source whatever this says: on the console's AMPR it hangs the console (The Quarry, even with every fakelib file redirected to the system's) |
| `ampr_installed_on`, `ampr_installed_off` | [] | arrays of title ids that override `ampr_installed` for one installed game (on wins when listed in both). Per game from `POST /api/ng/<TID>`: the global value clears the title's entry |
| `install_delete_source` | false | delete the source `.pkg` once the console reports its install done (the checks of `/api/delete`'s source delete: inside a scan root, no symlink, a `.pkg`); the Install screen's checkbox and a Settings switch |
| `add_emulators` | true | add the bundled DLC (dlc_emu) and PlayGo (pgo_stub) emulators to a game's fakelib when it needs them and ships none (a change only refreshes `fakelib/`) |
| `playgo_off` | [] | array of title ids (`playgo_off = ["PPSA01556"]`) that get no bundled PlayGo stub: pgo_stub is neither added nor upgraded, a `libScePlayGo.sprx` the game or backport ships stays as shipped; the dlc_emu set is unaffected. Per game from the UI (`POST /api/playgo/<TID>`); a change only refreshes `fakelib/` |
| `overlay_off` | [] | array of title ids whose cache gets an empty `fakelib/`, so launch mounts no overlay: not the game's or backport's fakelib, not ampr-emu-ng, not the emulators; the launch watcher then mounts nothing in its sandbox but the read-only fonts (no `/data`, USB or writable `/app0`; any other empty `fakelib/` gets them, see Launch): the title runs as registered; an installed title's backport redirects into `/app0` still apply (see Launch). Folder and installed games only: a Kraken-mounted pkg needs ampr-emu-ng's pkg mode, so the web refuses it for a pkg (409) and a pkg source of a listed title keeps its fakelib. Set only by launchers (`/api/v1/games/fakelib`, e.g. Playden for its titles): the game sheet has no switch; a change only refreshes `fakelib/` |
| `ampr_off` | [] | array of title ids of plain folder games that get no ampr-emu-ng even with `inject_ampr` (a game that dies right after the ampr-emu-ng notice); unlike `overlay_off`, the game's own `fakelib/` and the emulators stay. zstd and LZ4 folders (their packs need ampr-emu-ng) and pkg games always get it, listed or not (`Settings::ng_folder`). Per game from the game sheet's ampr-emu-ng switch (`POST /api/ng/<TID>`); a change only refreshes `fakelib/` |
| `ampr_auto_update` | true | once per start, download a newer ampr-emu-ng release from GitHub (a hand-placed `libSceAmpr.sprx` is kept) |
| `backports` | true | apply `<scan root>/backports/<TID>*` |
| `scan_interval_seconds` | 10 | scan loop period (1..3600) |
| `stability_wait_seconds` | 10 | skip a source changed less than this many seconds ago (still being copied) (0..3600, 0 = off) |
| `scan_depth` | 2 | folder levels the scan looks into below each scan root (1..5, SMP `scan_depth`: 1 = the root's entries, 2 = also those of its subfolders); a drive root (`/mnt/usbN`, `/mnt/extN`) goes one level less, so the default reads nothing below a drive root; a change rescans |
| `low_space_gb` | 20 | warn when `/data` free space is below this |
| `auto_remove_missing` | true | remove a title from the home screen when its source stays missing for `auto_remove_delay_seconds` (the cache stays; see Flow) |
| `auto_remove_delay_seconds` | 300 | how long a source must stay missing before `auto_remove_missing` removes its title (1..86400) |
| `notify` | true | system toasts |
| `log` | true | write `/data/krakenmount/kraken.log` (stdout always gets the lines) |
| `debug` | false | klog capture to `/data/krakenmount/klog.txt` and the `/file/data/...` route |
| `web_ui` | "all" | who reaches the web UI on port 8097: `all` (every host), `loopback` (127.0.0.1 only: the console's browser and the tile). Read at start; see Web API |
| `ui_theme` | "dark" | web UI theme: `dark` or `light` |
| `ui_scheme` | "abyss" | web UI color scheme: `abyss`, `ember`, `moss`, `cobalt`, `dusk`, `rose`, `sand`, `volt` or `mono` (the last six ported from ps5-dump-forge); Settings shows each as a dot of its accent |
| `ui_sidebar_collapsed` | false | the web UI sidebar shows icons only |
| `ui_lang` | "" | web UI language: `""` = the browser's, or `en`, `ru`, `zh`, `de`, `es`, `fr`, `ja`, `pt`, `it`, `ko`, `ar`, `pl` |
| `fan_on` | false | Kraken Mount sets the fan target temperature (`/dev/icc_fan` byte 5; the console's controller stays on). Off: no fan thread |
| `fan_target` | 75 (Quiet) | fan target in °C: 50..80 (lower = cooler, louder), or 91 = the console's default |
| `fan_scope` | "games" | `games`: only while a game runs (a title in `running`); `always`: also in the menu |
| `fan_reapply` | true | write the target again every 15 s when the read-back differs (firmware resets it on app launch/resume) |
| `fan_restore_exit` | true | scope `games`: write the stock value back when the game exits |
| `fan_restore_stop` | true | write the stock value back when Kraken Mount stops (`/api/quit`) |
| `fan_per_game` | false | use `fan_games` |
| `fan_games` | [] | `"PPSA01325=75"`: title id `=` target (as `fan_target`); bad items logged, skipped; a later item for a title replaces the earlier |
| `image_sector` | [] | SMP's per-image LVD sector override: `"Game.exfat:4096"`, image file name (no `/`, any case) `:` a power of two 512..1048576 (last `:` splits); bad items logged, skipped; a later item for a name replaces the earlier. Read at the image's next mount (see Images); no UI |

Invalid values are logged and replaced by the default; a string item of an array (`scanpath`, `exclude`, `playgo_off`, `overlay_off`) that is not
a valid value is logged and skipped, the other items stay (an array that does not parse, such as one with a number in it,
is ignored as a whole). The web UI edits the same file. The `ui_*` keys only steer the web UI: it reads them
from `GET /api/settings` at boot (they are not injected into `GET /`, since the AppCache keeps that page
until the manifest changes). Toasts follow the console language, not `ui_lang`.

## Cache (`src/cache.rs`)
`/data/krakenmount/caches/<TID>/`, stamp file `.done` written last.
- Folder: `fakelib/` only. `/app0` is the game folder itself.
- PS4 title (`scan::ps4`): `fakelib/` stays empty (`overlay_off`; no emulators, no `repair_modules`, no ampr files). Stamp `.done` as for a folder, so the title is in `titles` and the launch watcher marks it running.
- Installed: `fakelib/` only, composed as for a folder (backport `fakelib2/`/`fakelib/`, never the install's own libs, then the emulators with
  `add_emulators`/`playgo_off`, then the ampr files when `ampr_installed` for the title); `overlay_off` works per title. Stamp
  `"kind": "installed"`, `source` = `/user/app/<TID>` or `/mnt/extN/user/app/<TID>`, `size` = the source's size.
  Inputs: the install's `app.pkg` (an ext copy without one: its dir) plus the backport lib dir. `app0` =
  `/system_ex/app/<TID>` (the system's mount, only read): eboot.bin and `dlc_emu.ini` lookups. PlayGo eboot: the
  backport's `eboot.bin`, else `/system_ex/app/<TID>/eboot.bin` when it is a file now, else (internal install, e.g.
  right after the install finished; tried before the `.ampr` memo below, skipped while an install job of the title runs)
  the `eboot.bin` inside the install's `app.pkg`, searched without extracting it
  (`wants_playgo_in_pkg`, not memoized, logged `<TID>: PlayGo import read from <pkg> (system mount not there yet): yes|no`;
  a retail install's encrypted eboot never matches), else unknown (no pgo_stub, not memoized, logged once per run per title). "Not mounted" means `/system_ex/app/<TID>/eboot.bin` is not a file
  (the install's own eboot, not the backport's). While it is not mounted, `compose_fakelib` takes the PlayGo result
  from the `.ampr` memo (`playgo[2]`) only when no eboot is found (a backport's eboot stays live), and `dlc_emu.ini`
  from the last recorded value: with a backport, `emus` also records `app0_dlc_ini` (the system mount's
  `dlc_emu.ini` alone), which falls back while the backport's stays live; without one, `emus.dlc_ini` falls back.
  This is the same fallback as the freshness state; both only while `emus.backport` (an
  installed title's backport path, absent without one) is unchanged, so a removed or swapped backport's results go. `fix_access` touches only the cache dir and
  the backport, never the install. A
  former pkg/folder cache of the title goes Stale (kind changed) and the rebuild removes its `.built` files (the
  installed copy is `/app0` now). The stamp's `backport` is also read at launch (`cache::stamp_backport`): its
  loose files are redirected into `/app0` by NSFS (see Launch), not copied; only its lib dir is a cache input.
- FPKG: it IS `/app0`: `sce_sys/**` (with the files only the pkg container holds: `save_data.png`,
  `pic0`/`pic1`, `snd0.at9`, `trophy00.ucp`, `nptitle.dat`, `npbind.dat`, which save data and
  trophies read from `/app0/sce_sys`), `eboot.bin`, every `*.prx`/`*.sprx`, every `*.elf` outside `decrypted/`
  (SceSysCore loads an exit-spawned ELF, which may sit in a subfolder, from disk, never through ng), and a root-level `dlc_emu.ini` / `playgo_stub.dat` (the emulators
  open `/app0/<name>`; an older cache lacks them loose, ng still serves them from the pkg) extracted (0777),
  `fakelib/`, `kraken/` (mount point for the pkg's folder, see Launch), `kraken.image` (one line, no
  newline: `kraken/<pkg file name>`, relative to `/app0`, the file ng opens; missing means stale), `ampr_emu.index` +
  `ampr_assets.index` (`src/ampr_index.rs`; every non-extracted file packed, fakelib and
  backport files loose). Backport files (except its fakelib) are copied loose over pkg files.
  A file with sparse holes stays packed: each hole block is a RAW chunk of pack 1,
  `kraken_zero.dat` (an AMPRDAT3 volume in the cache: one 64 KiB header page + 256 KiB zeros,
  written only when a hole is packed; ng's pkg mode opens packs 1 and up as AMPRDAT3 volumes,
  `ampr-sys` `rt/pack/pkg.rs` `build_pack_path_pkg`). Any file `ampr_index::packable` refuses is
  extracted loose instead: holes that do not start and end on its 256 KiB block grid (logged per
  file with the title id and path), or a short compressed block that decodes past the file's end
  (ps5-dump-forge packs several small files into one block), or data starting inside such a shared
  block (`Pkg::blocks` refuses it; `read_at` decodes it); one line per title: count and bytes.
  The dir itself is never deleted: `/system_ex/app/<TID>` is a nullfs of it.
- `/app0` is writable, so a game may write into its cache (pkg) or its dump folder (folder, also on
  USB). `.built` (written before `.done`) lists what the build created; a rebuild removes only those
  paths (a dir only once empty), so files the game wrote stay, then leaves `.built` empty (never deleted, so a
  failed or cut-off build is not taken for an older one). `.done` goes first, so a clear cut off midway is never
  fresh. A failed build removes what it wrote (nothing when clearing the old build failed). Only a missing
  `.built` (older build) empties the cache; an unreadable one fails the build, invalid UTF-8 is read lossily.
  A rebuild keeps `.ampr` even when `.built` lists it (`clear_build` skips it): `compose_fakelib` reads its playgo
  memo and the unmounted `emus` fallback, then rewrites it. Only Purge or an older cache without `.built` removes it.
  Only Purge deletes the game's files. Files read whole are capped (param.json 1 MiB, pkg or source images
  32 MiB): a corrupt size is an error, never an allocation that aborts the payload.
- `fakelib/` composition (base): a backport `fakelib2/` alone; else the backport `fakelib/` over the game's own
  `fakelib/` (folder: from the folder; pkg: from inside the pkg; never the game's `fakelib2/`; installed: the backport
  only), a backport file replacing a game file of the same name in any letter case; without a backport lib dir, the
  game's `fakelib2/`, else its `fakelib/` (installed: nothing). The game's `fakelib/` gives all files but
  `libSceSaveData.native.sprx`, which breaks saves (the old `game_fakelib` setting is gone and ignored in
  `config.toml`); `libkernel.sprx` always dropped. A backport's lib dir keeps `libSceSaveData.native.sprx` (a backport
  is deliberate). `fakelib2/` (SMP) is used as-is (the game's keeps `libSceSaveData.native.sprx` too); neither lib dir
  is indexed or copied as game files. All files 0777.
  Then, with `add_emulators`, each bundled emulator the game needs is added when `fakelib/` has no file of
  that name (case-insensitive). A file of that name that is a known older release (dlc_emu 0.1a or 0.2, pgo_stub 0.4
  or 0.5, matched by size and crc32, both builds of each) is replaced by the bundled one, whether or not the game
  needs it, logged `<TID>: fakelib: upgraded <name> (<project> <version>)`; any other copy (custom, the bundled
  release, a log build) is kept, so the game's or backport's own copy wins and nothing is downgraded: the dlc_emu set
  (its 3 files, each only if missing) when `dlc_emu.ini` (exact name, as dlc_emu opens it) is at the folder game's root, the backport's root or
  the pkg's root; `libScePlayGo.sprx` when `eboot.bin` (the backport's if it has one, else the game's; pkg:
  the extracted copy) contains the string `libScePlayGo` (an import; an encrypted eboot or an import only in
  another prx is missed). Each add logs `<TID>: fakelib: added <name> (<project> <version>)`.
  The dlc_emu set is all-or-nothing: when any of its 3 files is a copy that is neither a known older release nor the bundled file, none of the 3
  is added or upgraded (no mixed set), logged `<TID>: fakelib: kept the game's dlc_emu files (not a known release)`; pgo_stub goes per file.
  A title in `playgo_off` skips pgo_stub entirely (no add, no upgrade, the eboot is not searched), logged
  `<TID>: fakelib: PlayGo stub off (playgo_off)`; `fakelib/` starts from scratch, so a stub added earlier is gone.
  A folder title in `overlay_off` stops right after `fakelib/` is emptied (no base, no emulators, no ampr), logged
  `<TID>: fakelib: overlay off (overlay_off)`; `.ampr` is written with `"overlay_off": true` and the earlier
  "playgo" memo kept. Launch then mounts no overlay (empty `fakelib/`).
  Then, with `inject_ampr` (folder; a plain one not for a title in `ampr_off`), with `ampr_installed` (installed) and always for a pkg game (the package's own `libSceAmpr.sprx` cannot read the
  `.pkg` named in `kraken.image`), every file of `/data/krakenmount/ampr/` (not `libkernel.sprx`) is copied on top,
  so ours wins over the game's own `libSceAmpr.sprx`, except a game's or backport's ampr-emu-ng strictly newer than
  ours (the `ampr-emu-ng X.Y.Z` identity in both files; ours without one counts as older), which is kept and logged
  `<TID>: fakelib: kept the game's ampr-emu-ng <v> (newer than <v>)` (no ng downgrade, also over a hand-placed copy). `.ampr` records what fakelib was composed from: `{"ampr": {name: [size, mtime]} or null,
  "emus": null without `add_emulators`, else the dlc_emu and pgo_stub versions, whether a `dlc_emu.ini` is on
  disk (folder or backport root), the eboot's [size, mtime] and "playgo_off" (the title is in `playgo_off`), "playgo": [eboot size, mtime secs, imports PlayGo]}`
  (a pkg's own `dlc_emu.ini` is not in it, a pkg change rebuilds through the stamp). "playgo" memoizes the PlayGo
  import search: `eboot.bin` is read again only when its (size, mtime) differs (a read error is not memoized), and
  `check` never compares it. An older `.ampr` without `emus` differs, so every cache refreshes `fakelib/` once; that
  one-time refresh also drops a `libSceSaveData.native.sprx` an older build copied (no separate check for such files).
  `"overlay_off": true` is in `.ampr` only for a title in `overlay_off`, and `"base": true` only when the game's
  `fakelib/` is merged under the backport's (`merges_game_lib`: a folder with a `fakelib/`, or any pkg, which is not
  opened for this); every other title's older `.ampr` stays fresh.
  When "ampr", "emus", "overlay_off" or "base" differ (the ampr dir, `inject_ampr`, the emulator inputs, `overlay_off` or the merge changed) or `.done` still has a
  `game_fakelib` other than `full` (a cache built before the setting was removed), `check` says `Fakelib` and only `fakelib/` is
  recomposed (`refresh_fakelib`, which then rewrites `.done` with its own mtime), no extraction or re-registration. `fakelib/` is not in the AMPR index.
- A folder game's cache is only `fakelib/`, `.ampr`, `.built`, `.done`: nothing of the game is copied.
- Fresh when `.done` exists, its JSON stamp equals the expected one
  (`{"v":3,"kind","source","size","backport","fakelib"}`; extra keys of an older stamp are ignored), and every input's
  mtime is older than `.done`'s mtime. Inputs: FPKG = the .pkg, backport dir (recursive);
  folder = `eboot.bin`, `sce_sys/param.json`, its lib dir and files, plus the game's `fakelib/` when it is
  merged under a backport's (not the folder itself: the game writes there). Otherwise rebuilt. A pkg's `.done` also carries `pkg_id` (FNV-1a 64 of the size,
  the first 64 KiB, the 4 KiB CNT header and the last 64 KiB), a folder's `folder_id` (FNV-1a 64 of
  each input file's path relative to the folder and size, plus the bytes of every input but
  `eboot.bin`: `param.json` and the lib dirs' files); neither is
  compared by the freshness check.
- `"v"` is the cache layout. Another value is Stale (`cache layout v<old> -> v3`), checked before Moved,
  so every older cache rebuilds once, moved or not. v2: the container-only `sce_sys` files and the
  extraction of every file the index cannot map. v3: every `*.elf` outside `decrypted/` extracted too.
- Moved (`Fresh::Moved(old source)`, `relink`): the stamp differs only in "source" (and "fakelib"
  when it is the folder's own lib dir under the moved path), the old source path is gone, and the
  files are the same: pkg = `pkg_id` equal (the moved .pkg may be newer than `.done`), its other
  inputs older than `.done`; folder = `folder_id` equal (mtimes not compared: a copy-then-delete
  move relinks too). A copy while the old one
  still exists is a duplicate, never a move. Relink: pkg = new stamp, `kraken.image` rewritten when
  the file name changed, `.done` mtime now, extracted files and indexes kept (ng checks the pkg's
  size only); folder = new stamp, `.done` mtime now. Anything else is Stale (a cache stamped before `pkg_id`/`folder_id`
  existed rebuilds once when its game moves).
- Access (`fix_access`, once per run per title from `main.rs`, inline before a register or in the soft pass, see Flow; never fails): games and system
  services (save data, trophies) read the game's files with another uid than the payload. It only
  adds bits, chmods only when some are missing, lstats and never follows symlinks, skips entries
  that are neither file nor dir: the cache dir recursively (dirs 0777, `/app0` is writable; files
  +0444); pkg = the .pkg +0444 and its folder +0555 (the `/app0/kraken` nullfs: ng falls back to
  LZ4 mode when it cannot open the .pkg); folder = the game folder recursively (dirs +0555, files
  +0444); a folder or installed title's backport the same way (a pkg's is copied into the cache). In both, `eboot.bin`, `*.prx` and `*.sprx` (any
  letter case, any depth) get +0555: they are served live and the loader refuses a module without execute bits. A
  backport inside the game folder is not walked twice, one on an image mount not at all. chmod failures (exFAT USB, read-only) are counted: one log line per title with the title
  id, modes fixed, failures and the first failed path and error (none when nothing changed).
- Module name case (`repair_module_case`, SMP `repair_module_case_for_source`; once per run per folder, from
  `cache::check` before the build): in a folder game (not an image) and a backport on a writable UFS/BFS under `/data`
  or `/mnt/ext0|1`, a `*.prx`/`*.sprx` whose name differs only in case from its built name (`module_name`) is hard
  linked to that name (lowercase extension), then unlinked; never over another file. A module modified in the last
  60 s (mtime) defers the folder to the next pass. Each rename or failure is logged with the title id.
- Purge (settings): delete caches of titles not in the library (`register::unmount_title` first, `ps4fake::unmount` for a `.done`
  kind `ps4pkg`, whose registration stays as a folder title's does;
  a dir whose unmount fails is skipped and logged), empty and rebuild the rest. An installed title (`installed::copy_in`
  finds a copy, the `.done` kind is `installed`, or its source is under `/user/app`) is never `unmount_title`d: its `/system_ex/app/<TID>` is the
  system's and stays mounted; only our cache nullfs on top of it (an install run through ng) comes off first
  (`register::drop_cache_layer`, never forced; a failure keeps the cache), then the cache dir is deleted.

## Flow (`src/main.rs`)
Start: `umask(0)` first, so every dir/file the payload creates is 0777/0666 (as SMP, which mkdirs
0777) whatever elfldr passes; then create dirs, load config, the stage 2 handover (the pushed ELF only: it exits here when it worked, see Self copy below), take port 8097 (asks an older copy to quit every 250 ms for 5 s; it refuses while its scan pass runs), install the bundled
`libSceAmpr.sprx` when `ampr/libSceAmpr.sprx` is missing or matches `ampr.bundled` (an older bundled
copy; a file put there by hand is kept; see Auto-update below), ampr chmod, self-update check thread
(`update::spawn_check`, see Self-update below), web thread, klog thread when `debug`, then log the kstuff
KEKCALL_CHECK probe once (`sys::kstuff_probe`, SMP `sm_kstuff_is_loaded`: `kstuff probe: answered` or
`kstuff probe: no answer (rax=0x.., carry=..)`) and wait (2 s poll, one toast, `waiting` in `/api/state` for
the UI banner) until no `shadowmountplus.elf` process runs. Start-up never waits for kstuff: scan, register and
mount do not need it, and some kstuff builds run games without answering the probe; a launch is the proof
(see Launch). Then `fan::ready` (after the wait, `fan::sync` starts nothing before it: ShadowMount+ writes the same fan byte; a thread only while `fan_on`, 3 s
tick: SoC/CPU/M.2 temperatures, the wanted target written when it changes or, `fan_reapply`, re-written every 15 s
when the read-back differs; it writes the stock value back and ends when `fan_on` goes false (a failed restore is
retried every 3 s for a minute, then left to `restore_on_stop`); `POST /api/settings` and each scan pass's config reload
call `fan::sync` again). Then the launch watcher thread (started
again after a `kevent` failure, 2 s or up to 60 s while it keeps failing at once; it adopts every sandbox
with our layers or sandbox mounts, or a running title of ours, and republishes `running`. A writable `/app0` it takes only
over a read-only one, where `mount_app0` puts its own: one that is writable without us is the system's (seen for homebrew folders, whoever
launched them) and stays mounted at exit. A game launched in
that gap is adopted without an overlay). Then `start::fast_start` (see Fast start below). Loop every `scan_interval_seconds` or on
wake: reload config, scan (sources in `exclude` skipped, see Settings; a source excluded while the pass runs is skipped before its build/register), then for each game: freshness check, build if stale or forced,
register (once per run, and after every rebuild), status `ready`. Once per run per title, `cache::fix_access` opens up the cache and the
source for the game and the system services (it only adds missing bits): right before the register for a title that was
built, rebuilt (forced too) or registers in full, and right after `cache::relink` for a relinked moved game. A title whose cache is
fresh (`Fresh::Fresh`, not a fakelib refresh, not forced) and which only gets its mount back (the mount-only path below, an install run through ng, an installed title: `soft.rs` `access`)
is queued instead (the soft pass): at the end of each pass `soft::drain` starts one background thread (never two) that walks the queue in
batches of up to 4 titles at once (`SOFT_BATCH`, parallel walks), batch after batch until the queue is empty, without waiting for
`scan_interval_seconds`: `fix_access`, then `cache::size`. It takes `state.work` for one batch only, so a UI action or the loop's next
pass waits one batch at most. Between batches it ends on a stop and waits (2 s poll) while a game runs or scanning is off; a batch is not interrupted. A
running title is never walked (a homebrew's stays queued for a later drain), a queued walk whose source left the library or moved is
dropped (a moved one was walked by the relink), a rebuild takes its title out of the queue. When it ends: `soft pass: N titles in X ms`
(walk time only). ponytail: a game launched before its soft walk runs with the modes the
last run left, so files added to its cache or folder while the payload was off may be unreadable for it until the walk after it exits.
Cache sizes: `State::cache_sizes` keeps `cache::size` per title id and `/api/state` `cache.size` is their sum; no pass walks every cache.
A size is computed only when that cache can have changed: in `finish` (after a build, rebuild, fakelib refresh, register or PS4 place;
a title queued for its soft walk keeps the size it has, 0 on the first pass), in `mark_ready` for a new entry, and in the soft drain,
which also takes size-only jobs from `soft::queue_sizes` (before each drain and every 2 s while a game runs; it lists the names in `caches/`):
a cache dir with no known size (first run, an orphan, after a purge, after a web action dropped it), a title that runs and one whose
session ended since (`launch::EXITED`, filled by the watcher, so a short session between checks counts too; walked after it exits, since it
writes into `/app0`). A cache dir that is gone leaves the sum; a web cache delete (before deleting, so a delete that fails midway is walked
again) and `ps4fake::remove` (web, auto-remove) drop the title's size at once. ponytail, known drift: a relink keeps the old size (links and the stamp only); a file put straight into
`caches/` and a hold dir without a cache are not counted; a base install that removes a fake install (`install.rs`) keeps the old footprint
in the sum until that title's next build; a size is that of its last walk, so a cache changed by hand (Files tab, FTP) shows late.
`repair_module_case` stays in `cache::check` (it renames inputs the check reads). A game whose cache is fresh and
which is already registered (`register::is_registered`) is not re-registered: only `register::mount`
redoes the missing app0 nullfs (gone after a reboot); for such a pkg the scan reads title id/name from
the cache's `sce_sys/param.json` and opens the .pkg only for its memoized class (`pkg_class`, once per run per
size+mtime). A fresh title registered by this run still
gets `register::mount` every scan (a no-op when app0 is mounted there; redoes it after a USB replug);
a title that leaves the scan is forgotten, so it goes through the full path when it is back. So is a title
uninstalled outside Kraken Mount (another tool's `sceAppInstUtilAppUnInstall`, the home screen's Delete): each pass
checks `register::staged` (two stats: `/user/app/<TID>/sce_sys/param.json` or `param.sfo`, `/user/appmeta/<TID>/param.json` or `param.sfo`) for a
title in the registered set, logs `<TID>: no longer on the home screen; registering again` when either is gone and
takes it out of the set. ponytail: an app.db row deleted with both files left is not seen.
PS4 fake install (`Kind::Ps4Pkg`; `register::staged`/`is_registered` do not apply, a real PS4 layout has no `sce_sys/param.*` there; `ps4fake::registered` does: in app.db, hold link present, `d0.pdb` present).
Per title, not while it runs or its install job runs (`install::busy_tid`; a marker left by a failed install does not block it): fresh stamp (`.done` kind `ps4pkg`, same source and `pkg_id`) and registered ->
`ps4fake::mount` (no-op when ours is on top), ready. Otherwise (a title not registered yet: only while no install of any title runs, since InstallAll waits for it) `ps4fake::place` (files, hold dir), `.done` with an empty `fakelib/` (no extraction), `ps4fake::mount`,
staged for the pass's single `register::install_all` (at most 5 new titles per pass); then `ps4fake::registered` is polled up to 30 s, else an error for the title (kept in `failed`, retried after
`RETRY_FAILED` or Rebuild); Stop or rest mode ends that wait without an error (no failure memo, the title stays staged for the pass after wake). A fake install of ours (`ps4fake::owned`) while a folder or image of the title is the
library source now (not an installed copy): `ps4fake::remove` first, the next pass registers that source; only when the hold link's target reads or is ENOENT/ENOTDIR, any other stat error keeps it. When our fake install is owned and the source is a folder or image, such an unreadable target skips the title for that pass (logged; nothing removed, nothing registered, so the folder never registers into the hold dir). A title registered by Kraken from another source (stamp kind other than `ps4pkg`/`installed`) is removed before the fake install. A changed package while registered: `ps4fake::remove` (a failure is logged and retried next pass, no failure memo or toast), placed again next pass; an unreadable one (`pkg_id` fails) is not a changed one. Auto-remove of a missing source calls `ps4fake::remove` for stamp kind `ps4pkg`.
Launch: the title is in `titles`, so the watcher tracks its sandbox as running; nothing is mounted in it (as an installed game). The system mounts the PFS at launch (ps4mount's claim: kstuff's fake-PKG support).
Rest mode releases the mounts of packages on an ejectable drive (see Shutdown) and keeps the others; the scan mounts them again after wake. Home-screen Delete of such a tile is unsupported: use Remove/Hide/Delete in the UI. A game running from a package on `/mnt/usb0` is killed and released at rest, mounted again after wake and launches again.
A moved game (`Fresh::Moved`, not forced): a folder's `/system_ex/app/<TID>` stack is redone on the
new folder first (`register::remount`, backport unionfs included, never MNT_FORCE), then
`cache::relink`; logged with the title id and both paths, toast `i18n::moved`; then the usual
fresh path. A failed relink or remount falls back to a rebuild, except for a PS4 fake install (`Kind::Ps4Pkg`): its failed relink
is logged and retried next pass, since Stale would remove the fake install.
Fast start (issue #167). Two files under `/data/krakenmount/` make a start cheap; both are
written through `.tmp` + rename, and a missing, corrupt or foreign one only means the old behaviour (a cold read, an empty Library until the first scan).
- `scan_memo.json` (`src/memo.rs`): the in-memory read memos also go to disk, one entry per (kind, path), served only for the same
  size and mtime: `probe` (an image's game folder, param bytes as hex, inner image name, zstd/lz4: `image::probe`), `param` (`pkg_param`),
  `class` (`pkg_class`, null = no class), `ampr` (`own_ampr`), `retail` (`scan::pkg_retail`, a patch package's retail flag), `ps4fake` (`ps4fake::eligible`,
  eligible only: `[<first 0x1000 bytes as hex>, app_ver, title]`; an ineligible verdict may be a read hiccup and is read again).
  Only good reads are stored (a bad package or image, or an OS error, is read again once per start). The stored names are in the console's title
  language: another language drops the file. Past 4096 entries a save drops those not used this run. A non-UTF-8 path is not stored.
  An image's stored probe is still checked by `image::ensure` (the mounted folder must be a game folder).
- `last_pass.json`: after each full pass (not one cut short by a game start or a stop) the pass's `games`, `duplicates`, `packages` and the
  title ids in the registered set. At start, before the first pass, `fast_start` reads it when its `key` (format, payload version,
  title language, `scan_paths`, `scan_depth`, `backports`) is the current one and
  1. publishes it to the UI (`state.games` as `pending`, duplicates as `duplicate`, `state.packages`), minus entries excluded since; the
     first scan's `publish` replaces it as before. The web actions that need `state.work` still wait for the pass.
  2. under `state.work`, for each `ready` game, unless a stop began or a game runs: `register::mount` (the nullfs and backport unionfs
     only, a no-op when mounted; a PS4 fake install gets only `ps4fake::mount`, as the pass does for a fresh registered one) when `early_ok` holds: a folder, pkg or PS4 fake-install source (not an installed title or an install run
     through ng; another source of a `ps4fake::owned` title waits too), its origin under a current scan root and not excluded, not being copied
     (`scan::source_in_flight`: the scan's own check, stability wait and a Files job), no copy of the title installed on the console, `register::is_registered` (a PS4 fake install: `ps4fake::owned`
     and `ps4fake::registered`, its hold link `ps4fake::package` names this package, no `/user/patch/<TID>`), the source unchanged (pkg, PS4 package: a file
     of the recorded size; folder: a game folder with the same title id; image: the recorded size, `image::probe` gives the same title id
     and folder, then `image::ensure` attaches it and returns the recorded folder) and `cache::check` is `Fresh`. A title with a sandbox
     in `/mnt/sandbox` (a game already running when the payload starts) is skipped. Anything else waits for the pass. Before its
     mount the title goes into `titles` (as the pass adds every built cache), so a launch before the first pass ends gets its fakelib
     overlay and enters `running`, which pauses the pass.
  `fast_start` never builds, registers, unmounts or adds to the registered set, so the first pass still takes every title through the
  usual path (`register::mount` as a no-op; `fix_access` and the cache size in the soft pass's background drain after it, see above) and corrects whatever changed while the payload was off the way a change
  during a run is corrected: a new higher-ranked copy rebuilds and remounts, an image no source uses is released by `release_unused`.
  While it mounts, `/api/state` `scan` is `start` with the games checked so far of the snapshot's `ready` ones.
  Logged: `fast start: N games listed, M mounted in X ms`.
A slow pass (1 s or more) logs where the time went: `scan pass: N games in X ms (scan Y ms: installed A, list B, images C, packages D,
folders E; after scan Z ms)` (`ScanResult::timing`, milliseconds per phase of the scan; "after scan" is purge, publish, process, install_staged).
Stability (`stability_wait_seconds`, SMP sm_stability.c): a source whose youngest max(mtime, ctime) is
under the wait is still being copied (a pkg: the file; a folder: the folder, `sce_sys/`,
`sce_sys/param.json` and `eboot.bin` only; also a folder, pkg or image a running Files job writes or removes at, under
or above it, `files::writing`: the job's destination, plus its source for a move or delete only (a copy or unpack only reads its source), even with the wait off) and is skipped this pass (`ScanResult::unstable`, logged once until stable): not gone, so its entry,
registration and cache stay, and a new one shows up once it is stable. A moved source keeps its old entry
too: `publish` finds it by path or by the unstable copy's title id (a folder's `param.json`). A Purge waits until no
source is being copied (purge empties kept caches, and an unstable one would not rebuild that pass). A clock in the future counts as stable.
An unstable source reserves its title id for duplicate detection (a pkg: the title id of an earlier cache of that path; a
folder: its `param.json`, else that cache), so a copy in flight that would win keeps the other copy out (an unstable loser reserves nothing).
An unstable `.pkg` whose memoized class (this run) is a patch or DLC reserves no title id from an older cache of that
path.
Auto-remove (`auto_remove_missing`, SMP auto_remove_missing_games): after each full scan pass (timers
start only after the first one, so a drive mounted late is not missing; not while paused), a built cache
(`.done`) whose stamp source is gone (ENOENT/ENOTDIR only) starts a timer in memory (a restart, or a wake from
rest mode, starts over).
Excluded, timer reset: a title this scan lists (moved, or still being copied), a running one, one with DLC in
`/user/addcont/<TID>` (a stat error there protects too). Missing for `auto_remove_delay_seconds`: unregister
as `/api/delete` (each title rechecks that no game runs; unmount without force, a busy mount retried next pass;
uninstall, then `register::forget` so a returning source registers in full: with the staged files gone `is_registered` is false, even in its byte-search fallback); the cache stays for a
return; a failed uninstall is logged once and not retried until the source returns or a restart.
A title with an installed copy (`/user/app/<TID>/app.pkg` or `/mnt/ext{0,1}/user/app/<TID>`; a stat error other than
ENOENT/ENOTDIR counts as one), a stamp source under `/user/app` (a console install run through ng), or no staged `/user/app/<TID>/sce_sys/param.json` is never removed (`register::is_ours`,
rechecked every pass, logged once per run).
Auto-update (ampr-emu-ng): at start, when `ampr_auto_update` is on (whatever `inject_ampr` says: pkg games always use the ampr dir), a background thread asks
`https://api.github.com/repos/quer3q/ampr-emu-ng/releases/latest` (stable releases only; betas are
pre-releases and skipped). When its `tag_name` is newer than the installed version, it downloads the
asset `libSceAmpr.sprx` (size must equal the asset size, max 16 MiB, ELF or SELF magic), writes a temp
file in `/data/krakenmount`, chmod 0777, renames it to `/data/krakenmount/ampr/libSceAmpr.sprx`, records
it in `ampr.bundled` as `<tag> <len> <crc32>` and toasts `i18n::ampr_updated`. A copy we wrote (bundled
or downloaded) is ours: the bundled copy replaces ours only when the bundled version is newer; a
hand-placed file is kept by both, and ownership is checked again after the download. Network errors are
logged and retried up to 3 times 20 s apart, then nothing until the next start. An install wakes the scan
loop (fakelib refresh); one update runs at a time. Settings has "Update ampr-emu-ng now"
(`POST /api/ampr/update`): forced, one attempt, installs the latest stable release whatever is
installed; a hand-placed file is first moved to `/data/krakenmount/libSceAmpr.sprx.hand` (one backup,
outside `ampr/`). HTTPS goes through the console's sceHttp/sceSsl with 4 built-in root CAs
(from SMP).
Self-update (`src/update.rs`): always on, no setting, once per start, on its own thread: GET
`https://api.github.com/repos/quer3q/kraken-mount/releases/latest` (`main::get_retry`, 3 tries 20 s apart, max 1 MiB;
`main::parse_release` with asset `kraken-mount.elf`), logged `update: latest <tag> (running <v>)` or `update: <error>`
(no such asset is an error). The release is kept for `/api/state` `update` and `POST /api/self_update` only when its
`tag_name` is newer than `CARGO_PKG_VERSION` (`main::newer`) and the asset size is > 0.
Scanning off: `POST /api/scanning` body `off` (the Settings switch "Disable scanning") sets `State::scan_off`, and the
loop idles before it takes `work`: no scan/build/register/purge, what is registered and mounted stays, requests stay
queued; body `on` wakes it. No pass also means no `/system_ex/app` remount after a USB replug or rest mode (the
hint says so). The UI shows a banner while it is off. In memory only: a restart scans again (the `/system_ex/app` mounts are gone after a reboot
and only a pass puts them back).
Running game: while `launch::watch` reports a live session (`running`), the loop does no
scan/build/register/purge (a game starting mid-scan stops the scan before the next title);
rescan/rebuild/purge requests stay queued and run after the game exits (2 s poll).
A running homebrew (`scan::homebrew`: a valid title id not `CUSA*`/`PPSA*`, as SMP 1.7beta6) does not pause the loop
(`State::game_running` = `running` minus homebrew; `State::paused` stays any session): a launcher like Playden gets its
new games on the home screen while it runs. Its own title is skipped by `process` (no check, build, register or
remount; a forced rebuild waits), purge waits for `paused` (it would empty the mounted cache) and asks it again, with `shutdown::stopping`, before each
cache (a purge cut short keeps its request and finishes in a later pass), and everything else
gated on `paused` (self-update, `/api/quit`, the install queue, web delete/hide/uninstall/eject, `/api/state` `paused`)
still waits. ponytail: the UI banner says paused while such a pass runs.
Toasts: `sceNotificationSend` system toast (dump-forge/SMP JSON, icon `/user/data/krakenmount/notify-icon.png`),
the old `sceKernelSendNotificationRequest` only as fallback. Toast texts (`locales/toasts/<language>.json`, read by `src/i18n.rs`) follow the console language
(`sceSystemServiceParamGetInt` lang, read per toast; SMP's 31 console languages in 27 texts: en ru zh zh-Hant de es fr ja pt it ko ar nl fi sv da no pl tr cs hu el ro th vi id uk; en-GB/es-419/fr-CA/pt-PT use en/es/fr/pt), English when it
cannot be read; "Kraken Mount", title names and paths stay as they are. A failed game is retried
when its inputs change (`inputs_key`: stamp, input mtimes, its `playgo_off`, `overlay_off` and `ampr_off` membership, its `ng_installed`), after `RETRY_FAILED` (10 min, so a busy app.db or a USB hiccup heals; inside it the same inputs are skipped) or when a rebuild is forced. A failure while `shutdown::stopping()` (Stop, rest mode) leaves no failed entry, and a moved game's relink refused then is not rebuilt: the pass after wake retries. The failed toast (and a batch's `<n> games failed`) comes only on the first failure of an inputs_key (or of a forced rebuild); a timer retry failing again only logs. A title that left the library loses its failed entry. Duplicate title ids
(`scan::rank`, lower wins): installed 0, FPKG 1, zstd folder 2, LZ4 folder 3, plain folder 4; a source wins only
with a lower rank than the holder and when not nested; equal rank: the first scan root. Installed games claim first
and the installing title is reserved (see Drives and scan roots); the others show `duplicate`.
An installed debug FPKG run through ng (`scan::installed_pkg`: a `Kind::Pkg` source at `/user/app/<TID>/app.pkg`,
claimed at rank 0 like any installed game): built as a pkg (cache = `/app0`, `kraken.image` names `app.pkg`,
`fix_access` makes `app.pkg` +0444 and `/user/app/<TID>` +0555 for the sandbox), then only
`register::mount_over_install`: no sce_sys staging, no InstallAll, never `register::register`. The mount alone makes
ShellCore launch our `/app0` without the console's license check (`CheckPrepareProcessLaunchPkgApp`, which refuses
a debug FPKG install on a kstuff without fake-license support: `sceRifManagerEntitlementStatOnHDD` 0x80e90004,
launch 0x80e90017). ponytail: a console-installed patch (`/user/patch/<TID>`) is not read; the cache is the base
`app.pkg` only. Switched off again, the title is `Kind::Installed`: our nullfs comes off first (`register::drop_cache_layer`, before the build empties the cache, so a failed build never leaves it mounted), then the native rebuild. Uninstalled from the console's menu while run through ng: auto-remove only drops our layer (logged once), never an uninstall. No "moved" toast for such a source.
Installed titles (`Kind::Installed`): freshness check, build when stale (`refresh_fakelib` on `Fakelib`), never
`register::register`, `register::mount` or `remount`; status `ready`; added to the launch titles set. Once per run,
when the top mount at `/system_ex/app/<TID>` is Kraken's (a nullfs/unionfs whose source is under `caches/<TID>`,
`/data/homebrew/backports`, a scan root other than `/`, or the folder source or backport dir recorded in the title's
previous non-installed `.done` stamp (remembered just before the installed rebuild replaces it, per run only, so a
folder from a since-removed scan root is dropped too), and not under any `.../user/app/`), it is unmounted top layer first without MNT_FORCE until the top layer is not ours (max 4;
`drop_old_mount`; not `register::unmount_title`, which would also take the system's layer); a failure is logged with
the title id and path and retried next pass. A missing `/system_ex/app/<TID>` (statfs ENOENT/ENOTDIR) counts as
no stack of ours; a title processed as a non-installed source is taken off that once-per-run list, so a later
install of it gets its stack checked again. Nothing is uninstalled: the home-screen entry is the real one now. A
`.done` with kind `installed` never starts an auto-remove timer; Purge treats it as any cache, but never unmounts its `/system_ex/app/<TID>`
(see Cache, Purge). Low `/data` space (checked before the games, before and after each
build, after the scan): toast once per run and a UI banner.

## Register (`src/register.rs`)
SMP port: copy `sce_sys` to `/user/app/<TID>/sce_sys` + `icon0.png`, appmeta, trophy data
(the `sce_sys` and appmeta copies get lowercase names, SMP `lowercase_sce_sys_name`; `icon0.png` is copied from
the staged `sce_sys`; trophy files are found in any case),
nullfs `app0 -> /system_ex/app/<TID>` (app0 = cache dir for FPKG, game folder for Folder),
for a Folder with a backport a unionfs of the backport dir on top (SMP
`mount_backport_overlay`), then `sceAppInstUtilAppInstallTitleDir`. Where it does not resolve
(FW 12+) the title is only staged: InstallAll registers every folder under `/user/app`, so the scan
pass calls it once after its last game for every title staged in it (SMP install queue). Not
when the pass stopped for a game start: nothing registers while a game runs, and the titles staged
so far are not registered yet, so the pass after the game exits stages them again and installs them. Logged `<TIDs>: <dlsym error>; sceAppInstUtilAppInstallAll:
<rc> (<ms> ms)`; a failure marks each of those titles failed. A batch of more than one title
gets one toast (`<n> games registered` / `<n> games failed`) instead of one per title.
The pass defers InstallAll while a base install runs (`install::busy_tid()` is Some): InstallAll walks every
`/user/app` folder, also the one Sony is still writing. The staged titles stay out of `registered` and are staged
again next pass (as after a running game); a staged tile stays staged. Logged once per wait: `register:
InstallAll for [<TIDs>] waits for the install of <TID>; retried each pass`.
The tile (`KRKN00001`) is staged the same way on FW 12+ (`tile_staged`): the pass calls InstallAll
for it even with no game staged (not while a game runs), and `tile.ok` gets its hash once that succeeds
(a failed call leaves it `pending`, retried at the next start). The tile registers again whenever
`tile.ok` lacks its param.json hash, a tile file changed, or app.db's `tbl_contentinfo` has no `KRKN00001`
row (`SELECT COUNT(*)`; an unreadable app.db trusts `tile.ok`).
PS4 title (SMP 03d93f8): the appmeta files for a `CUSA` id are written as SMP does; `register::staged` and
`register::is_ours` accept `sce_sys/param.sfo` where a PS5 title has `param.json`. No `snd0info` row is written for it.
A PS4 fake install registers through the same `install_all` and writes no app.db row itself;
below FW 6.00 (`register::install_all_unsafe`, `kernel_get_fw_version` read once and logged as `register: firmware
<x.yy> (<raw>)`) there is no InstallAll at all (`install_all` refuses): on 4.50 and 5.50 it made the system flag
its app database as corrupted (ps4mount issues #11/#13, kraken-mount #162), so each staged title goes through
`register::install_title_dir`, and where that does not resolve it fails and is not registered (ps4mount `fw_reg_mode`);
`register::in_app_db(tid)` is `is_registered` without the staged files; `register::app_db_has(tid)` is the same lookup but an unreadable app.db (query and byte read failed) is an `Err`, which `ps4fake::place`/`remove` use. Its mount is `ps4fake`'s nullfs over `/user/app/<TID>`, never a `/system_ex/app` stack: `unmount_title`/`uninstall` are not used for it, `ps4fake::remove` is (it calls `register::uninstall` after the unmount).
Every staged copy is written to `<name>.krkn-tmp` beside its target and renamed over it (the temp is removed on error), so a cut-off copy never counts as staged. Every staged copy (sce_sys, `icon0.png`, appmeta, trophy files) is set to 0666 after writing: a
copy keeps the source's mode, and a 0600 file from a game folder would stay unreadable for the
trophy and save services. A copied file named `param.json` gets SMP `copy_param_json_rewrite`: the
first `upgradable` becomes `standard` (`applicationDrmType`), logged `<TID>: param.json patched:
<dst>`; only the staged copies, never the game's own `sce_sys`. Trophy files
(`/system_data/priv/appmeta/<TID>/{trophy2,uds}/npbind.dat`, `param.json`) already there are not
overwritten (SMP), but get +0444 when a read bit is missing.
`/system_ex` is read-only unless etaHEN, SMP or kstuff-lite remounted it (elfldr does not): when
`mkdir -p /system_ex/app/<TID>` fails with EROFS, register remounts it once like SMP `remount_system_ex`
(`nmount` MNT_UPDATE of `/dev/ssd0.system_ex`) and retries. An existing title dir (EEXIST) needs no remount.
Title stacks at `/system_ex/app/<TID>` (SMP `inspect_title_stack`, `unmount_controlled_mount_stack`):
- Only a `nullfs` or `unionfs` top whose source is not under `.../user/app/` is ever unmounted (`unmount_title`,
  the reset in `mount_title_nullfs`); any other top is left with the whole stack, logged `<TID>: <dst> top is a
  <fstype> of <from>, not Kraken Mount's; stack left alone`, and the call fails. A top statfs cannot read (dead
  USB source) is looked up in the mount table (getfsstat, mount order). Never MNT_FORCE; EBUSY = a running game.
- A live backport unionfs is kept on a repair pass only when the layer under it is a nullfs of the game folder,
  the folder has its eboot, and the folder's filesystem was mounted before that nullfs (a replugged USB drive is
  newer in the table); else the stack is redone (logged).
- After `nmount` of the nullfs (and the backport unionfs; also `mount_over_install`'s own nullfs), `eboot.bin` or
  `eboot2.bin` must be a file through `/system_ex/app/<TID>`; else the layers this call mounted come off again
  (top first, unforced) and it fails.
- At start-up, before the watcher and the first pass (`reset_duplicate_layers`): every `/system_ex/app/<TID>` in
  the mount table holding the same layer of ours (main's `ours` rules: cache dir, scan roots, backports; fstype +
  source) twice gets its top layers unmounted
  until none is doubled; the pass mounts what is missing again. A foreign top or EBUSY leaves the stack.
- One lock (`lock_stacks`) is held across every unmount + mount of a stack (register, mount, remount,
  `mount_over_install`, `drop_cache_layer`, `unmount_title`, the start-up reset, main's `drop_old_mount`) and by
  the launch watcher around its writable-`/app0` nullfs of `/system_ex/app/<TID>`, so that mount never lands in
  the gap. Order: after the scan's `work` lock; nothing else is taken under it (not `APP_DB_LOCK`, not
  AppInstUtil: `register` releases it before the install call). Never held across a sleep or a pass.
  The source checks and the mkdir (`prepare_nullfs`: is_dir, eboot, same inode) and the backport-active check
  run before it, so slow USB I/O is not done under it. Under it, after `shutdown::stopping()`, nothing is
  mounted (Err `<TID>: Kraken Mount is stopping; not mounted`).
- `unmount_title` is Ok once the top left is the system's layer (source under `.../user/app/`, an installed title
  run through ng with our cache nullfs taken off it) or nothing; Err only at a foreign non-system top.
Title sound (`set_snd0info`, `sync_snd0info_if_changed`, SMP `update_snd0info`): for the titles with a
`/user/appmeta/<TID>/snd0.at9`, one `UPDATE tbl_contentinfo SET snd0info = '/user/appmeta/' || titleId || '/snd0.at9'`
whose `?1` is the comma-joined title ids (`instr` match, rows already pointing there are skipped), so any number of
titles takes one write transaction, in `/system_data/priv/mms/app.db`, through `ps5/appdb.c` (`km_sqlite_exec1`) and the
SQLite 3.46.1 amalgamation (kept: 3.54.1 got "database is locked" on it at game launch; opened read-write, never created, busy timeout 3 s, one mutex across threads). Run 200 ms
after a successful install call, 1500 ms after game launch, 200 ms after `NOTE_EXIT` and again after cleanup ends
(the system rewrites the path), plus once per scan pass via `sync_snd0info_if_changed` when `app.db` or `app.db-wal`
mtime/size changed since the last good sync (the registered titles minus games installed on the console, whose row
is the system's; a failed sync keeps the old stamp, so the next pass retries it); each runs on its own thread
(`spawn_snd0info`, the post-install one after the 200 ms), so a busy app.db holds neither the scan nor the watcher. Logged
`<TIDs>: snd0info set (<n> row(s))` only when a row changed; a failure is logged with the title ids, never fatal.
Registered check (`is_registered`, `registered`): both staged param.json files, then the title id in
`SELECT DISTINCT titleId FROM tbl_contentinfo WHERE titleId != ''` (`ps5/appdb.c` `km_sqlite_title_ids`: read-only, one
try with SMP's 250 ms busy timeout). The id set is cached while app.db and app.db-wal keep their (mtime, len), at most 60 s (a failed query 2 s), and
run outside the cache lock; our install/uninstall calls drop it (a query that started before the drop is not stored). When the query fails (logged once until it works
again), a byte search of app.db is the fallback (ponytail: a deleted row in a free page still counts there).

## Launch (`src/launch.rs`, `src/launch/nsfs.rs`)
As before (SMP sm_fakelib port): unionfs of `caches/<TID>/fakelib` (when non-empty) over the sandbox's
`<x>/common/lib` (the game's libs with ampr already copied on top, see Cache); one layer, no
mount of the ampr dir. Also nullfs of `/data` at `<sandbox>/data`, plus a nullfs of every mounted
`/mnt/usbN` / `/mnt/extN` at `<sandbox>/mnt/usbN` (pkg and packs on USB), read-write for every title (also for a drive plugged during the
game), as SMP does, so a homebrew can write its own files on its drive (#171); `/data` stays read-write. Every title
gets a read-only nullfs of `/preinst/common/font` at `<sandbox>/preinst/common/font` when it exists (the console's fonts
for homebrew text, also a PPSA-id homebrew such as PPSA99008; SMP `mount_sandbox_fonts`; `Session::mount_fonts`), with or without an overlay: with an empty
`fakelib/` the watcher still waits for `<x>/common/lib`, then mounts only the fonts for an `overlay_off` title and everything else here as for an overlay session otherwise. No setting. Then, once the system's
`<sandbox>/app0` is mounted: when it is read-only, a read-write nullfs of `/system_ex/app/<TID>` (the
registered stack, backport unionfs included) over it; for a pkg game, a nullfs of the pkg's folder
(from the `.done` stamp's "source") at `<sandbox>/app0/kraken`; ng opens the .pkg named in `/app0/kraken.image`.
A single-file nullfs of the .pkg is refused by the kernel (ENOTDIR), hence the folder mount.
A sandbox path that already holds a mount that is not ours (not a nullfs of the same source; ShellCore's
`/user/data` nullfs at `/data` is kept as before) is left alone: no nullfs on top of it, logged with the title id,
path and the foreign fstype and source (SMP `track_sandbox_layer` "occupied").
The fast path (sandbox dir seen -> wait for ShellCore's `<x>/common/lib` mount, up to 3 s) never blocks the
watcher's loop: the session is created at once and its check (`Session::ready_step`) runs right away, then every
1 ms from the loop's timer (`READY_POLL_MS`), so other titles' events are handled meanwhile. An exec of the title
takes it over once common/lib is found.
Drives plugged or unplugged during a game: every 2 s (`DRIVE_SYNC_MS`, the loop's timer, no thread), a session whose
mounts are up (fast path done, no exit grace or cleanup) compares the mounted `/mnt/usbN` / `/mnt/extN` (and each
volume's fsid) with the ones it saw (a failed mount-table read skips the tick): a new drive gets its sandbox alias (a failed mount is tried again at the next
syncs, 5 times at most: `DRIVE_MOUNT_TRIES`), the alias of a gone or replaced volume is
unmounted (never forced; busy: logged once, tried again every 2 s, and no new alias goes over it). Adopted sessions
are not synced. The drives are read once per tick (one getfsstat, `register::statfs_table`) for all sessions. The same tick drops a tracked
pid that is gone without its NOTE_EXIT (its watch failed) and runs the exit handling as for NOTE_EXIT.
Rest mode (SMP `sm_game_lifecycle.c` sleep cleanup + `sm_fakelib_game_set_usb_suspended`; called by the rest-mode
poller): while `shutdown::sleeping()`, no sandbox USB/ext alias is mounted (launch, exec, hot plug); the rest,
exit unmounts included, runs as usual, and once off the next drive sync mounts the aliases back.
`launch::prepare_sleep(timeout) -> Vec<String>`, from another thread: wakes the watcher (`EVFILT_USER` on its kqueue;
without it the loop polls every 250 ms), which SIGKILLs once the game of every session whose title is USB-backed
(`storage::usb_backed(tid, web::mount_table, image::mounts)`: a `/system_ex/app/<TID>` layer source under an ejectable
drive (`/mnt/usbN`, `/mnt/ext0`; `/mnt/ext1` is the M.2 slot and stays powered), or under an image mount whose image
file is, an inner image followed up, or a pkg game whose `.pkg` (`cache::pkg_source`) is so, or a PS4 fake install of
ours whose hold link (`ps4fake::package`) is so; SMP `terminate_game_for_sleep`)
and, every 250 ms, unmounts every session's sandbox aliases of ejectable drives (also of a game left running; never forced, busy
logged once). Blocks until done or `timeout`; returns the title ids still holding a USB layer: a killed title until its
session ends (exit cleanup, ShellCore's teardown), a session with a busy alias. No watcher answer in time: the titles
with a running pid whose stack is USB-backed.
A session tracks every live pid of its title in the sandbox (each exec adds one with a NOTE_EXIT watch: a game
plus an exit-spawned helper ELF); an exit only removes its pid (and any tracked pid no longer alive), and the
exit cleanup starts when the last one is gone. All removed then, newest first: the nullfs mounts at once (left
in the sandbox they hang ShellCore's teardown and the console powers off), the overlay once ShellCore takes it
down with common/lib (checked every 250 ms), at most 3 s later (`EXIT_GRACE_MS`), or when the sandbox dir goes.
ShellCore unmounts common/lib once, which takes the overlay and leaves its own nullfs of `/system/common/lib`
below it, and with it the sandbox dir, until the console restarts; SMP and other tools read that dir as a running
game. So once a session where our overlay was mounted (or adopted) has ended, its sandbox is looked at every 2 s (`poll_rests`,
`REST_WAIT_MS`): when that nullfs is its last mount in two looks in a row and no process of the title is alive, it
is unmounted, never forced, and the empty dirs are removed. While the title runs again this waits and the two-look count starts over; after 5 tries
the sandbox is kept and logged. Other mounts left there (ShellCore still tears down) are never touched.
An exec of the same title in the same sandbox meanwhile (an exit-spawned ELF; a new overlay would fail with
EBUSY) cancels that and mounts the nullfs mounts again (~10 ms after the exec: the forked child gets its title
id only at the exec, so they cannot go back earlier). When the exec fallback cannot mount the overlay, they are
still mounted. When the NOTE_EXIT watch cannot be added at the exec (or for a pid found in the adopted grace) and
the pid is already gone, it is not tracked, and with no other pid the session's cleanup is scheduled at once (no NOTE_EXIT will come);
a live pid without a watch is tracked and found dead by the 2 s tick.
Busy unmounts are retried every 250 ms for 10 s (SMP's timeout), never with `MNT_FORCE` (SMP neither: it retains its
layers). Then what holds each busy mount is logged (a mount on or under it, else an open file) with the title's pid,
and the session is kept (the title stays in `running`,
so the scan stays paused while layers are mounted) and retried unforced every 5 s
(`KEPT_RETRY_MS`): gone layers answer ENOENT/EINVAL, so it ends once they are gone. A kept session whose
game is gone (no process of the title, looked up at each retry) and that holds nothing of the title (no overlay, no backport redirect, no mount under
`<sandbox>/app0`), only `/data`, font or drive-alias nullfs (e.g. ours under a nullfs ShellCore left at
`<sandbox>/data` on FW 13.60), is stale (`Session::stale`): it leaves `running` (logged), so the scan, launch and quit
go on, and it is still retried every 5 s until the mounts or the sandbox dir go. An exec of the title
in that sandbox takes the kept session over; a new sandbox of the same title wins over a stale one's dir
(`resolve_sandbox`). A later copy of the payload (or a restarted watcher) adopts the overlay, `/data`, USB, font, writable `/app0`
and `/app0/kraken` mounts; the writable `/app0` (rw nullfs of `/system_ex/app/<TID>`) only for a title of ours
whose `.done` kind is not `installed`.
An adopted sandbox with no game process but with our `/data`, USB, font or `/app0` nullfs mounts (a game that exited
while the watcher was down) gets the exit cleanup after the exit grace (3 s; a game still starting that shows its title
id in that time is attached instead): those mounts hang the teardown, so the dir would never go. A sandbox with only
our overlay and no pid still waits for its dir to go.
The sandbox dirs a nullfs mount needed and Kraken Mount created (`<sandbox>/data`, `mnt`, `mnt/usbN`, `preinst/common/font`
and its parents, `app0/kraken`) are recorded per session and removed with a plain rmdir (only when empty, deepest first,
a parent only once none of our mounts is under it) right after their mount is unmounted, or at once when the mount
fails (SMP `created_mount_path`). A dir that stays is logged and forgotten; an adopted session knows none.
kstuff check (no mount waits on it or is skipped by it): a launch of a fake-signed title (folder and pkg titles;
an installed one unless its app.pkg, from the `.done` stamp's "source", has a retail header,
`installed::retail_of`; ponytail: an ext install without app.pkg counts as fake-signed) is kstuff's proof. Its exec
means kstuff works: when `sys::kstuff_loaded` says no at that moment, logged once per run `kstuff probe got no
answer but <TID> started: this kstuff build does not answer KEKCALL_CHECK (rax=.., carry=..)`, and the probe is
not trusted for the rest of the run. When the sandbox goes, or 11 s (`PENDING_TIMEOUT_MS`) pass after it was seen,
without an exec and the probe does not answer: logged with the raw probe values and toasted (`notify`, read from
the settings file) `Kraken Mount: <TID> did not start: kstuff is not running` (`i18n::kstuff_missing`); only
logged when the probe was found wrong earlier in the run. Adopted sessions get no check.
PS4 session (`scan::ps4`): no fakelib overlay, no backport/NSFS redirects, no `mount_fonts`, no kstuff "not running" toast; a PS4 folder game gets nothing mounted in its sandbox either (its `fakelib/` is empty by `overlay_off`); a fake-installed one (`.done` kind `ps4pkg`) gets nothing mounted in its sandbox (`mount_data` returns first), the session only tracks the process. It still counts as running (`.done` stamp).
When a session's cleanup ends, `register::spawn_snd0info(<TID>, 0)` (own thread).
No overlay when neither layer applies. An empty `fakelib/` keeps the session: for an `overlay_off` title (`.ampr` has
`"overlay_off": true`, `cache::overlay_off_state`; every PS4 title, which gets not even the fonts) only the fonts are mounted, else `mount_data` runs as for a
title whose overlay mounted (`/data`, drive aliases, fonts, and for a non-installed title the writable `/app0` and
`/app0/kraken`), on the fast path, the exec pass and an adopted session alike (an installed title still gets its backport redirects).
A title whose `.done` kind is `installed` (`cache::stamp_kind`) gets the fakelib overlay, the `/data`, USB and
font nullfs mounts and the backport redirects below only: no writable `/app0` (there is no `/system_ex/app/<TID>`
of ours), no `/app0/kraken`; `/app0` stays the system's mount, with the backport's loose files redirected into it.

Installed title with a backport (the `.done` stamp's `kind` is `installed` and it has a `backport`,
`cache::stamp_backport`; the `backports` setting off leaves it out): the backport's loose files go into the
sandbox's `/app0` through NSFS redirects (port of SMP 1.7 `sm_pkg_backport.c`). `/dev/nsfsctl`, ioctl
`0xC0406E00` create / `0xC0406E01` delete, 0x40-byte descriptors (scope unconditional, budget bigapp). The
plan (`nsfs::plan`) walks the backport against `<sandbox>/app0`: a regular file is a PLAIN redirect, a
directory app0 lacks (ENOENT) one OVERLAY redirect, a directory app0 has is walked into, a directory where
app0 has a non-directory fails (ENOTDIR); other entries (symlinks) are skipped. Only `fakelib`/`fakelib2` at
the backport's root are left out (they feed the common/lib overlay through the cache); dot files are
redirected. At most 256 redirects (E2BIG) and 64 levels (ELOOP); any failure creates nothing (a create that
fails rolls back every redirect made; one that cannot be deleted stays for the cleanup). No toast on failure,
logged with the title id, backport and app0 path.
When: Kraken has no ShellCore sandbox-ready hook. The redirects are made as soon as the sandbox's own
`/app0` is an nsfs mount (`f_fstypename` nsfs, `f_mntonname` the path) and it is the only nsfs `app0` among
`/mnt/sandbox/<TID>_<n>` (SMP `resolve_pkg_app0_path`; two: EBUSY): checked every 1 ms in the fast-path
wait (up to 3 s, also when the fakelib is empty), then every 10 ms until the exec, then once in the exec
pass (after the eboot.bin is loaded: too late for it, logged as "after exec"). Given up 11 s after the
sandbox was seen without an exec. The log line gives the count, `sandbox`/`poll`/`exec`, the ms since the
sandbox was seen and before/after exec. A missing backport or an app0 that never becomes nsfs is a quiet
skip (one log line at exec). The backport is read live at each launch: its loose files are no cache input.
Namespace identity: app0's `st_dev` + statfs `f_fsid` at creation. Cleanup (the session's `unmount_pass`,
after the exit or when the sandbox dir goes; never forced): the redirects are deleted newest first only while
that same namespace is still at app0 (ENOENT/EINVAL count as deleted); a namespace no longer in the mount
table released them; one still mounted elsewhere (covered) is EBUSY and retried like a busy unmount, then
kept. Other errors keep them, logged. An EBUSY delete is replaced by a later non-EBUSY one (SMP
`cleanup_session_locked`), so a session with one busy and one failed delete keeps its redirects at once instead of
retrying for 10 s. The records live in a static (`nsfs::ACTIVE`, keyed by sandbox dir),
so a restarted watcher's adopted session still releases them; no new redirects after a restart
(ponytail). A new payload process knows none: the sandbox teardown releases them with the namespace.
ampr_installed off (`cache::ng_dropped`: the `.ampr` state's `ampr` is `"drop"`), with or without a backport:
the same session also redirects every `libSceAmpr.sprx` (any case) the install has in `/app0/sce_module`,
`/app0/fakelib` or `/app0/fakelib2` to the system's `/system/common/lib/libSceAmpr.sprx` (PLAIN,
`nsfs::hide_ampr_plan`), and the backport's own `libSceAmpr.sprx` is not redirected; nothing when the system file
is missing. The system replaces its first nsfs `/app0` a few ms after mounting it (the namespace check answers
EBUSY, the first one can list empty), so before exec an `/app0` without `eboot.bin`, two nsfs `/app0`s at once or
that EBUSY (`Applied::NotReady`) is tried again, quietly; at exec, the last try, it is logged. Any other error stays
final (a failed create's partial rollback is never retried into a `Done`). ponytail: a backport dir redirected whole (OVERLAY) keeps a `libSceAmpr.sprx` inside it. A backport
redirect still recorded (live or kept after a failed delete) blocks deleting that backport
(`launch::backport_in_use`, SMP `sm_pkg_backport_source_is_in_use`): `/api/backport/delete` answers 409 EBUSY.
A record counts as in use while its namespace is live or cannot be verified; one whose namespace is verified gone
(app0 no longer that nsfs and no nsfs with its fsid in the mount table) is dropped by the in-use check itself, so
a record kept by a failed cleanup or left by a sandbox that went while no watcher ran stops blocking the delete
once the namespace is gone (SMP `prepare_session_locked` reclaims such slots).
A failed mount-table read is never taken as a gone namespace (EIO, kept).

## Installed games (`src/installed.rs`)
PS4 titles (`CUSA`): name and version fall back to `/user/appmeta/<TID>/param.sfo`, then `/system_data/priv/appmeta/<TID>/param.sfo`, when `param.json` is missing.
Last, the clear `param.sfo` entry of the install's own `app.pkg` (`scan::cnt_file`; its `TITLE_ID` must be the title id):
32 PS4 games installed on extended storage (FW 13.60, issue #160) had none of the appmeta files above. `GET /icon` and
`GET /pic` read their images from that `app.pkg` the same way.
A title is installed when `/user/app/<TID>/app.pkg`, `/mnt/ext0/user/app/<TID>` or `/mnt/ext1/user/app/<TID>`
exists (and, for the internal copy, is not a symlink: a symlinked `app.pkg` is a PS4 fake install's hold link, a real install's is a regular file; checked in that order, `copy_in`; only ENOENT/ENOTDIR counts as absent, any other stat error as present;
the same test `register::is_ours` uses) and there is no marker `/data/krakenmount/installing/<TID>`. The marker is
an empty file, written before a fresh base package goes to the console installer and removed only on reported
success. A marker left behind (failed, cancelled, payload killed) means not installed: the FPKG keeps winning and
mounting, and the UI shows "Install failed" with Reinstall.
Listing (`list`, once per scan pass): one `read_dir` of each of `/user/app`, `/mnt/ext0/user/app`,
`/mnt/ext1/user/app`. Skipped: ids failing `scan::valid_tid`, `KRKN00001` (the tile), titles with a marker, and
`/user/app` entries whose `app.pkg` is a symlink (a PS4 fake install, `ps4fake.rs`), or stats ENOENT/ENOTDIR (Kraken's staging, an ext install's stub; the rule of
`copy_in`); any other stat error lists the title with size 0 and logs it. The first base wins for a title
id. Name and version from `/user/appmeta/<TID>/param.json` (`parse_installed` via `scan::parse_param`); only games:
`applicationCategoryType` 0 or missing (apps, 65536 ... skipped); a missing or unparsable param.json still lists
the title (rank 0, so an FPKG of it never registers or mounts over the install), with the title id as its name and
no version, logged once per run per title (ponytail: a non-game app without a readable appmeta is listed as a game). Size: `app.pkg`'s length; an ext copy without `app.pkg`: its du (walked every pass,
ponytail).
Retail badge (`retail_header`): the first 8 bytes of `app.pkg` (ext copy: `<dir>/app.pkg` if present, else not
retail) start with `\x7FFIH` and byte 5 (the signed byte) is not 0x00; debug FPKGs carry 0x00. Unreadable or
another magic: not retail.
Installed titles are never deleted or hidden by Kraken Mount, and uninstalled only through `/api/uninstall`
(the console's own uninstall): `/api/delete`, `/api/hide` and `games/uninstall` answer 409 for them; Launch and the backport delete stay allowed.

## Install (`src/install.rs`, `ps5/installer.c`)
What: a library FPKG game (`game`; `update` when the title is already installed: the `.pkg` duplicate of an
installed title), or a patch/DLC package of `ScanResult.packages`. A patch needs its game installed; a DLC installs
regardless. One job thread, started by `enqueue` when none runs, exits once the queue is empty (both decided under the queue lock); the queue is in memory (a restart
forgets it; an update, patch or DLC Sony already accepted continues and shows as installed once Sony finishes; a
fresh base game keeps its marker, so it shows "Install failed" until Reinstall clears it, see the marker ponytail below).
Per job: wait while a game runs (phase `wait`); free space `statfs("/user")` available >= size + 10%, else
`not enough space on the internal SSD (<need> GB, <free> GB free)`. A fresh base game (`game`): `busy_tid` = its
title id (the scan reserves it), then under `State::work`: the marker, then, when `register::is_registered` and
`register::is_ours` is Ok (checked first: the console's own copy from an earlier failed install is never unmounted),
`register::unmount_title` (never MNT_FORCE; failure = error) and `register::uninstall` + `register::forget` (failure = error), so the real install gets a clean
title id. On such a failure, or a cancel before the submit, the marker is removed only when this run wrote it: a
marker of an earlier failed install stays, so the title keeps "Install failed" and Reinstall. An `update`, patch or DLC writes no marker (it would make the installed title count as not installed).
Serve: `http://127.0.0.1:8097/pkg/<16 hex token>/<SMP-encoded file name>` (`game.pkg` when the URL would pass 127
bytes, Sony's MetaInfo limit). `web::handle` hands a loopback `GET|HEAD /pkg/...` to `install::serve_conn`:
keep-alive, 200/206/416, `Content-Length`, `Accept-Ranges`, a fixed past `Last-Modified`; a wrong token or method,
or no running job, is 404. The file is opened once per connection; its (dev, ino, size, mtime) is checked at open
and every 5 s: a replacement fails the job `<path> changed while it was being installed`.
Submit (`submit`, installer.c `km_pkg_install`, a port of dump-forge `forge_pkg_install` with the SMP ABI and its
`_Static_assert`s): save authid/caps/attrs; the authid is swapped only when the saved one reads nonzero (else the
note says `can't read the authid (not swapped)` and the ShellCore retry is skipped); SYSTEM authid 0x4801000000000013, caps 0xff x16, attrs[0] 0x80;
`sceAppInstUtilInitialize` once (never terminated; a failed one is retried by the next call; `km_pkg_status` and
`km_addcont_installed` also run it, under the lock with the credentials swapped, when no install has initialized it yet);
`sceAppInstUtilInstallByPackage`; on 0x80B22404 retried as ShellCore 0x3800000000000010 (`info` and `playgo` zeroed again first); creds restored (authid
retried 3x). The native codes and credential failures come back as a note, logged `install <name>: <url>: <note>`.
Status, addcont status and cancel run under the same swap. ponytail: the swap is process-wide (`getpid()`): while
it is held (every 500 ms status poll, every DLC check), the web, scan and launch-watcher threads make their
syscalls (nmount, unmount, app.db writes) with the SYSTEM authid, all caps and attrs 0x80; not seen to matter. One pthread mutex covers every sceAppInstUtil call of
the payload: installer.c takes it itself, register.rs through `install::AppInst::lock()` around its Initialize,
AppUnInstall, AppInstallTitleDir and AppInstallAll (not reentrant; an InstallAll holds status polls for its time).
Progress: bytes served / `.pkg` size (phase `download`), then `sceAppInstUtilGet[Patch]InstallStatus` every 500 ms
(phase `install`). Done (SMP rules): an error code or status `error` fails, an empty status fails (`no status`);
`none` = a DLC with its installed record, or a patch after a full download seen by a poll or every byte served (a
small patch can retire between polls), still only with its base playable/completed and its installed
`app.pkg`/`patch.pkg` stamp changed, else wait (30 s start timeout); a status rc before the first successful
status poll also waits (the 30 s start timeout, error `the installer showed no task for <cid> in 30 s (status rc
0x...)`), after it a status rc fails the job; a task 0 for a non-fresh kind
waits until the shared terminal record changes; `completed`, or `playable` with downloaded >= total (no native
total: every byte served, base only); a DLC only once `addcont_installed` (rc 0x80E90004 = not yet). No request,
byte served, or change of the native status/downloaded for 900 s fails the job (`the installer asked for no
byte and showed no progress in 900 s`).
Success: marker removed (base), the source deleted when `install_delete_source` is on, scan woken. Cancel or
failure: serving stops, `cancel_native` (sceAppInstUtilCancelInstall) only for a fresh base install with no console copy (task type 0,
kind `game`: the call addresses the base application, SMP), the marker stays, the result (`cancelled` or the error
text) is kept per source path: the worker records it and clears `current` under the jobs lock as soon as the job
returns, so a cancel after that finds nothing running. ponytail: a pipelined request's bytes after the first head are lost; a patch's
result is a changed stamp, without SMP's parse of the new file's content id and version; no copy-only check; the
token falls back to the clock and pid when `/dev/urandom` is unreadable; no connection cap. The job kind is checked again
when the job starts (a second copy queued behind a fresh install of its title runs as `update`). A base install over
a marker whose console copy exists (`installed::copy_in`) counts as a reinstall for the status rules: the pre-submit
snapshot is taken, an unchanged terminal record is not read as done, and a failure or cancel does not call
`sceAppInstUtilCancelInstall`. "Fresh" (marker, Busy, prepare_base) stays "kind game and not `is_installed`". `/api/quit` and `/api/self_update` refuse (409) while an install runs or is queued
(`install::active`). ponytail: a marker left by a crash mid-install is never cleared on its own (Reinstall clears it).
PS4 title: a PS4 base `.pkg` is listed in `packages` as `PkgKind::Base` (an `installable` row of kind `game`, kept once the installed version is not older). The UI shows it as a Library card, not on the Install screen: `/api/state` adds one game entry per such package (web.rs `ps4_pkg_card`: `kind: "pkg"`, `status: "package"`, `install_only: true`, `ps4: true`) until the title is installed at its version; its sheet has only Install. A package that is a `Kind::Ps4Pkg` game gets no such card (it is a normal game card, kind `ps4pkg`); its sheet's Install button queues a real install of the same `.pkg` (`post_install` finds the game by path). A base install of a fake-installed title (`ps4fake::registered` or its hold dir exists): in `prepare_base`, right after the marker is written, `ps4fake::remove` (unmount, uninstall, hold dir; the installer would write through our nullfs); a failure fails the job with its text (marker removed when this run wrote it); the running job (`install::busy_tid`) keeps the scan from fake-installing it again, and afterwards `Installed` (rank 0) wins. A PS4 patch `.pkg` of a title that is only fake-installed is refused with "install the game first" (`admit`: `is_installed` is false for it). `/icon/` and `/pic/` read the art from the package's clear CNT entries (`scan::cnt_file`). An official (retail) patch (`Package.retail`, `pkg_retail` in `GET /api/install`; `scan::read_retail`: PS5 a non-zero signed byte at header offset 5, PS4 an outer PFS superblock signature that does not hold for the all-zero passcode, as ps5upload-fpkg `ps4_pkg.rs`; a package without an image or without a PFS superblock (magic at offset 8) is not flagged, DLC never) gets a warning on its Install row unless the installed copy is retail: the console installer refuses it over a fake-signed base (0x80F00633). The install stays allowed. A PS4 patch needs the base installed, as a PS5 one
(on a registered-only title the installer's merge step fails with 0x80020002). DLC as for any title. A PS4 base, update or patch `.pkg` (not DLC) whose header or `param.sfo` fails the fake install's checks (`ps4fake::install_refusal`, `sfo_check`) is refused by `install::enqueue` (400) with the reason, since such a param.sfo can power the console off, and checked again when its job starts (`install::run`; the file may have changed in the queue). The check goes by the `\x7FCNT` header, not the title id, so a non-CUSA PS4 package gets it too. A package that cannot be read is refused too. `sfo_check` reads every param.sfo entry; a count the file cannot hold fails it.
Installing a debug FPKG needs kstuff, fpkg-enable and ppr-patch on the console; the installer's error codes are
shown with dump-forge's hint texts.

## Crash report (`src/crash.rs`)
When an app crashes, the console writes `/user/devlog/system/sce_coredumps.0/<TID>_<n>/` (also seen as
`/devlog/...`) with `prosperocore-<n>-0x<pid>-<process>.prosperodmp` inside, and deletes the folder
seconds later. No thread or watch of its own: the launch watcher's NOTE_EXIT for a game we mounted (an
exit-spawned ELF included) logs the exit status from the event's data on the `exit pid=...` line
(`exited with N` or `killed by signal N`), then reads that folder once for `<TID>_*` folders holding a
dump with that pid. If none is there yet, it looks once more when that session's cleanup ends (0.4 to
3 s later), and logs `pid=... killed by signal N; no crash dump ...` when a killed game left none. A
match logs `<TID>: crashed (<process>, <status>), dump found at exit|<ms> ms after exit; the console's
crash dump: <folder path>` and is kept as the title's last crash in `/data/krakenmount/crashes.json`
(`{"<TID>": {at, process, folder, status}}`, temp file + rename), so it survives a payload restart or a
reboot. Not in the game's cache: for a pkg the cache is /app0, so the game would see the file.

## Files (`src/files.rs`, the Files tab; port of ps5-dump-forge's file manager)

Browse, make a folder, and copy / move / unpack / delete as one job at a time (`JOB`; a second start is 409, as is a
start in rest mode; mkdir and rename stay out of the running job's paths).
Changes only on `/data`, `/mnt/usbN` and `/mnt/extN` (listing too), and only while a drive is mounted there (an
unplugged `/mnt/usbN` is a folder on the system disk); one entry at a time, no include/exclude here. NTFS volumes and
network storages (`ntfs://`, `net://`) are served too: see "Network storages and NTFS" for their rules.
A target that exists is refused (`already exists; nothing is replaced`) unless the job asks `replace`.

- Refused for every change (`rule`, `check`, `target`): a path that is not plain absolute (`..`), outside those
  drives, a drive root, a link, a file that is neither file nor folder, `/mnt/extN/user` (installed games),
  the root of a volume (its device differs from
  its parent's), a folder with another volume mounted inside (`mount_inside`, as `remove_dir_all` would empty
  it), an image or folder holding an image ShadowMount+ has mounted (`/mnt/shadowmnt`, fails closed).
- Delete and move also refuse what Kraken Mount holds (`web::files_guard`, at, inside or above): every library
  game's source and mounted folder (the game sheet's Delete does the unregister), image mounts and their image
  files, a queued or running install's `.pkg`, the caches (`/data/krakenmount/caches`), the `installing` markers and
  the saved copy `kraken-mount.elf` and its `bundle/` dir; each also as resolved (links above it). Writing (copy, unpack, mkdir, move target)
  is refused at or inside them.
- Move is `rename` on one device (the device is compared again right before each rename: a cross-device rename can
  panic the PS5 kernel). To another device it is a copy, then a delete of the original only once the copy is whole
  (`Way::Copy`; a source holding a link or special file, which a copy skips, is refused first; a failed or stopped
  copy keeps the original). Renames never replace (`rename_new`; FreeBSD has no no-replace rename): a file goes by
  link(2) + unlink (EEXIST), a folder onto an empty folder made first; a link or a drive without link(2) (exFAT)
  looks, then renames (ponytail: an entry made in between is replaced). A target inside the source is refused. Rename (`rename`, synchronous) is a move to a plain name
  (no `/`, not `.`/`..`) in the same folder with the same refusals, never a replace, also refused at, inside or
  above the running job's paths; a case-only rename (the drive finds the old name at the new, `recased`) goes
  through a temp name.
- Replace (`merge_plan`, port of dump-forge delete.rs `move_`/`plan_merge`/`replace_refusal`), copy and move only:
  a file replaces a file, a folder is merged into a folder (entries moved or copied in, a clashing file replaced,
  a clashing folder merged recursively); any other clash (a link, a special file, a file vs a folder, the source
  itself, a folder holding the source) refuses before anything changes. Each replaced file is refused as a delete
  (`check` with change); each folder merged into must be on the target's drive and pass `rule`. A copy writes a
  replaced file beside it (`.kraken-copy-<pid>-<n>`, removed on failure) and renames it over; a new entry is never put
  over one that appeared since the plan; a failed merge keeps what it already moved or copied.
- Listing: `free`/`total` of the folder's drive (statfs); `mounted` per entry: at a `files_guard` path, or a file
  (not a link) whose ShadowMount+ stem is mounted (every image when its mounts can't be read).
- Copy: regular files and folders, links and special files skipped; free space checked; files made with O_EXCL and
  folders with mkdir, so a target that appeared is never written into; a failed or stopped copy removes what it
  made, never what was there. A copied file keeps its source's mode. Unpack: the image (`.exfat`, `.ffpkg`, `.ffpfs`,
  `.ffpfsc`, PS4 `.pkg`) is read by the same readers as `image/probe.rs` (no attach, no mount) into a new folder, 4 MiB
  reads, files 0777 (an `eboot.bin` without the exec bit fails to spawn, errno 13), a path that leaves the folder
  refused; a failed or stopped unpack removes the folder it made.
- Delete removes bottom-up without following links or entering another volume (the path itself checked again for
  a mount at the start); a stop leaves what is left. Errors name the path (log and job).
- The job: `{id, op, from, to, state: running|done|error|cancelled, done_bytes, total_bytes, done_files,
  total_files, current, error}`; the last one stays until the next starts. `/api/quit` is 409 while one runs.

## Network storages and NTFS (`src/netfs.rs`, `src/netfs/`)

Two kinds of storage outside the console's mounted file system, served by one set of calls (`netfs::list`, `stat`,
`open`, `create`, `mkdir`, `rename`, `remove`, `rmdir`, `free_space`) that the Files tab, the install server and the
package scan use; a local absolute path goes to std::fs through the same calls.

- Paths: `net://<id>/<rel>` (a saved network storage, `id` = `n1`..) and `ntfs://<vol>/<rel>` (an NTFS volume, `vol` = its
  device name: `da1s1`, `da1p2`, `da1`). One trailing `/` is ignored; an empty, `.` or `..` part, or one holding `\` or
  NUL, is refused. A name a server lists that is not one plain component is left out of listings shown to the user and
  of the package scan; a Files job that meets one fails before changing anything (`netfs::list_raw`). Server-side links
  (SMB reparse points, FTP entries that are neither file nor folder, NFS symlinks and special files) are never listed,
  so no walk follows one.
- Saved storages (`store.rs`): `/data/krakenmount/network.json` (0600), a JSON array of at most 9 `{id, name, protocol
  smb|ftp|nfs|flink, host, port (0 = 445/21/2049/9883), user, pass, packages, flink}`. The password and the FLINK record
  are never returned by an API or logged. An edit keeps the saved password only when protocol, host and port are unchanged;
  an edit or a Forget takes `install::hold_drive("net://<id>/")` first and is refused (409) while a Files job uses it.
  `packages` is an optional folder on the storage whose packages join the Install lists.
- Auto-connect: `store::start()` (main.rs, after the web server is up) runs thread `netfs` on a 5 s tick; it never blocks
  start-up. Each tick: `ntfs::rescan()`, then every storage is checked (online and offline alike every 30 s, at once at
  start, on Refresh and, for that storage only, on its save or pairing) by listing its root over a cached session. A refused login (PermissionDenied) is not
  retried until the storage is edited or Refresh is pressed, so a NAS never locks the account (web calls fail at once with it too). A re-pair of a saved storage is refused while a job or install uses it, as an edit is. Status (memory only):
  online, error, checked, free, pkgs. The packages folder is scanned right after a storage first comes online, then every
  15 min and on Refresh (depth <= 4, <= 5000 entries, `*.pkg` through `scan::package_at`; the limit holds inside a folder too); a scan that finishes after the
  storage was forgotten or edited is dropped. It pauses while `shutdown::stopping()`. ponytail: storages are checked one
  after another, a dead one delays the rest by its timeout.
- Sessions: one cached per storage. A connection-class error (reset, aborted, broken pipe, EOF, timeout, would block, not connected)
  drops that session (by identity, so a late error of an old one keeps a newer); the next call reconnects. A storage
  found offline in the last 30 s fails a web request at once instead of waiting on the dead server.
- SMB (ps5-dump-forge-smb, SMB2 2.0.2/2.1, guest without a user): root = the shares, `<share>/<path>`, rename inside one
  share. FTP (ps5-dump-forge-ftp, plain FTP, EPSV): reads by REST+RETR on the shared control connection, an upload on its
  own; no free space. NFS (ps5-dump-forge-nfs, v4.1 then v3): root = the exports as a folder tree (`/srv/nfs` shows as
  `srv` > `nfs`), or the server's tree when it exports `/`.
- Dump Forge (`flink.rs`, ps5-dump-forge-flink): Kraken Mount pairs as a FLINK v2 requester only (it dials, never
  listens; local addresses only). Identity `/data/krakenmount/connect/node.key` (32 random bytes, 0600; key id = Dump
  Forge's BLAKE3 derivation); Hello name "Kraken Mount", platform "ps5", port 0. `pair(host, port)` (thread `pair`):
  refused when 9 storages are saved and none is that host:port (the peer would keep a pairing we can't save); the
  commit/reveal handshake, the six-digit check number shown while the Dump Forge user approves (peer timeout 60 s, ours
  65 s), one `info` request, then the storage is saved with `{id: peer key id, secret, platform}`. States connecting,
  waiting, done, denied, failed, cancelled; one pairing at a time, a newer `pair` call is never touched by an older thread.
  A re-pair needs Kraken Mount forgotten on the Dump Forge first. A session keeps one control connection, pinged every
  4 s. Files: list `fs_list` (links and special files left out), stat `stat`, open `read_open` + lane `read`s (8 MiB max,
  BLAKE3-checked) + `read_close`, create = `create` of `.<name>.kraken-part`, lane `write`s (one in flight; a lane idle
  6 s is joined again), `sync`, `close`, `rename` to the name; dropped unfinished = `remove`; mkdir `mkdir`, rename
  `move_path` (no replace), remove/rmdir `delete_path` (rmdir only for an empty folder). Requests from the peer are refused.
  ponytail: a write whose session drops is not resumed (Dump Forge reattaches), the copy fails.
- NTFS (`ntfs.rs` over NTFS-3G through `ps5/ntfs3g.c`, built from a pinned source with `vendor/ntfs-3g`'s patch; raw disk
  and partition scan from the vendored PS5-NTFS-BROWSER `bdev`/`part`, `vendor/ntfs-browser`, byte for byte; SHA256SUMS
  checked by `ps5/build.sh`): every rescan lists `/dev/da<N>*` nodes that back no mounted file system (the mount table's
  `f_mntfromname`), reads the partition table and NTFS boot sectors and mounts each NTFS partition. A node without NTFS, or
  a second view of a mounted volume, is not probed again until it disappears; one that can't be opened is retried 5 times.
  A clean volume is writable by default; a dirty, hibernated or pending-journal one stays read-only with the driver's
  reason; the USB tab's switch turns writing on (refused with the reason) or off (flushes). The driver creates files (at
  their exact size), folders, and deletes files and empty folders, and renames or moves files and folders inside one
  drive (never over an existing name; a replace goes through the same aside-rename as on a network storage). `ntfs_sync` after each finished file. Writing can't be switched off while a Files job
  uses the drive. Eject = sync and drop the volume (the node stays out until replugged). Shutdown, Stop and rest mode:
  `shutdown::release` first cancels a Files job on an NTFS drive (waits up to `SLEEP_EXIT_TIMEOUT`, 5 s), then `ntfs::release_all` switches
  writing off (a late write fails with EROFS), syncs and drops every volume. Rescan does nothing while stopping or asleep
  (read under its lock) or when the mount table can't be read, so it never opens a device that backs a mounted drive.
  A file with the Windows reparse-point attribute (WOF-compressed, deduped, a cloud placeholder) is not read: the open
  fails with "a Windows reparse point (compressed, deduped or a link): not read", so a copy or move never takes its
  empty plain data. Any write (create, mkdir, rename on either side, remove, rmdir) whose path starts at `$Extend`
  (any case) is refused as NTFS metadata.
- Files tab (`files.rs`): `list("")` adds every NTFS volume and every online network storage after the local drives
  (`kind` net|ntfs plus `protocol`, `online`, `writable`, `dirty`, `reason`). A storage folder lists folders first then
  by name, capped at `LIST_MAX`; `total` null, `parent` "" at the storage root. mkdir and rename go through netfs and
  never replace; a storage root, an SMB share, and an NFS export or a folder above one (`netfs::is_root`) are never
  renamed, moved, deleted or replaced as a whole. The protected set (`web::files_guard`, e.g. a queued install's
  package) applies to storage paths too. A case-only rename on a storage is refused, and so is a case-only move on a network
  storage (its server finds the old name at the new); on NTFS a case-only move is let through and renames. A move with
  replace between two network storages is refused whatever their hosts (a NAS saved by name and by IP is one folder, and
  the copy's delete would remove what it replaced). A move between two SMB shares (compared case-insensitively) or two
  NFS exports of one storage is a copy and a delete, not a rename. Jobs with a storage side keep every check
  of their local side. Delete of a storage tree = list/remove/rmdir bottom-up with a cancel check per entry. Move on one
  network storage = `netfs::rename` (a merge = per-entry renames); across storages, or between the console and a storage,
  = copy, cancel check, delete the source. Unpack with a storage side is refused. A copy streams 4 MiB pieces with the
  same progress and Stop as a local copy, checks free space when known, removes the partial target on failure or Stop
  (not when the name was taken meanwhile by another file), and creates console files 0777 and fsyncs them. Replacing a
  file on a network storage (a copy, or a merge on one storage) never leaves the target missing: the new file is written
  as `.kraken-copy-<pid>-<n>`, the old one is renamed aside to `.kraken-old-<pid>-<n>`, the new one renamed in, then the aside one
  removed; a failed rename puts the old one back. `files::uses(prefix)` (the running job touches the prefix) guards Forget and
  NTFS eject.
- Install (`install.rs`, `scan.rs`): the stamps and the content id read through netfs, local and virtual alike; the Range
  server reads a local package from its own opened file (fstat against the stamp) and a virtual one through netfs; a virtual package's stamp is its size and mtime. `scan::package_at(path)` classifies any `.pkg` (base, patch,
  DLC, PS4) through the same readers as the scan (memoized by path, size and mtime). Delete-source-after-install of a
  network package only for a `.pkg` strictly inside its storage's packages folder; NTFS packages are never deleted.
  A virtual package that a Files job is still writing is refused (409). ponytail: a virtual stamp has no inode, so a
  same-size swap within the same second during an install goes unnoticed.
- `install::hold_drive` holds one drive at a time (USB eject, NTFS eject, Forget, edit): a second hold is refused (409).

## Shutdown (`src/shutdown.rs`, port of SMP `sm_shellcore_flags.c` + the `main.c` teardown)
- Trigger: a thread started before the scan loop opens the event flag `SceSystemStateMgrInfo`
  (`sceKernelOpenEventFlag`) and polls it every 100 ms (`sceKernelPollEventFlag`, all bits, OR); state = pattern
  & 0xFFFF. Entering `SHUTDOWN_ON_GOING` (100) logs the line and runs `release_all` once, then the thread ends.
  The flag not opening is logged once and the thread ends (no shutdown handling, nothing else changes).
- Rest mode (SMP `sm_shellcore_flags.c` states, `main.c` `request_runtime_sleep_mode`; no ShellCore patch):
  entering `SUSPEND_ON_GOING` (300) or `MAIN_ON_STANDBY` (500) while awake, in order: sets the sleeping flag
  (`shutdown::sleeping()`; `stopping()` is true too, so register and image mounts refuse and the scan loop starts
  no pass), `launch::log_rest_mode(true)`, `launch::prepare_sleep(5 s)` (SMP `GAME_SLEEP_EXIT_TIMEOUT_US`; titles
  left are logged), `files::cancel()` and up to 5 s for the job to end, then `release_all`'s work filtered: only the titles `storage::usb_backed`
  (same `ours`/running filters, `lock_stacks` taken once, never MNT_FORCE), the PS4 fake installs whose hold link
  points to an ejectable drive (`storage::on_ejectable`; ps4mount's "Stop (before rest mode)", #162; a running one is
  USB-backed too (`storage::usb_backed` follows the hold link), so prepare_sleep kills it first; one still in `running`
  or whose PFS the system still holds is retried every second for `SLEEP_EXIT_TIMEOUT`, then stays and is logged) and `image::release_unused` keeping every
  image mount whose image file is not on an ejectable drive (an inner image followed up to its container). While
  asleep: a queued install does not start (polled each second), `get_retry` (ng update, self-update check) waits,
  and the auto-remove timers are cleared each second, so they restart at wake. The return to `WORKING` (1000)
  while asleep starts a 10 s grace (SMP `RUNTIME_RESUME_GRACE_US`; a new sleep edge in it cancels it); then the
  flag clears, `launch::log_rest_mode(false)`, the scan loop is woken and its next pass mounts images, stacks and
  fake installs back through the normal path. The poll stays every 100 ms (SMP slows to 500 ms asleep).
- `release_all`: sets `shutdown::STOPPING` (the scan loop starts no pass and stops a running one before its next
  title; it stays set until restart), waits up to 3 s for `State::work` (logged and done without it otherwise:
  a build under way can no longer mount: register refuses while stopping; `release_all` takes `lock_stacks` once
  so a mount in progress finishes first), then `register::unmount_title` for every `/system_ex/app/<TID>` whose
  top is ours by main's `ours` rules (a nullfs/unionfs of the title's cache dir, a scan root or a backport dir;
  `register::controlled_titles`; another tool's layers stay), skipping the launch
  watcher's `running` titles; then `ps4fake::release_all(running, only)` (`only` takes every package; in rest mode see above): the nullfs at `/user/app/<TID>` whose `from` is our hold dir, never forced, not while the title runs or `/mnt/sandbox/pfsmnt/<TID>-*` exists (rest mode retries a busy one first, see above); a title skipped above because its game was running is unmounted now when that game has ended meanwhile (rest mode kills it; the launch watcher's `running` is read again, and the "left" set is taken after); then `image::release_unused` with an empty keep set and the running list (inner
  images first; an image with a title layer still on it, or a running title's, stays). Summary line: titles
  released/left, PS4 fake installs released/left, images released/left.
- Never touched: a foreign top or a layer under it, `/user/app` sources, a running title; never MNT_FORCE (EBUSY =
  a running game, left and logged). The process does not exit at shutdown: the launch watcher still unmounts a
  game's sandbox mounts at its NOTE_EXIT (left there, they hang ShellCore's teardown).
- The UI's Stop (`/api/quit` body `shutdown`) runs `release_all` before it exits; a newer copy's quit does not
  (it reuses the mounts).

## Module interfaces (contract between modules; keep these names)
```rust
// sys.rs (the one write-to-temp-then-rename: config, crashes, ampr index, scan memo, last pass, self copy, ng, PS4 install files, toast icon)
pub fn write_atomic(path: impl AsRef<Path>, tmp: impl AsRef<Path>, bytes: &[u8], mode: Option<u32>, sync: bool) -> io::Result<()>; // mode None = 0666, sync = fsync before the rename, tmp removed on failure

// memo.rs (Fast start: the disk copy of the scan's read memos)
pub const PATH: &str = "/data/krakenmount/scan_memo.json";
pub type Stamp = (u64, i64, u32);                            // size, mtime seconds, mtime nanoseconds
pub fn stamp(size: u64, mtime: std::time::SystemTime) -> Stamp;
pub fn get(kind: &str, path: &std::path::Path, st: Stamp) -> Option<serde_json::Value>; // only for the same size and mtime
pub fn put(kind: &str, path: &std::path::Path, st: Stamp, v: serde_json::Value);        // on disk at the next save
pub fn save();                                               // end of scan::scan; writes only when something was put
pub fn strs(v: &serde_json::Value, n: usize) -> Option<Vec<String>>; pub fn hex(b: &[u8]) -> String; pub fn unhex(s: &str) -> Option<Vec<u8>>;

// config.rs
pub const CONFIG_PATH: &str = "/data/krakenmount/config.toml";
#[derive(Clone, PartialEq, Debug)]
pub struct Settings { pub scan_paths: Vec<String>, pub exclude: Vec<String>, pub include: Vec<String>, pub inject_ampr: bool,
  pub ampr_installed: bool, pub ampr_installed_on: Vec<String>, pub ampr_installed_off: Vec<String>, pub install_delete_source: bool, pub add_emulators: bool,
  pub playgo_off: Vec<String>, pub overlay_off: Vec<String>, pub ampr_off: Vec<String>, pub ampr_auto_update: bool,
  pub backports: bool, pub scan_interval_secs: u64, pub stability_wait_secs: u64, pub scan_depth: u8, pub low_space_gb: u64,
  pub auto_remove_missing: bool, pub auto_remove_delay_secs: u64, pub notify: bool, pub log: bool, pub debug: bool, pub web_ui: String,
  pub ui_theme: String, pub ui_scheme: String, pub ui_sidebar_collapsed: bool, pub ui_lang: String,
  pub fan_on: bool, pub fan_target: u8, pub fan_scope: String, pub fan_reapply: bool, pub fan_restore_exit: bool,
  pub fan_restore_stop: bool, pub fan_per_game: bool, pub fan_games: Vec<String>, pub image_sector: Vec<String> }
pub const UI_THEMES: &[&str]; pub const UI_SCHEMES: &[&str]; pub const UI_LANGS: &[&str]; // the ui.html LANGS codes
pub const FAN_SCOPES: &[&str]; pub const WEB_UIS: &[&str]; pub const FAN_STOCK: u8; // 91
pub fn fan_value(v: &str) -> Result<u8, String>;            // 50..80 or FAN_STOCK
impl Settings { pub fn fan_target_for(&self, tid: Option<&str>) -> u8; // fan_games entry when fan_per_game, else fan_target
  pub fn ng_folder(&self, tid: &str) -> bool;                // inject_ampr and not in ampr_off
  pub fn ng_installed(&self, tid: &str) -> bool; }           // ampr_installed_on/off entry, else ampr_installed
impl Default for Settings
pub fn load() -> Settings;                       // creates the file with defaults when missing
pub fn try_load() -> std::io::Result<Settings>;  // as load, a read error returned
pub fn ui_only_change(a: &Settings, b: &Settings) -> bool; // only the web UI's or the fan keys differ: no rescan
pub fn save(s: &Settings) -> std::io::Result<()>;
pub fn to_json(s: &Settings) -> serde_json::Value;          // keys = config keys, scanpath = array
pub fn from_json(v: &serde_json::Value) -> Result<Settings, String>;

// crash.rs (see Crash report; the last crash per title in crashes.json)
pub const DIR: &str; pub const FILE: &str;
pub struct Crash { pub at: u64, pub process: String, pub folder: String, pub status: String }
pub fn check(tid: &str, pid: libc::pid_t, status: &str, when: &str) -> bool; // dump found: logged and saved (one lock around load + save)
pub fn load() -> HashMap<String, Crash>;                    // load_from(FILE)
pub fn load_from(path: &Path) -> HashMap<String, Crash>;  pub fn save_to(path: &Path, c: &HashMap<String, Crash>) -> io::Result<()>;
pub fn find_in(dir: &Path, tid: &str, pid: libc::pid_t) -> Option<(String /* folder */, String /* process */)>;
pub fn folder_tid(name: &str) -> Option<&str>;  pub fn dump_pid_process(file: &str) -> Option<(libc::pid_t, &str)>;  pub fn exit_status(status: i32) -> String;

// storage.rs
pub struct Drive { pub mount: String, pub label: String, pub kind: &'static str /* internal|usb|ext */,
  pub total: u64, pub free: u64 }
pub fn drives() -> Vec<Drive>;
pub fn space(path: impl AsRef<Path>) -> Option<(u64, u64)>; // (total, free) of one statfs
pub fn drive_of(path: &std::path::Path) -> String;          // mount of the drive holding path ("/data", "/mnt/usb0"); one statfs
pub fn owned_roots(scan_paths: &[String]) -> Vec<String>;  // ownership/delete-safety checks: scan_paths or every default, empty slots kept
pub fn scan_roots(scan_paths: &[String]) -> Vec<String>;   // the roots the scan walks: scan_paths or the defaults, empty slots left out
pub fn all_default_roots() -> Vec<String>;                  // the defaults for every USB/extended slot, plugged in or not
pub fn root_present(root: &str, present: &[String]) -> bool; // false for a root on an empty USB/extended slot
pub fn mounted_aliases() -> Vec<String>;                    // mounted /mnt/usbN and /mnt/extN
pub fn ejectable(mount: &str) -> bool;                      // /mnt/usb0..7, /mnt/ext0
pub fn usb_backed(tid: &str, table: &[(String, String, u64)], images: &[(PathBuf, PathBuf)]) -> bool; // stack reads from an ejectable drive

// scan.rs
#[derive(Clone, Copy, PartialEq, Eq, Debug)] pub enum Packing { Plain, Zstd, Lz4 }
#[derive(Clone, Copy, PartialEq, Eq, Debug)] pub enum Kind { Pkg, Folder(Packing), Installed, Ps4Pkg /* a fake-installed PS4 base .pkg, see ps4fake */ }
impl Kind { pub const ALL: [Kind; 6]; }               // every kind; Source::from_json searches it
pub fn kind_str(kind: Kind) -> &'static str;          // Source JSON name (last_pass.json): pkg|plain|zstd|lz4|installed|ps4pkg; cache's stamp name is the same but "folder" for every packing
pub fn rank(kind: Kind) -> u8;                              // duplicates, lower wins: Installed 0, Pkg 1 (Ps4Pkg 1), Zstd 2, Lz4 3, Plain 4
#[derive(Clone, Debug)]
pub struct Source { pub path: std::path::PathBuf, pub kind: Kind, pub title_id: String, pub title_name: String,
  pub version: String, /* param.json contentVersion, or empty */
  pub drive: String, pub size: u64 /* pkg file size; folder: 0; installed: app.pkg or the ext dir's du */, pub backport: Option<std::path::PathBuf> }
#[derive(Clone, Copy, PartialEq, Eq, Debug)] pub enum PkgKind { Base, Patch, Dlc }
pub struct Package { pub path: std::path::PathBuf, pub kind: PkgKind, pub content_id: String, pub title_id: String,
  pub title_name: String, pub version: String, pub size: u64, pub drive: String } // a patch or DLC .pkg of a scan root
pub struct ScanResult { pub games: Vec<Source>, pub duplicates: Vec<Source>, pub errors: Vec<(std::path::PathBuf, String)>,
  pub unstable: Vec<(std::path::PathBuf, Option<String> /* title id when known */)>, // still being copied: skipped, not gone
  pub packages: Vec<Package>, pub timing: String /* ms per scan phase, for the slow-pass log line */ }
impl Source { pub fn to_json(&self) -> serde_json::Value; pub fn from_json(v: &serde_json::Value) -> Option<Source>; } // last_pass.json; None = entry dropped
impl Package { pub fn to_json(&self) -> serde_json::Value; pub fn from_json(v: &serde_json::Value) -> Option<Package>; }
pub fn scan(roots: &[String], exclude: &[String], include: &[String], backports: bool, stability_wait: u64, depth: u8,
  installing: Option<&str> /* install::busy_tid: reserved at rank 0 */,
  ng_installed: &dyn Fn(&str) -> bool /* Settings::ng_installed: a debug FPKG install becomes a pkg source */) -> ScanResult;
pub fn installed_pkg(src: &Source) -> bool;                 // Kind::Pkg at /user/app/<TID>/app.pkg (an install run through ng)  // memoizes pkg param reads by (path, size, mtime)
pub fn own_ampr(pkg: &std::path::Path) -> Option<bool>;     // cache::pkg_own_ampr memoized by (path, size, mtime): such an install always runs through ng; None on an I/O error
pub fn own_ampr_known(pkg: &std::path::Path) -> bool;       // the memo only (web: ng_forced, the /api/ng refusal), never a read
pub fn ci_path(dir: &std::path::Path, rel: &str) -> std::path::PathBuf; // dir/rel, exact first, else each part in any case; the exact path when none matches
pub fn is_game_dir(dir: &std::path::Path) -> bool;          // exact eboot.bin + sce_sys/param.json or param.sfo, any case
pub fn cnt_offset(outer: &[u8]) -> Option<(u64, bool /* delta (LIH) */)>; // CNT header offset from the outer header
pub fn classify(cnt: &[u8], delta: bool, category: &str) -> Option<(PkgKind, String /* content id */)>;
pub fn excluded(path: &std::path::Path, exclude: &[String], include: &[String]) -> bool; // the most specific entry of the two covering path (whole components) decides, exclude on a tie
pub fn still_written(paths: &[std::path::PathBuf], wait: u64) -> Option<u64>; // age in s of the youngest max(mtime, ctime) under wait; None = stable
pub fn source_in_flight(origin: &std::path::Path, wait: u64) -> bool; // the scan's in-flight check of one source (fast start)
pub fn read_source(path: &std::path::Path) -> Option<Source>; // one path read as the scan does (pkg memo), backport None; None = not a readable game or a patch/DLC .pkg (the hidden list)
pub fn ps4(t: &str) -> bool;                              // CUSA prefix
pub fn parse_sfo(data: &[u8]) -> std::io::Result<(String, String, String)>;  // param.sfo: (title_id, title_name, version)
pub fn parse_game(data: &[u8]) -> std::io::Result<(String, String, String)>; // by \0PSF magic: parse_sfo, else parse_param
pub fn read_game(dir: &std::path::Path) -> std::io::Result<(String, String, String)>; // game folder: param.json, the sfo when it has no valid titleId
// image.rs: pub fn ps4_magic(path) -> bool (`\x7FCNT` .pkg); enum Fs::Ps4Pkg only for Files unpack, never mounted
pub fn parse_param(json: &[u8]) -> std::io::Result<(String, String, String)>; // (title_id, title_name, version); name: see below
pub fn valid_tid(t: &str) -> bool;
pub fn homebrew(t: &str) -> bool;                          // valid_tid and not CUSA/PPSA: running, it does not pause the scan loop

// cache.rs
pub const CACHES: &str = "/data/krakenmount/caches";
pub const AMPR_DIR: &str = "/data/krakenmount/ampr";
pub fn dir(tid: &str) -> std::path::PathBuf;
pub fn peek_pkg(pkg: &std::path::Path) -> std::io::Result<(String, String, String)>; // title_id, name, version (via scan::parse_param)
pub fn pkg_file(pkg: &std::path::Path, name: &str) -> std::io::Result<Vec<u8>>; // one file, e.g. "sce_sys/icon0.png"
pub fn pkg_own_ampr(pkg: &std::path::Path) -> std::io::Result<bool>; // a libSceAmpr.sprx in its fakelib/ or fakelib2/
pub enum Fresh { Fresh, Missing, Stale(String), Fakelib(String), Moved(std::path::PathBuf /* old source */) }
pub fn relink(src: &Source, s: &Settings, from: &std::path::Path) -> std::io::Result<()>; // Moved: no rebuild
pub fn pkg_id(pkg: &std::path::Path) -> std::io::Result<String>;   // sampled identity, see Cache
pub fn refresh_fakelib(src: &Source, s: &Settings) -> std::io::Result<()>; // Fakelib: fakelib/ only
pub fn check(src: &Source, s: &Settings) -> Fresh;
pub fn build(src: &Source, s: &Settings) -> std::io::Result<()>;   // always rebuilds
pub fn app0(src: &Source) -> std::path::PathBuf;                    // pkg: dir(tid); folder: src.path; installed: /system_ex/app/<TID>
pub fn sce_sys(src: &Source) -> std::path::PathBuf;                 // where sce_sys lives for this source
pub fn built_at(tid: &str) -> Option<u64>;                          // .done mtime, unix secs
pub fn size(tid: &str) -> u64;                                      // bytes, recursive; a ps4pkg title adds ps4fake::footprint (its install files)
pub fn du(path: &std::path::Path) -> u64;                           // file bytes, recursive; no symlink traversal
pub fn purge(keep: &[String], stop: &dyn Fn() -> bool) -> std::io::Result<bool>; // delete caches/<TID> not in keep; empty the kept ones; `stop` asked before each cache, Ok(false) = ended early
pub fn fix_access(src: &Source);                                    // add missing read/exec bits, see Cache "Access"
pub fn stamp_kind(tid: &str) -> Option<String>;                     // the .done "kind" (pkg|folder|installed|ps4pkg; consts STAMP_PKG/STAMP_INSTALLED/STAMP_PS4PKG); None without a cache
pub fn stamp_backport(tid: &str) -> Option<String>;                 // the .done "backport"; None without a cache or backport
pub fn ng_dropped(tid: &str) -> bool;                               // .ampr "ampr" is "drop": installed, ampr_installed off

// register.rs
pub fn register(title_id: &str, app0: &std::path::Path, sce_sys: &std::path::Path, backport: Option<&std::path::Path>) -> std::io::Result<bool>; // false: staged, waits for the pass's install_all
pub fn register_tile(port: u16);
pub fn tile_staged() -> bool;                             // FW 12+: the tile waits for the pass's install_all
pub fn is_registered(title_id: &str) -> bool;
pub fn staged(title_id: &str) -> bool;                     // both staged param.json (or param.sfo) files exist (two stats; is_registered's first check)
pub fn registered(tids: &[&str]) -> Vec<bool>;            // is_registered for many, in tids order, one cached app.db query (byte-search fallback; all false when unreadable)
pub fn set_snd0info(title_id: &str);                      // app.db snd0info -> /user/appmeta/<TID>/snd0.at9; logs, never fails
pub fn spawn_snd0info(title_id: &str, delay_ms: u64);    // set_snd0info on its own thread after delay_ms
pub fn sync_snd0info_if_changed(tids: &std::collections::HashSet<String>); // one UPDATE for the non-installed titles when app.db/wal mtime or size changed
pub fn mount(title_id: &str, app0: &std::path::Path, backport: Option<&std::path::Path>) -> std::io::Result<()>;
pub fn drop_cache_layer(title_id: &str) -> std::io::Result<bool>; // our cache nullfs off the top of /system_ex/app/<TID>, never forced (Purge of an installed title); true when one came off
pub fn uninstall_blocked(tid: &str) -> std::io::Result<bool>; // app.db has `uninstallable = 0` for the title; Err when app.db is unreadable (/api/uninstall refuses)
pub fn mount_over_install(title_id: &str, app0: &std::path::Path) -> std::io::Result<()>; // scan::installed_pkg: our nullfs; on top of a layer of the system's (never unmounted), a stale one of ours replaced; a statfs error on a mount point falls back to the mount table (#145), and only an unreadable table is refused
pub fn remount(title_id: &str, app0: &std::path::Path, backport: Option<&std::path::Path>) -> std::io::Result<()>; // moved folder: whole stack
pub fn drop_backport(title_id: &str, app0: &std::path::Path) -> std::io::Result<()>; // remount(app0, None) when /system_ex/app/<TID> is mounted, else Ok; never MNT_FORCE
pub fn in_app_db(title_id: &str) -> bool;                  // the TID is in app.db (is_registered without the staged files)
pub fn unmount_title(tid: &str) -> std::io::Result<()>;   // every nullfs/unionfs layer at /system_ex/app/<TID>, never MNT_FORCE; Ok at the system's layer (/user/app), Err at a foreign top
pub fn controlled_titles(ours: impl Fn(&str, &str, &str) -> bool) -> std::io::Result<Vec<String>>; // title ids whose /system_ex/app/<TID> top passes ours(tid, fstype, from)
pub fn reset_duplicate_layers(ours: impl Fn(&str, &str, &str) -> bool); // start-up: doubled layers of ours (main's `ours` rules) at /system_ex/app/<TID> off, top first
pub fn lock_stacks() -> std::sync::MutexGuard<'static, ()>; // held across a stack's unmount + mount, and by the watcher's /app0 mount
pub fn uninstall(tid: &str) -> std::io::Result<()>;       // sceAppInstUtilAppUnInstall
pub fn forget(tid: &str);                                 // after an auto-remove: drop the staged sce_sys/param.json so is_registered is false
pub fn is_ours(title_id: &str) -> Result<(), std::path::PathBuf>; // Err(path) = an installed copy (installed::copy_in), or no staged param.json: never auto-remove

// installed.rs (see Installed games; the *_in(root, ..) variants take the install root)
pub const MARKERS: &str = "/data/krakenmount/installing";
#[derive(Debug, Clone)]
pub struct Game { pub title_id: String, pub title_name: String, pub version: String,
  pub path: std::path::PathBuf /* /user/app/<TID> or /mnt/extN/user/app/<TID> */, pub size: u64 }
pub fn list() -> Vec<Game>;                                         // list_in(root)
pub fn copy_in(root: &std::path::Path, tid: &str) -> Option<std::path::PathBuf>; // first present copy (internal: its app.pkg)
pub fn is_installed(tid: &str) -> bool;                             // a copy and no marker; installed_in(root, tid); a symlinked internal app.pkg (PS4 fake install) is no copy
pub fn mark(tid: &str) -> std::io::Result<()>;
pub fn unmark(tid: &str);                                           // logs any error but NotFound
pub fn marked(tid: &str) -> bool;                                   // marker_in(root, tid) -> PathBuf
pub fn retail_header(head: &[u8]) -> bool;                          // \x7FFIH and byte 5 != 0
pub fn retail_of(pkg: &std::path::Path) -> bool;                    // retail_header of its first 8 bytes; false when unreadable
pub fn parse_installed(json: &[u8]) -> std::io::Result<Option<(String, String)>>; // (name, version); None: not a game

// netfs.rs (see Network storages and NTFS); paths net://<id>/<rel>, ntfs://<vol>/<rel>, or local absolute
pub struct Entry { pub name: String, pub dir: bool, pub size: u64, pub mtime: i64 }
pub trait Fs: Send + Sync { list, stat, open, create(rel, size), mkdir, rename, remove, rmdir, free_space, is_root }
pub fn is_virtual(p: &str) -> bool; pub fn storage_of(p: &str) -> Option<&str>; pub fn is_root(p: &str) -> bool;
pub fn list(p: &str) -> io::Result<Vec<Entry>>;                    // plain names only; list_raw for job walkers
pub fn stat / open (-> Reader: read_at, size; PRead) / create (-> Box<dyn WriteSeq>: write, finish) / mkdir / rename / remove / rmdir / free_space
// netfs/store.rs
pub fn start(); pub fn refresh(); pub fn status_json() -> Value; pub fn drives() -> Vec<Value>; pub fn packages() -> Vec<scan::Package>;
pub fn upsert(req: &Value) -> Result<String, (u16, String)>; pub fn forget(id: &str) -> Result<(), (u16, String)>;
pub fn add_paired(name, host, port, record: Value) -> Result<String, (u16, String)>; pub fn can_pair(host, port) -> bool;
pub fn session(id: &str) -> io::Result<Arc<dyn Fs>>; pub fn drop_session(id: &str); pub fn drop_dead(id, fs: &Arc<dyn Fs>);
// netfs/flink.rs
pub fn connect(s: &Storage) -> io::Result<Arc<dyn Fs>>; pub fn pair(host, port) -> Result<(), (u16, String)>; pub fn cancel_pair(); pub fn pairing_json() -> Value;
// netfs/ntfs.rs
pub fn rescan(); pub fn volumes() -> Vec<Volume>; pub fn get(id) -> io::Result<Arc<dyn Fs>>; pub fn set_writable(id, on) -> Result<(), String>;
pub fn eject(id) -> Result<(), String>; pub fn release_all();
// files.rs, scan.rs additions
pub fn files::uses(prefix: &str) -> bool;                          // the running job's from or to is at or under prefix
pub fn scan::package_at(path: &str) -> Option<scan::Package>;      // any .pkg, local or virtual

// install.rs (see Install)
pub struct AppInst(());  impl AppInst { pub fn lock() -> AppInst; } // the payload's sceAppInstUtil lock (RAII); not reentrant
pub fn ejecting(path: &std::path::Path) -> bool;                    // path is under the drive an eject is releasing (files:: refuses it, 409)
pub struct Native { pub status: String, pub downloaded: u64, pub total: u64, pub error: i32 }
pub fn submit(url: &str, name: &str) -> Result<(String /* content id */, u8 /* task type */), u32>;
pub fn status(content_id: &str, patch: bool) -> Result<Native, i32>;
pub fn addcont_installed(content_id: &str) -> Result<bool, i32>;    // state 4
pub fn cancel_native(content_id: &str) -> i32;                      // fresh base installs only
pub enum Item { Game(scan::Source), Pkg(scan::Package) }
#[derive(Clone, Debug)]
pub struct Job { pub id: String /* source path */, pub title_id: String, pub name: String,
  pub kind: &'static str /* game|update|patch|dlc */, pub done_bytes: u64, pub total_bytes: u64,
  pub phase: &'static str /* wait|download|install */, pub error: Option<String> /* reserved: always None, errors are in results */ }
pub fn init(state: Arc<State>);                                     // main, after State::new; starts nothing
pub fn enqueue(item: Item) -> Result<(), (u16, String)>;            // starts the job thread when none runs
pub fn cancel() -> bool;                                            // false when none runs
pub fn snapshot() -> (Option<Job>, Vec<Job>, Vec<(String, String)> /* last result per id */);
pub fn busy_tid() -> Option<String>;                                // the running fresh base install's title id
pub fn active() -> bool;                                            // an install runs or is queued
pub fn appinst_busy() -> bool;                                      // a long sceAppInstUtil call (AppInst holder or submit) runs or waits
pub fn serve_conn(conn: std::net::TcpStream, head: &str);           // a loopback GET|HEAD /pkg/... from web.rs
// ps5/installer.c: km_appinst_begin/end, km_pkg_install, km_pkg_status, km_addcont_installed, km_pkg_cancel

// main.rs (shared version compare, used by cache.rs for ampr-emu-ng identities)
pub(crate) fn parse_version(v: &str) -> Option<(u32, u32, u32)>; // "X.Y.Z", leading "v" allowed
pub(crate) fn newer(a: Option<&str>, b: Option<&str>) -> bool;   // a strictly newer than b; an unknown version is older than any
// main.rs (the pushed ELF's assets: embedded in stage 2, /data/krakenmount/bundle/<name> in stage 1; None = missing, logged once per name)
pub const BUNDLE: &str;
pub(crate) fn bundled(name: &str) -> Option<Cow<'static, [u8]>>;
pub(crate) fn bundled_version(name: &str) -> Option<String>; // a bundled VERSION file, trimmed
// main.rs (GitHub release helpers, shared by the ampr-emu-ng auto-update and update.rs)
pub(crate) struct Release { pub(crate) tag: String, pub(crate) url: String, pub(crate) size: usize }
pub(crate) fn parse_release(body: &[u8], asset: &str) -> Result<Release, String>; // tag_name + that asset of releases/latest
pub(crate) fn get_retry(prefix: &str, url: &str, max: usize, attempts: u32) -> Result<Vec<u8>, String>; // 20 s apart, failures logged after prefix
pub(crate) fn is_module(b: &[u8]) -> bool;                         // ELF or SELF magic

// update.rs (self-update, see Flow "Self-update" and Web API /api/self_update)
pub fn spawn_check();                                              // the start-up release check thread
pub fn holding() -> bool;                                          // an install in flight or sent < 90 s ago: no scan pass
pub fn available() -> Option<serde_json::Value>;                   // {version, size} of the newer release, None when none
pub fn install(version: &str, paused: &dyn Fn() -> bool, pass_idle: &dyn Fn() -> bool) -> Result<(), (u16, String)>; // download + send to elfldr; paused asked before both; Err = (HTTP status, text)
pub fn send_to_elfldr(b: &[u8]) -> Result<(), (u16, String)>; // an ELF to 127.0.0.1:9021; 503 elfldr silent, 502 send failed (also the stage 2 handover)

// shutdown.rs (see Shutdown)
pub static STOPPING: AtomicBool; pub fn stopping() -> bool; // set by release_all (or sleeping): the scan loop stops
pub fn sleeping() -> bool;                       // rest mode, to the end of the wake grace
pub fn spawn(state: Arc<State>);                 // the SceSystemStateMgrInfo watch thread
pub fn release_all(state: &State);               // title stacks, then images; also /api/quit body "shutdown"

// ps4fake.rs (PS4 fake install, port of ps4mount main.c place_files/hold_*/mount_*; errors start with the title id)
pub const HOLD: &str = "/system_data/krakenmount/app";
pub struct Info { pub pkg: kraken_mount_pkg::ps4fake::Pkg, pub app_ver: String, pub title: String }
pub fn eligible(pkg: &std::path::Path, len: u64) -> Result<Info, String>; // checks 2-4 of Supported sources; Err = why it stays install-only
pub fn install_refusal(path: &str) -> Option<String>;       // why `install::enqueue` refuses a PS4 package: header ids or param.sfo fail `sfo_check`
pub fn place(src: &Source) -> std::io::Result<()>;          // the install files + hold dir; all built in memory before any write; Err when in app.db but not `owned`, while pfsmnt/<TID>-* exists, or app.pkg is a file; the link is swapped by rename; a rif/idx read error other than NotFound is an Err
pub fn mount(tid: &str) -> std::io::Result<()>;             // nullfs HOLD/<TID> -> /user/app/<TID>; no-op when ours is on top; Err while stopping, on a foreign top or a real install
pub fn unmount(tid: &str, running: &HashSet<String>) -> std::io::Result<()>; // only ours, never MNT_FORCE; Ok when nothing is mounted; Err while running or /mnt/sandbox/pfsmnt/<TID>-* exists
pub fn mounted(tid: &str) -> bool;                          // ours is the top layer
pub fn package(tid: &str) -> Option<PathBuf>;               // its hold link's target (the system's path); None without one
pub fn registered(tid: &str) -> bool;                       // app.db + hold link + d0.pdb
pub fn remove(tid: &str, running: &HashSet<String>) -> std::io::Result<()>; // unmount (a mount left = Err), register::uninstall when in app.db, delete the hold dir; the .pkg is never touched; Err when the hold dir's app.pkg is a file (a real package)
pub fn release_all(running: &[String], only: impl Fn(&Path) -> bool) -> (usize, usize); // shutdown/Stop: every one of ours; rest mode: those whose hold link target `only` takes; (released, left)
pub fn footprint(tid: &str) -> u64;                           // internal bytes of its install files (hold dir, playgo, appmeta, license); in cache::size
// kraken_mount_pkg::ps4fake: Pkg::{new,parse,content_id,title_id,pkg_size}, id_like(s, pat) -> bool, sfo_check(sfo, &Pkg) -> Result<app_ver, String>,
//   app_json, app_pbm, app_xml, pfs_pbm, pdb, patch_pdb, license, playgo_chunk_count (pure builders, no I/O)

// launch.rs (titles: overlay these; running: title ids with a live session, kept by the watcher)
pub fn watch(titles: Arc<Mutex<HashSet<String>>>, running: Arc<Mutex<HashSet<String>>>);
pub fn backport_in_use(path: &std::path::Path) -> bool; // a backport redirect of ours reads from it
pub fn log_rest_mode(on: bool);                  // logs the edge; the flag is shutdown::sleeping()
pub fn prepare_sleep(timeout: Duration) -> Vec<String>; // kills USB-backed games, drops their aliases; titles left
// launch::nsfs is private to launch (apply, has, release, plan, hide_ampr_plan, in_use)

// soft.rs (the soft pass: background drain of access walks and cache sizes; DESIGN.md Flow)
pub fn access(src: &Source, soft: bool);          // cache::fix_access now, or queued when soft
pub fn queued(tid: &str) -> bool;                 // an access walk of the title is queued; drops its size-only job
pub fn queue_sizes(state: &State);                // queues size-only jobs (before a drain, every 2 s while a game runs)
pub fn drain(state: &Arc<State>);                 // starts the one drain thread when the queue is not empty
// start.rs (Fast start: the last pass's snapshot, /data/krakenmount/last_pass.json)
pub fn save_last_pass(s: &Settings, r: &scan::ScanResult, registered: &HashSet<String>); // writes it when changed
pub fn fast_start(state: &State);                 // lists the snapshot as pending, mounts its fresh ready games; builds nothing

// fan.rs (/dev/icc_fan target; no thread while fan_on is false)
pub fn ready(state: &Arc<web::State>);          // main, after wait_ready: allows the thread, then sync
pub fn sync(state: &Arc<web::State>);           // starts the fan thread when ready, fan_on and none runs; it ends by itself
pub fn status() -> serde_json::Value;           // GET /api/fan
pub fn restore_on_stop(s: &Settings);           // before exit: fan_restore_stop and this run wrote -> stock back

// net.rs (blocking GET over sceHttp/sceSsl, 4 pinned root CAs; Err on non-200, sce error or > max bytes)
pub fn https_get(url: &str, max: usize) -> std::io::Result<Vec<u8>>;

// web.rs (shared with install.rs: the source delete of install_delete_source)
pub(crate) fn safe_delete_source(src: &scan::Source, roots: &[String]) -> Result<(), &'static str>; // inside a scan root, no symlink, the kind's file; Err: the reason
```

## Web API (`src/web.rs`, port 8097, served to `src/ui.html`)
Who is served is the `web_ui` setting, read once at start (a change applies at the next start; the listener is not
swapped live). `all` binds 0.0.0.0 (default). `loopback` binds 127.0.0.1 only (the console's own browser, the tile
and the installer's `/pkg` URL keep working; LAN hosts get a refused connection). `take_port` always asks an existing listener on
127.0.0.1:8097 to quit before it binds (a bind error alone is not a sign of an older copy: a 0.0.0.0 and a 127.0.0.1
listener can coexist with SO_REUSEADDR). The ShadowMount+ API on 127.0.0.1:10101 is not affected. The home-screen
tile opens `http://127.0.0.1:8097/` (register.rs), so it works with both. A remote user who sets `loopback` locks
themselves out: the Settings hint says so; the way back is the console's own browser (the tile).
One thread accepts on both ports (poll on 8097 and 10101); each connection gets a short-lived thread with a 512 KiB stack.
Rest mode can close the listening socket: on an accept error (or a poll error/hang-up with nothing to accept) the server
binds port 8097 again every second; port 10101 waits meanwhile.
If a newer copy took the port meanwhile (it answers on 127.0.0.1:8097, or the bind says in use), this copy quits unless a game runs (then it keeps retrying the bind every
second). An install running or queued does not keep it: its `/pkg` URL is on port 8097, which the other copy now
answers, and two copies would scan at once. The install fails and its marker means not installed. `/api/quit` and
`/api/self_update` still refuse during an install (`install::active()`).
- `GET /` ui.html (the version and the texts of `locales/ui` filled in by `locales/build.py`; a `ps5/build.sh` build embeds it gzipped, feature `ui-gz`, and sends `Content-Encoding: gzip` to every client, no inflate fallback); `GET /app-icon.png` the app icon (`bundle/icon0.png`, read per request; 404 when missing);
  `GET /kraken.appcache` the AppCache manifest (version + page hash; the page reloads itself on `updateready`, so a
  new build shows at once instead of on the next open). These three are `no-cache`, game art (`/icon/`, `/pic/`,
  asked for with `?v=<cache_built>`) is `max-age=2592000`, so the browser shows kept covers before the payload answers,
  the rest `no-store`.
- `GET /api/state`:
  `{version, update:{version:"<tag>", size}|null (the installable newer release found at start, see Self-update), busy, scan:{phase:"start"|"scan"|"check"|"idle", done, total} (what runs in the background, for the UI's status line: `start` = `fast_start` is mounting, games checked / the snapshot's ready games; `scan` = a pass runs (`busy`), titles processed / the pass's games, 0/0 during discovery; `check` = the soft drain walks and no pass runs, titles walked / walked + still queued, not shown while it waits for a game; `idle` = none, 0/0), scan_off, paused, waiting:"shadowmount"|null, running:[TID], install:{running, percent: 0..100|null, count: queue + installable + kept (the rail item)},
  games:[{title_id, title_name, version, path, kind:"pkg"|"folder"|"installed"|"ps4pkg" (a fake-installed PS4 base .pkg: `ps4: true`, FPKG badge, Play and Install work, `ng_off` null, `overlay_off` true), packing:"plain"|"zstd"|"lz4"|null (installed: null),
  drive, size, status:"pending"|"checking"|"building"|"ready"|"error"|"duplicate"|"package" (a PS4 base .pkg card, `install_only: true`), error, cache_size, cache_built, backport,
  playgo: bool|null (the memoized "eboot imports PlayGo", null when unknown or `add_emulators` is off), playgo_off: bool (false while `add_emulators` is off),
  crash: {at, process, status}|null (the last crash, from crashes.json, see Crash report; parsed again only when its inode, size or mtime changes),
  rebuild_queued: bool (a rebuild asked for, not started yet; the UI keeps Rebuild disabled through it and while the game is pending, checking or building),
  registered: bool (`register::registered`; for `ps4pkg` `ps4fake::registered`: staged param.json files and the TID in app.db's tbl_contentinfo, query cached while app.db's stamp holds, see Registered check),
  mounted: bool (`/system_ex/app/<TID>` is a mount point, one mount table per request; for `ps4pkg` `ps4fake::mounted`), source_present: bool (the source path exists),
  overlay_off: bool (listed in `overlay_off` and a folder or installed source),
  installed: bool (the title has an installed copy: on the installed row and on the sources it beat), installed_version: that copy's version|null,
  ng_forced: bool (an installed row whose `app.pkg` carries its own ampr emulator, `scan::own_ampr`: runs through ng
  whatever the switch says; the sheet locks the switch on and highlights why in its hint),
  ng_off: bool|null (the game sheet's ampr-emu-ng switch: on installed rows `!ng_installed` (false when `ng_forced`) (an installed row run through ng reports `kind: "installed"`, its `path` is the `app.pkg`); on plain folders, while `inject_ampr` is on, `!ng_folder` (listed in `ampr_off`); null on the others and on every PS4 title, whose `overlay_off` is also true, so the sheet shows neither the ng nor the PlayGo switch),
  image: the `.exfat`/`.ffpkg`/`.ffpfs`/`.ffpfsc` file of an image game|null,
  retail: bool (only on the installed row of a retail install; 8 bytes of its app.pkg read per poll, ponytail)}],

  drives:[{mount, label, kind, total, free, ejectable}], cache:{path, size (the sum of the per-title sizes, see Flow: Cache sizes), free, low_space, ampr_present}, log:[last 100 lines of the last 64 KiB]}`
- `GET /api/report/<TID>` -> plain text for an issue: Kraken Mount version, a firmware line to fill in,
  the game (name, title id, version, source, kind, drive, status and error; the image file of an image game), ampr-emu-ng (`/api/ampr`
  kind and version), the PlayGo stub (on, off, or not added), the last crash, and the last 40 lines of
  the log tail (64 KiB) that contain the title id; 404 for an invalid or absent library title.
  The game sheet's Report button opens it.
- `GET /api/hidden` -> `[{path, title_id, title_name, version, kind, packing, image, drive, size}]`, one per `exclude` entry, read by `scan::read_source` on request (the UI asks when the Hidden tab opens and after hide/unhide, never per poll); all but `path` null when it is not a readable game.
- `GET /api/settings` -> settings JSON; `POST /api/settings` (JSON body, any subset of the keys) -> merged
  over the current `config.toml` (a missing key keeps the file's value, lists not sent stay verbatim; the UI
  sends only changed keys), save,
  apply, rescan; 409 when a sent `overlay_off` names a pkg game of the library; 500 when `config.toml` cannot be
  read (every settings save refuses then, so the defaults never overwrite the file; invalid UTF-8 is read
  lossily). A change of `ui_*` or `fan_*` keys only does not wake the scan. Every save ends with `fan::sync`.
- `POST /api/playgo/<TID>`, body exactly `on` or `off` -> removes the title from / adds it to `playgo_off`,
  saves, applies, rescans, logs `<TID>: PlayGo stub on|off`, 204; 404 for an invalid or absent library
  title, 400 for any other body.
- `POST /api/ng/<TID>`, body exactly `on` or `off` -> ampr-emu-ng for one installed game (`Kind::Installed` or
  `scan::installed_pkg`): the title leaves both `ampr_installed_on`/`_off`, then joins the one of its body when that
  differs from `ampr_installed`. For a plain folder game: `off` adds the title to `ampr_off`, `on` removes it; 409
  while `inject_ampr` is off. As `/api/playgo` (`change_settings`), logs `<TID>: ampr-emu-ng on|off` when it
  changed, 204; 404 for an invalid or absent library title, 400 for any other body, 409 for any other title
  (pkg, zstd or LZ4 folder) and for `off` on an install whose `app.pkg` carries its own ampr emulator (`ng_forced`).
- `POST /api/self_update`, body `{"version":"<tag>"}` -> `update::install`: 200 `{}` once the ELF is downloaded
  and sent to elfldr; 400 for a missing version or one that is not the newer release found at start; 409 while an install runs or is queued, while a Files job runs, while a scan pass still holds `State::work` after a minute (waited for once the hold below is set: the update shows up during the first scan; the soft pass holds off as well), while
  a game runs (checked before the download, and with an install or a Files job again before the send: the new copy's `take_port` would be refused) or another update runs or was sent less than 90 s ago; 503 when elfldr does not
  answer on 127.0.0.1:9021 (1 s connect probe before the download, closed at once); 502 + text when the asset
  is over 32 MiB, the download fails (one try), its length is not the asset size or it is not ELF/SELF
  (`main::is_module`), or the send fails. Send: connect 127.0.0.1:9021, `write_all`, `shutdown(Write)`, drop.
  The new copy then takes over the port (asks this copy to quit) and saves its own self copy.
  While an install runs and for 90 s after its send the scan loop starts no pass (`update::holding`, checked after
  taking `State::work`), so a new copy that never takes over only delays the scan. The UI shows Updating... until `/api/state` answers another `version` (then reloads), or an error after 2 min. Logged
  `update: <tag> (<n> bytes) sent to elfldr` or `update: <tag> failed (<code>): <error>`.
- `GET /api/ampr` -> `{kind: "bundled"|"downloaded"|"hand"|"missing"|"error", version, updating}` of
  `ampr/libSceAmpr.sprx`; `POST /api/ampr/update` -> forced update, answered when done: 200 + result text,
  409 while one runs, 502 + error text.
- `POST /api/rescan`, `POST /api/rebuild/<TID>`, `POST /api/rebuild-all`, `POST /api/purge` -> 204.
- `POST /api/scanning`, body `on`|`off` -> 204, else 400: the Settings switch "Disable scanning" (`State::scan_off`,
  in memory until the payload restarts; see the scan loop).
- `POST /api/sizes/<TID>`, body = a `duplicate` row's path -> `{game}`: that copy's size only (.pkg length, folder
  du); 404 when the body is not a duplicate of the title.
- `GET /api/sizes/<TID>` -> `{game: u64, dlc: u64, save: u64|null, cache: u64}` in bytes,
  measured on request; 404 for an invalid or absent library title. Game is the pkg file or folder (installed: app.pkg, or the ext copy's du),
  DLC is summed across `/user/addcont` and both extended drives' `user/addcont` and `ps5/user/addcont`,
  save is summed across eight-hex-digit `/user/home/<id>/<family>/<TID>` directories, where family
  is `savedata_prospero` for a `PPSA` title id and `savedata` otherwise.
  Missing directories count as zero; unreadable `/user/home` gives `save: null`.
- `POST /api/launch/<TID>` -> starts the title for the foreground user (`sceLncUtilLaunchApp`, then
  `sceSystemServiceLaunchApp`), 204 once a launch is taken; 404 for an invalid or absent library title,
  409 while a game runs or when the title is not `ready`, 502 + error text when both calls fail.
- `POST /api/close/<TID>` -> closes the title as the console's "Close game" does (`sys::close_app`:
  `sceLncUtilKillApp` on the app id of the title's process, `launch::game_app` = sceKernelGetAppInfo; SIGKILL of
  that pid when LncUtil refuses), 204 once taken (the launch watcher then sees the exit); 404 for an invalid or
  absent library title, 409 when the title is not in `running`, 502 + error text when its process is not found
  or the kill fails. The game sheet's Play button is Close game while the title runs (confirmed first).
- `POST /api/uninstall/<TID>`, body `{"path": <the installed row's path>, "delete": [<duplicate row paths>]}` -> 204;
  404 invalid/absent title, 400 bad body; 409, nothing changed (the guards of `/api/delete`, the row is not an installed
  game, `path` is not the library source, an install of the title queued or running, app.db `uninstallable = 0` or
  unreadable, a `delete` path that is not a safe duplicate row or the title's base `.pkg` in `packages`, which a PS4 title would
  fake-install once the install is gone); else `drop_cache_layer`, then `register::uninstall` (500 on
  failure, nothing deleted, a dropped layer mounted again with `mount_over_install`), then the listed copies (dropped from `games` and `packages` once deleted) and the title's cache go. 500 `uninstalled; not deleted: <path>: <error>; ...`
  when only those deletes failed. Synchronous in the request thread. While it runs, `POST /api/install` of the same title
  answers 409 `the game is being uninstalled` (checked and enqueued under the same lock the uninstall sets before its queue check).
- `POST /api/delete/<TID>`, body: the source path the UI showed (the game's `path`) -> 204 on success,
  404 for an invalid or absent library title, 409 `an installed game: uninstall it from the console's menu` for an
  installed title (`installed_refusal`; also `/api/hide` and `games/uninstall`), 409 while the scan loop is in a pass (it holds
  `State::work` for scan, purge, build and register; delete only try-locks it), when the body is not
  the current library source, while a game runs, this title builds, the source path is unsafe,
  its title mount cannot be unmounted (a `ps4pkg` title: `ps4fake::remove` fails, also for Hide and `/api/hidden/delete`; the `.pkg` is then deleted as a `pkg` source), or the source is the running or a queued install job (`the package is
  queued or installing; cancel it first`, as `/api/install/delete-source`; ponytail: a job queued after the check
  fails at its start on the missing file); 500 on source or cache deletion failure. It validates the
  source is inside a scan root with no symlink from the root down (links above the root are not checked), is not under any `.../user/app/` (an installed copy's
  files), and is a .pkg file, game directory or (image game) image file, then unmounts `/system_ex/app/<TID>` without force and deletes the source (an image: its mounts released first). If that
  fails, the cache and tile stay and the next pass remounts the title (a folder partly removed stays so).
  Then it uninstalls the home-screen entry (failure logged), removes the title from the launch set
  and its game row, wakes the scan loop, deletes the cache, and logs and optionally notifies.
  A body that is the path of a `duplicate` row of the title (`delete_duplicate`, after `lock_title`): only that source
  is deleted (the queued/installing check, `installed_refusal` and `safe_delete_source` as above), the row dropped,
  204; the library copy's registration, mount and cache stay (they belong to the title), no toast.
- `POST /api/hide/<TID>`, body: the game's `path` (an image game's mount folder; empty = any) -> `games/uninstall` below
  (`uninstall_keep`: off the home screen, source and its duplicates added to `exclude`), 204; also 409 when the
  body is not the current library source. A title never staged (no `/user/app/<TID>/sce_sys/param.json`, e.g.
  its first build failed) is only excluded: no uninstall. Errors as plain text with the same HTTP codes.
  A body that is the path of a `duplicate` row (after `lock_title`): only that path joins `exclude`
  (`change_settings`, scan woken), the row dropped, 204; the library copy stays registered. The Library's
  Duplicates chip (shown while the state lists a `duplicate`; All and the kind chips list them too) lists only these
  rows; their game sheets have Rebuild (per title, so the library copy's cache), Hide and Delete.
- `POST /api/hidden/delete`, body: an `exclude` path that `scan::read_source` reads as a game (an image file through
  `image::probe`, not mounted) -> its source deleted (an image: `remove_image`, its mounts released first; its
  registered source is a game folder in its mount, `image::holds`)
  (the guards of `/api/delete`: `State::work` try-lock, its title not running, not queued or installing,
  `safe_delete_source`, which also refuses a source under `/system` or `/system_ex`), then the path leaves `exclude`, 204; 404 when not excluded, 409 for an unreadable path or a
  guard, 500 when the delete or the save fails. When the path is the title's registered source (`cache::stamp_source`) and the registration is ours (`register::is_ours`; a source hidden by hand stays registered), the title is unmounted first (409 when busy) and uninstalled + forgotten after the delete, as `/api/delete`; a failed delete mounts it again (without a backport layer; the scan does not remount an excluded source). The title's cache stays (Purge). The Hidden screen's Delete.
- Files tab (`src/files.rs`; every one is reachable from the LAN, like the rest): `POST /api/files/list` (body a
  folder, empty = the drives) -> `{path, parent, free, total, entries: [{name, path, dir, size, mtime, link, image,
  mounted}], truncated}` (`free`/`total` null for the drives; drive rows add `total`, `free`), at most 10,000
  entries, 403 outside the drives, 404 missing; `POST /api/files/mkdir` (body the new folder's path) 204; mkdir, rename and a job also answer 409 `the drive is being ejected` for a path under a drive an eject is releasing (`install::ejecting`; a job checks `from` and `to`);
  `POST /api/files/rename` (body `{"path", "name"}`) 204, 400 a name that is not one plain name, 409 with the
  reason, 500 when the rename fails; `POST /api/files/job` (body
  `{"op": "copy|move|unpack|delete", "from", "to", "replace"}`, `to` empty for delete, `replace` default false)
  204 once checked, 409 with the reason (see "Files"), 400 bad op or a non-image unpack, 500 when the job thread can't start; `GET /api/files/job` -> the last job or `null`;
  `POST /api/files/cancel` 204, 409 when none runs.
- `GET /api/fan` -> `{enabled, current, stock, applied, other, soc, cpu, m2, history, interval}`: `enabled` = the fan
  thread runs; `current` the live target (one GET of `/dev/icc_fan`, null when it fails); `stock` (`fan_stock`, else 91);
  `applied` what this run last wrote (null = none or restored); `other` = current != applied while applied is set;
  `soc`/`cpu`/`m2` °C or null; `history` up to 200 SoC values (3 s apart, oldest first); `interval` 3. Without the
  thread: temperatures null, history `[]`. The UI polls it every 3 s only while the Fan tab is shown and fan_on; while off, one read on opening the tab and on
  a switch change (for `current` and `stock`).
- `GET /api/qr` -> `{url, svg}`: `http://<LAN IP>:8097/` (the source address of a UDP socket connected to
  192.0.2.1, `lan_ip`; nothing is sent; else the request's Host when it is a LAN IPv4) and its QR code (the `qrcode`
  crate, as ps5-dump-forge), 404 without either. Fetched each time Settings opens. Shown inside Settings > Appearance, after a separator on the right of its rows (hidden under 700px).
- `POST /api/unhide`, body: an `exclude` path -> as `manual/add` (`manual`): off `exclude` (into `include` when a folder above it is still excluded), saved, scan woken, 204;
  404 `not hidden` when it was not excluded, 400 for a path that is not absolute UTF-8, 500 when the save fails.
- `POST /api/unhide-all` -> `exclude` emptied in one `change_settings` save, scan woken, 204; 404 when it was empty.
- `POST /api/files`, body: an absolute folder path, empty = the scan roots that exist -> `{path, parent, entries: [{name, path, dir, size, link, excluded, included}], truncated}`
  (the roots: `path` and `parent` null; `storage::scan_roots`, so a root on an empty USB/extended slot is left out), a port of ps5-dump-forge's `listing::list_dir`: folders first, then by name, at most 10,000 entries, non-UTF-8 and
  unreadable entries left out, a link listed by its own path (the one `exclude` sees), `excluded` = `scan::excluded`, `included` = the path's own `include` entry overrides an `exclude` entry above it (scanned now, skipped without it). 400 for a path that is not absolute
  UTF-8, 404 when it does not exist, 500 for another read error. The view is Settings > Scan rules (Library & scan > Edit opens it at the main folders, ← Settings goes back): a folder's name opens it, the path above the list opens any folder on it, Up goes to `parent`, Main folders back to the roots, Browse drives (at the main folders) lists `state.drives`, Add as scan path inside a folder that is not a root, Remove scan path on each main folder row, a Scan switch before each name (on: scanned; a skipped name dimmed, "Skipped by the scan" or "Included back" under it); Circle/Backspace one folder back (to the roots from a scan root or a folder outside them, to Settings from the roots);
  The switch calls `/api/v1/manual/add` (on) or `/api/v1/manual/remove` (off) with the entry's path.
- `POST /api/scanpath` `{path, on}` -> 204: adds (`on`) or removes `path` (`exclude_entry`: absolute, no trailing `/`) in the effective scan paths (`scan_paths`, or `storage::all_default_roots()` when empty, so adding one path keeps the defaults, also for a drive plugged in later; ponytail: from then on the list is fixed, so a default added in a later release does not reach it), saved with `change_settings` (scan woken). Idempotent. 404 when an added path is not a folder, 409 `the last scan path` when a remove would leave no root that exists on a plugged-in drive (`root_present`), 400 `system folders are not scanned` when `on` is true for `/system`, `/system_ex` or a path under them (`/system_ex/app/<TID>` is our title stack), 400 for a bad body, 500 when the save fails.
- `POST /api/backport/delete/<TID>` -> deletes the title's `backport` from its library source (never a path
  from the request), 204. Guards of `lock_title` (404, 409 while a pass holds `State::work`, a game runs or the
  title builds); 404 `no backport`; 409 EPERM unless the path is absolute without `..`,
  named `<TID>*` directly in a dir named `backports` (any case), and it and its parent are real dirs (no symlink).
  A folder game's `/system_ex/app/<TID>` stack is first redone without the unionfs (`register::drop_backport`,
  never MNT_FORCE): a failure is 409 and nothing is deleted. Then `remove_dir_all` (failure 500, scan woken;
  a partial delete stays so), the row's backport cleared, a rebuild forced (pkg: the backport was copied into
  the cache; folder: its lib dir fed fakelib/), scan woken. Logged `<TID>: backport <path> deleted; rebuild queued`,
  rejections and errors with the title id and path.
- `POST /api/backports/delete-all` -> the same for every library title with a backport, under one try-lock of
  `State::work` (each delete wakes the scan loop); 204 when all succeed, 404 when none has one, else the highest
  failure code with one `<TID>: <reason>` line per failed title (the others are deleted).
- `POST /api/v1/<route>`: the subset of ShadowMount+'s API v1 (SMP `docs/api.md`) that Playden calls, on port 8097
  and on 127.0.0.1:10101 (ShadowMount+'s default API port), so clients on the console that only know ShadowMount+
  (Playden, RecompStore) reach it (#126). Loopback only on purpose (ShadowMount+ binds 0.0.0.0): ps5upload on a PC
  probes 10101 and would see both mounters running. Port 10101 answers only `/api/v1/` (anything else: the unknown-route 404 below);
  while ShadowMount+ still holds it, Kraken Mount binds it again every 2 s, and again after an accept error.
  Body: one JSON object (empty or whitespace = `{}`; anything else 400). Answer: JSON, HTTP 200 with `status: 0`,
  else `{status: <FreeBSD errno>, error}` with HTTP 400 (EINVAL), 404 (ENOENT; also an unknown route), 409
  (EBUSY, EPERM, EINVAL), 500 (a config save error's errno) or 501 (ENOTSUP). Routes (SMP meaning -> Kraken Mount):
  - `version` -> `{status, api_version: 1, kraken_mount_version, capabilities: ["list_games", "add_manual_source",
    "remove_manual_source", "uninstall_game", "rescan", "fakelib", "fakelib_unlisted", "reregister_missing", "game_info"]}`. A client
    checks a capability, not the version: `fakelib_unlisted` = `games/fakelib` takes a title not in the library yet;
    `reregister_missing` = a title uninstalled outside Kraken Mount registers again at the next pass, with no restart.
  - `games` -> `{status, count, games: [{title_id, name, version, path, runtime_path (folder: path; pkg: ""; an image game: `path` is the image file, `runtime_path` its mount folder),
    source_type: "folder"|"pkg"|"installed", managed: true (installed: false), installed (= registered), mounted, source_available (= source_present),
    status (the Kraken status), error ("" when none), fakelib_mode: "full"|"disabled" (overlay_off, folder and installed sources only)}]}`; library
    titles only (no `duplicate` rows); the three flags as in `/api/state`.
  - `games/info {title_id}` -> that title's `games` entry at the top level, its `status` being the API's 0 (as SMP
    answers it; SMP's size, patch and DLC fields are not sent); 404 ENOENT when the title is not in the library.
    RecompStore's installer polls it for its own tile until `installed` is true.
  - `manual/remove {path}` -> adds `path` to `exclude` (Kraken Mount sees every folder in its scan roots, so
    removing a manual source means not seeing it); `manual/add {path}` -> takes it off `exclude`. Both go by quer3q's
    rule (`set_excluded`): add then puts `path` in `include` while an `exclude` entry above it still covers it, and drops
    the `include` entries below `path` that no longer override an `exclude` entry (including a folder starts it over);
    remove first takes it off `include`, then adds it to `exclude` only while it is still scanned (entries below stay). `path` must be an
    absolute string without control characters or a `..` component (400 EINVAL), stored as config.rs does (trailing `/` trimmed). Idempotent:
    `{status, changed}`; a change saves the config, wakes the scan loop and logs `<path>: added to|removed from the
    excluded paths from the web API`.
  - `scan` -> wakes the scan loop, `{status}`.
  - `games/uninstall {title_id}` -> off the home screen, keeping the source and the cache (game-written files stay):
    the guards of `/api/delete` (`lock_title`: invalid or absent title 404 ENOENT; `State::work` held, a game running
    or this title building 409 EBUSY), `register::is_ours` (an installed copy or no staged param.json 409 EPERM, as
    auto-remove), `register::unmount_title` without force (failure 409 EBUSY); a `ps4pkg` title instead calls `ps4fake::remove` (failure 409 EBUSY with its text), the source path and the paths of its
    duplicates (else the next scan registers a duplicate) added to `exclude` and saved (not absolute 409 EINVAL; a save error 500, the next pass remounts), `register::uninstall`
    (failure 500 EIO, the exclusions this call added taken back: the next pass remounts it), then `register::forget`, the title out of the launch set and its game rows
    dropped, scan loop woken. Logged `<TID>: uninstalled from the web API, <path> kept and excluded`.
    ponytail: a non-UTF-8 source path is excluded by its lossy text, which then matches nothing.
  - `games/fakelib {title_id, mode}` (`disabled` = overlay off; `full` or `default` = on; `emulators` 501 ENOTSUP;
    other 400 EINVAL) or `{title_id, ignore_global_fakelib: bool}` (true = off; `mode` wins when both) -> adds the
    title to / removes it from `overlay_off`, logs `<TID>: overlay on|off` (`set_overlay`: invalid title id 404 ENOENT,
    off for a pkg of the library 409 EPERM, a failed save 500) ->
    `{status, fakelib_mode, saved: true, applies_on_next_launch: true, listed}`. A valid title id not in the library
    (`listed: false`) is still put in or taken off `overlay_off` and saved: a launcher sets it before its title folder
    is first scanned (scans wait while the launcher runs), so the first build already makes an empty `fakelib/`
    (`inputs_key` holds `overlay_off`). ponytail: such a title that turns out to be a pkg keeps its overlay
    (`cache::overlay_off` ignores pkg sources). The only way to set `overlay_off`: the game sheet has no switch.
- `GET /api/install` -> `{current: Job|null, queue: [id], results: [[id, text]], installable: [row], kept: [row]}`
  (see Install). Job = `{id, title_id, name, kind: "game"|"update"|"patch"|"dlc", done_bytes, total_bytes,
  phase: "wait"|"download"|"install", error}` (`error` is always null, reserved: a job's error is in `results`); `results` = the last result per source path: `done`, `cancelled` or
  the error text. Row = `{id (= path), path, title_id, name, version, kind: "game"|"patch"|"dlc", size, drive,
  installed_version|null, retail, pkg_retail}` (`retail`: the installed copy is retail, PS4 by the `scan::pkg_retail`
  signature check; `pkg_retail`: the package is an official patch). `installable` = patch/DLC packages of the last scan not installed yet; `kept` =
  `.pkg` duplicates of an installed title (kind `game`) plus patch/DLC packages already installed. A patch is
  installed when the installed copy's appmeta version is not older than the patch's (a patch with no version stays
  installable; `/user/patch/<TID>` is not read, ponytail); a DLC when `sceAppInstUtilGetAddcontInstalledStatus`
  says state 4, remembered for 60 s or until the job records a new result (each call swaps the process
  credentials); while a long sceAppInstUtil call runs or waits (`install::appinst_busy`: an `AppInst` holder such
  as InstallAll, or `submit`) the remembered answer is reused with no native call. ponytail: a check, not a
  try-lock; a long call that starts right after the check still blocks that request. The UI polls it with `/api/state` (2 s) while the Install screen is open or an install runs. The Install screen has four tabs, each with its count: Running (`current` plus the queue; the queue is listed above the After install switch, `install_delete_source`, also in Settings), Patches and DLC (`installable` by kind) and Installed (`kept`). The `current` job's card is pinned above every tab while it runs. In each list the running and queued rows come first; two or more rows of one title id fold into a stack (its count, opened by a press; a stack holding a running or queued row opens by itself). It opens on Running.
- `POST /api/install`, body = the path of a library or duplicate `.pkg` game (the duplicate of an installed title is
  its Update) or of a patch/DLC package -> 204 queued; 404 not in the last scan; 400 empty body, a non-pkg source, a
  patch whose game is not installed; 409 already queued or running. No refusal while a game runs (the job waits).
- `POST /api/install/cancel` -> 204; 404 when nothing runs (also once the job returned: its result is recorded and
  `current` cleared at once).
- `POST /api/install/delete-source`, body = a `kept` row's path -> 204 after: `State::work` free (else 409), not
  queued or installing (409), in `kept` now (409; a duplicate `.pkg` newer than the installed version is not kept), `installed::is_installed(tid)` for patch and
  base rows (409; a kept `dlc` row is already the DLC's installed status, since a DLC installs regardless of the base
  game), `safe_delete_source` as a
  `.pkg` (409 with the reason). Removes the file only (no uninstall, no cache change), drops it from the game and
  package rows, wakes the scan.
- `GET|HEAD /pkg/<token>/<name>` (loopback only): the running install's `.pkg` for the console installer (see Install).
- Network storages (`src/netfs/store.rs`, `flink.rs`; every one is reachable from the LAN, like the rest): `GET /api/network`
  -> `{storages: [{id, name, protocol, host, port, user, has_pass, packages, online, error, checked, free, pkgs}], pairing:
  null|{address, check, state: connecting|waiting|done|denied|failed|cancelled, error, id}}` (never a password or FLINK
  secret); `POST /api/network/save` `{id?, name, protocol: smb|ftp|nfs, host, port, user, pass?, packages}` -> 200 `{id}`,
  400 bad field or type (`pass` absent or null keeps the saved one for the same server), 404 unknown id, 409 at 9 storages or
  while in use (a Dump Forge entry takes only `name` and `packages`); `POST /api/network/pair` `{host, port?}` -> 202, 400 bad or
  non-local address, 409 while one runs or at 9 storages; `POST /api/network/pair/cancel` -> 204; `POST /api/network/forget`
  (body the id) -> 204, 404, 409 in use; `POST /api/network/refresh` -> 204 (reconnect all, rescan packages).
- `POST /api/ntfs/write` `{vol, on}` -> 204; 404 unknown volume; 409 with the reason (dirty volume, a Files job uses it).
- `/api/state` `drives` lists the local drives, then `store::drives()` (kind `net`: `protocol`, `online`; kind `ntfs`:
  `writable`, `dirty`, `reason`, `ejectable` true). `GET /api/install` rows include the network packages (deduped by path);
  `POST /api/install` takes a `net://`/`ntfs://` `.pkg` (400 not `.pkg`, 404 unreadable, 409 still being copied);
  delete-source of a network row only inside its storage's packages folder.
- `POST /api/eject`, body: the drive's mount path (`/mnt/usb0`, or `ntfs://<vol>`: hold, 409 while a Files job or an install
  uses it, then `ntfs::eject`) -> 204 once the path is no longer a
  mount point; 400 when not ejectable, 404 when not mounted, 409 while the scan loop is in a pass
  (try-lock of `State::work`, held to the end so no pass builds, registers or remounts meanwhile),
  while a game runs, 409 `an install is running` when `install::hold_drive` refuses (the hold is taken before the Files job check and kept to the end, so no Files job or install starts on the drive meanwhile), while a Files job runs, when another partition of the same disk (`/dev/daN` followed by the end, `p` or
  `s`) is mounted, when a title mount from the drive cannot be unmounted (error text), or when the
  drive changed (`km_usb_eject` ENOENT/ESTALE); 502 with errno and native status in hex when the
  request fails, or when the mount is still there after 5 s (polled every 100 ms). Before the request it
  unmounts, without force, every `/system_ex/app/<TID>` whose source (minus `<above>:`) is the drive
  or under it, and releases the PS4 fake installs whose package is on it (409 "a PS4 game's package on this drive is still in use" when one stays; the scan mounts them again); other mounts are left to the system (as SMP). Then it wakes the scan loop: the next
  pass forgets the gone drive's games, or after a failure remounts the titles. Every outcome is
  logged as `eject <path>: ...`.
- `GET /icon/<TID>` icon0.png, `GET /pic/<TID>` pic0.png (or pic1.png): from the source's sce_sys, fallback
  `/user/appmeta/<TID>/`, then (pkg) from the .pkg itself via `cache::pkg_file`, then (PS4) the clear entries of the
  base `.pkg` or of an installed game's own `app.pkg` (`scan::cnt_file`); 404 when none. Keyed by title id; the UI must re-request when the title id appears.
  The page asks with `?v=<cache_built>`; a 200 is kept by the browser 30 days (`web.rs` `art`). ponytail: art that changes without
  a new `cache_built` (an appmeta icon before the first build) can show the old copy until then.
- At most 32 connections are handled at once (ports 8097 and 10101 together); a further one is closed at accept. Each socket has a 5 s read timeout (fires only when no bytes arrive; the `/pkg` Range server sets its own), so an idle client frees its thread; a request not read whole within 10 s is dropped unanswered (a client trickling bytes).
- `GET /file/data/...` only with `debug=1`; 404 when any path component is a symlink. `POST /api/quit`: loopback with an empty body (a newer copy
  taking over) or body `shutdown` from any host (the UI's Stop button, toast "Kraken Mount stopped"; first
  `shutdown::release_all`: our title stacks and images are unmounted, see Shutdown; a newer copy unmounts nothing); both call `fan::restore_on_stop` right before the exit (not the
  port-taken exit of `rebind`: the newer copy owns the fan then); 409 while a game runs or an install runs or is queued, and (a newer copy only) while a scan pass holds `State::work`:
  quitting mid-build would leave a cache without `.built`; once taken, the lock is held until exit. A copy loaded by
  hand or by a payload manager during a build longer than `take_port`'s 5 s therefore exits with the port-busy toast.

## Self copy and start on open (as Dump Forge)
`ps5/build.sh` first writes `target/ps5/ui.html.gz` (the page from `locales/build.py page`, `gzip -9n`; both stages
embed it, feature `ui-gz`, env `KRAKEN_UI_GZ`), then builds twice: stage 1, then stage 2 (`--features self-copy`,
env `KRAKEN_SELF_ELF`) embedding stage 1 and the assets (ampr-emu-ng, dlc_emu, pgo_stub with their `VERSION`s,
`icon0.png`). Stage 1 embeds no asset: `main::bundled(name)` reads `/data/krakenmount/bundle/<name>` there (the
embedded bytes in stage 2). A missing bundle file is logged once per name (`bundle: read <path>: <error>; push
kraken-mount.elf again`) and that asset is skipped: the installed ampr-emu-ng stays, caches are built without the
emulators (and the `emus` state is not compared, so a fresh fakelib keeps the ones it has), no icon is written.
The bundled ampr-emu-ng is identified by its version, length and crc32, computed once per start.
The pushed stage 2, before it takes the port, toasts or starts a thread: writes each asset to the bundle dir, then
stage 1 to `/data/krakenmount/kraken-mount.elf` (each only when the size or bytes differ; temp + fsync + rename,
0777; the last pushed wins), sends stage 1 to elfldr (127.0.0.1:9021, `update::send_to_elfldr`), logs
`handover: ... sent to elfldr; this copy exits` and exits. Stage 1 then starts as any copy does (`take_port`).
When a write or the send fails it logs `handover: <error>; this copy stays` and goes on as the full instance with
its embedded assets (a failed asset write leaves the old self copy in place). The tile opens the AppCache'd page; on the console's own browser
(127.0.0.1:8097) a failed `/api/state` makes it ask elfldr once per page load:
`GET http://127.0.0.1:9021/data/krakenmount/kraken-mount.elf?args=serve&pipe=0&n=<nonce>`, then it keeps polling.
Self-update (as Dump Forge): `POST /api/self_update` sends the newer release's `kraken-mount.elf` to elfldr
(127.0.0.1:9021); that copy, being a stage 2 build, saves its bundle and its own stage 1 as the self copy and hands over to it, and
stage 1 takes over port 8097 (`web::take_port` asks this one to quit), so the tile starts the new version. ps5-payload-manager updates it too:
each release carries `payloads.json` (a custom repository, `https://github.com/quer3q/kraken-mount/releases/latest/download/payloads.json`).
- Requests are capped at 16 KiB: head too large 431, head + Content-Length too large (or overflowing) 413,
  non-numeric Content-Length 400.

## Build and check
`cargo check --workspace --locked --target x86_64-unknown-freebsd` (fast, host; CI runs it with `RUSTFLAGS=-Dwarnings`). The main
crate builds only for the PS5 target, so it has no tests; the pkg crate's crypto tests run on the host:
`cargo test -p kraken-mount-pkg --locked`. CI (`check` job) also runs `node --check` on the scripts of the built page (both `<script>` blocks extracted into one file).
Texts live outside the code, one JSON file per language: `locales/ui/` (the web page) and `locales/toasts/` (`include_str!` in `src/i18n.rs`),
`en.json` being the source of the keys. `locales/build.py` fails on a bad file, an unknown or repeated key, an empty text, `{name}` placeholders
that differ from English, or `LANGS` / `UI_LANGS` / `locales/ui` naming different languages; a missing text is only listed and shows in English.
`build.py review <language>` prints each text under the English one. `src/ui.html` holds the `__MESSAGES__` and `__VERSION__` marks, so it runs only
once built (`python3 locales/build.py page <file>`). `locales/README.md` is the translators' guide.
The image takes the PS5 SDK's last release for its prebuilt libc++ and libunwind and installs a pinned commit of the SDK's master over it
(`SDK_COMMIT` in `ps5/Dockerfile`), whose crt knows the kernel offsets of newer firmware.
Full payload: `ps5/build.sh` (Docker); it checks `vendor/ntfs-browser/SHA256SUMS` and `vendor/ntfs-3g/SHA256SUMS`, compiles the vendored disk code
(`-O2`, third-party: no `-Werror`) into `target/ps5/shim/ntfsb_*.o` and `ps5/ntfs3g.c` (`-Werror`) against NTFS-3G
built in the image under `/opt/ntfs-3g`; `ps5/linker.sh` links them.
Release (`.github/workflows/build.yml`, on a `v*` tag): checkout, the tag must equal `v` + Cargo.toml's version,
`sha256sum -c SHA256SUMS`, then `ps5/make-payloads-json.sh kraken-mount.elf payloads.json`, and a draft release with
`kraken-mount.elf`, `SHA256SUMS` and `payloads.json` (not in SHA256SUMS).
`ps5/make-payloads-json.sh <elf> [out.json]` (default `payloads.json`): the ps5-payload-manager catalog
(schema: itsPLK/ps5-payload-manager `CUSTOM_REPOSITORIES.md`), top-level `name` "Kraken Mount" and one payload: id
`kraken-mount`, name `Kraken Mount`, filename `kraken-mount.elf`, url
`https://github.com/$GITHUB_REPOSITORY/releases/download/v<version>/kraken-mount.elf` (repo default
`quer3q/kraken-mount`), version `v<Cargo.toml version>`, `last_update` (`PAYLOADS_DATE`, default today UTC), a
one-line description, category `Utilities & Tools`, checksum = sha256 of the ELF, author `quer3q`, source and
details_url. The ELF must be named `kraken-mount.elf`. Written with printf, then parsed back (jq, else `python3 -I`).
