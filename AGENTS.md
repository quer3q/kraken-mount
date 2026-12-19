# AGENTS.md

Instructions for coding agents working in this repo. Read this first, then `DESIGN.md`.

## What this is

Kraken Mount: a Rust ELF payload for the PS5 (jailbroken, elfldr). It finds games on the internal SSD
and USB/extended drives, keeps a per-game cache on the internal SSD, registers each game on the home
screen without installing it, and at launch mounts the game's fakelib plus ampr-emu-ng into the game
sandbox. Web UI on port 8097 (opened from the "Kraken Mount" home-screen tile).

- Sources: debug FPKG `.pkg` files, game folders (plain, zstd or LZ4 AMPR packs) and `.exfat`/`.ffpkg`/`.ffpfs`/`.ffpfsc`
  images (read by ps5-dump-forge's readers, then mounted read-only as a folder source; `src/image.rs`), plus games installed on the
  console (`/user/app`, extended storage), which are never registered; with `ampr_installed` (per game) an internal
  debug FPKG install runs through ng from its `app.pkg` (cache mounted at `/system_ex/app/<TID>`, no license check). FPKG games and patch/DLC `.pkg` files can be
  installed through the console installer (game sheet Install for FPKG games, Install tab for patch/DLC).
- PS4 (CUSA) games, the ShadowMountPlus way: folders named by `sce_sys/param.sfo` (a `param.json` without a titleId does
  not count), images holding one. A fake-signed PS4 base `.pkg` is fake-installed the ps4mount way (`src/ps4fake.rs`: install
  files, an `app.pkg` symlink in `/system_data/krakenmount/app/<TID>`, nullfs over `/user/app/<TID>`, InstallAll; the system
  mounts the PFS at launch). Kraken never mounts a PS4 PFS or LVD itself (console-tested: it fails, one option set panicked
  the kernel). The Files tab can still unpack a PS4 `.pkg`; PS4 base, patch and DLC packages also install through the console
  installer (Install tab). A patch needs the base installed (on a registered-only title the installer fails with 0x80020002);
  a patch for a fake-installed title is not supported yet. Nothing else.
- ampr-emu-ng ("ng") is NOT built here: it is its own project. Its released `libSceAmpr.sprx` is
  bundled from `vendor/ampr-emu-ng/`; to update, replace the file, `SHA256SUMS` and `VERSION` from
  the new GitHub release. A file put into `/data/krakenmount/ampr/` by hand overrides it. Do not edit the ng project from here unless the task asks for it.
  `vendor/dlc_emu/` and `vendor/pgo_stub/` are drakmor's released binaries (DLC and PlayGo
  emulators, added to a fakelib only when missing); to update, replace the sprx files, `SHA256SUMS`
  and `VERSION` from the new GitHub release.
- References (read-only): ShadowMountPlus (SMP, the C original of the register/fakelib/backport
  logic), ps5-dump-forge (toolchain, self copy, tile, toasts, UI patterns) and ps4mount (the C original of the PS4 fake
  install; GPL-3.0-or-later, `THIRD_PARTY_NOTICES`).

## Layout

| Path | What |
|---|---|
| `src/main.rs` | start-up, scan loop (pauses while a game runs), self copy |
| `src/start.rs` | fast start: `last_pass.json`, the last pass's library shown and mounted before the first scan |
| `src/soft.rs` | the soft pass: background drain of access walks and cache sizes |
| `src/memo.rs` | `scan_memo.json`, the disk copy of the scan's read memos (probe, param, class, own ampr) |
| `src/config.rs` | `/data/krakenmount/config.toml` settings |
| `src/storage.rs` | drives and default scan roots |
| `src/scan.rs` | game discovery, backports, duplicates (rank: installed, FPKG and PS4 fake install, zstd, LZ4, plain), patch/DLC packages, PS4 (`ps4`, `parse_sfo`, `read_game`, `Kind::Ps4Pkg`) |
| `src/ps4fake.rs` | PS4 fake install: eligibility, install files, hold dir, the `/user/app/<TID>` nullfs, remove |
| `src/image.rs` | game images (exFAT, UFS, PFS, PFSC): LVD attach, read-only mount, release |
| `src/image/probe.rs` | reads an image without attaching it (ps5-dump-forge-pfs, ps5upload-fpkg): its game folder and param.json or param.sfo |
| `src/installed.rs` | games installed on the console (a symlinked `app.pkg` is a fake install, not one), the `installing/<TID>` markers, the retail check |
| `src/crash.rs` | crash reports (`crashes.json`), the last crash per title |
| `src/install.rs` | the install queue and job, the loopback `.pkg` Range server, the installer FFI |
| `src/cache.rs` | per-game cache `/data/krakenmount/caches/<TID>`, freshness, `.built`, purge; a PS4 title's fakelib stays empty |
| `src/ampr_index.rs` | writes `ampr_emu.index` + `ampr_assets.index` for pkg caches |
| `src/register.rs` | home-screen registration, `/system_ex/app/<TID>` mounts, the tile |
| `src/launch.rs` | launch watcher: the fakelib overlay, writable `/app0`, `/app0/kraken` |
| `src/launch/nsfs.rs` | NSFS redirects of an installed game's backport loose files into the sandbox /app0 |
| `src/web.rs`, `src/ui.html` | HTTP server and the single-file UI |
| `src/files.rs` | Files tab: browse, mkdir, copy/move/unpack/delete jobs, refusals |
| `src/sys.rs` | log, toasts, mount syscalls, kstuff probe |
| `src/net.rs` | HTTPS GET over the console's sceHttp/sceSsl (ampr-emu-ng auto-update, self-update) |
| `src/shutdown.rs` | console shutdown and rest-mode watch, release_all (title stacks, then images, then the PS4 fake-install mounts; also the UI's Stop) |
| `src/fan.rs` | Fan tab: the `/dev/icc_fan` target temperature, SoC/CPU/M.2 temperatures (`fan_*` settings, `GET /api/fan`) |
| `src/update.rs` | self-update: latest Kraken Mount release checked at start, `/api/self_update` sends it to elfldr |
| `src/i18n.rs` | toast texts in the console language (27 languages; the UI has 11) |
| `crates/kraken-mount-pkg` | FPKG reader and its Kraken decoder (`decoder` module); the PS4 install-file builders (`ps4fake`, port of ps4mount build.c) |
| `ps5/` | Docker build, linker, C shims (`compat.c` holds PS5 libc adapters, `appdb.c` writes app.db through the SQLite amalgamation the Dockerfile fetches) |
| `ps5/installer.c` | `sceAppInstUtilInstallByPackage` with the creds swap (port of dump-forge `forge_pkg_install`), status, cancel, one AppInstUtil lock |
| `ps5/make-payloads-json.sh` | the release's `payloads.json` for ps5-payload-manager (run by the build.yml release job) |
| `DESIGN.md` | the contract: paths, settings, cache rules, flow, module interfaces, web API |

## Build and check

- Fast check (host, no Docker): `RUSTFLAGS=-Dwarnings cargo check --workspace --locked --target x86_64-unknown-freebsd` (as CI). Must be 0 errors and
  0 warnings.
- Payload: `ps5/build.sh` (Docker, two stages: stage 1 is the saved copy, stage 2 embeds it) ->
  `target/ps5/kraken-mount.elf`. A link error like `undefined symbol: X@FBSD_1.0` means the PS5 libc
  lacks that versioned symbol: add an adapter in `ps5/compat.c` (see `statfs`).
- The main crate builds only for the PS5/FreeBSD target, so it has no `cargo test`; the pkg crate's tests run on
  the host (`cargo test -p kraken-mount-pkg --locked`, also in CI). For non-trivial logic in the main crate,
  copy the pure functions into a scratch file, compile with `rustc` on the host and assert on a fake
  directory (done for the cache rebuild logic). UI script: extract both `<script>` blocks and run `node --check`.

## Rules

- Naming: "Kraken Mount" in anything the user sees (UI, toasts, tile); `kraken-mount` for identifiers.
  Paths on the PS5 stay `krakenmount` (`/data/krakenmount/...`, `/user/data/krakenmount/...`): never
  rename them.
- `DESIGN.md` is the contract. Change it together with the code, and keep module interface names.
- Mount safety: never `MNT_FORCE` from register/purge; a busy mount means a running game. The scan loop
  must not build, register or purge while a game runs (`running` set from the launch watcher). A running
  homebrew (`scan::homebrew`) does not pause it, but its own title is never touched and purge still waits.
  The same holds for `/user/app/<TID>`: only a nullfs of our hold dir is ever unmounted there, never forced, never while
  `/mnt/sandbox/pfsmnt/<TID>-*` exists.
  The one system mount Kraken takes down is ShellCore's nullfs of `/system/common/lib` in an ended sandbox
  (`launch.rs` `poll_rests`): only after the session with an overlay ended, as the sandbox's last mount in two
  looks in a row, with no process of the title alive, never forced.
- `/app0` is writable. Game-written files in a cache survive Rebuild (`.built`); only Purge deletes them.
- Old-layout caches (`/data/krakenmount/<TID>`) are deleted by hand: no cleanup code for them.
- Pkg-specific behaviour in ng goes behind `pkg_mode()`; zstd/LZ4 behaviour stays unchanged. Pkg perf
  changes need an A/B launch of at least two pkg games, with numbers.
- PS4 titles (`scan::ps4`, the CUSA prefix) never get ampr-emu-ng, dlc_emu/pgo_stub, a fakelib overlay, NSFS
  redirects, the fonts nullfs, a snd0info app.db write or the kstuff toast, and the UI shows no ng or PlayGo
  switch for them. They keep a cache with `.done` so the launch watcher marks them running. A fake-installed title
  (`Kind::Ps4Pkg`) gets nothing mounted in its sandbox and no `/system_ex/app` stack; no pfs/LVD mount code or probe for
  PS4 packages, ever.
- Licenses: a dependency added or bumped in `Cargo.lock` gets its license text in `THIRD_PARTY_NOTICES`.
- Style: smallest correct diff, no new dependencies (approved exceptions: `qrcode`, no default features, for `GET /api/qr` as in ps5-dump-forge; `ps5-dump-forge-pfs` and
  `ps5upload-fpkg` from ps5-dump-forge, pinned by git rev, for the image readers), `ponytail:` comment on deliberate shortcuts and
  their limits, errors logged with the title id and path.
- UI: plain JS + CSS in one file, works on the PS5 browser (old WebKit, D-pad, 1920x1080) and phones;
  no external requests.
