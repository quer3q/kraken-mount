<p align="center"><img src="docs/logo.png" width="128" alt="Kraken Mount"></p>

Runs on a jailbroken PS5 and mounts games from the internal SSD, the M.2 drive and USB drives: each game gets
its own home-screen tile without being installed. It reads debug FPKG (`.pkg`), game folders (plain, or packed
into `zstd` or `LZ4` asset packs) and `exfat`, `ffpkg`, `ffpfs` and `ffpfsc` images. PS4 games work too: game
folders, images and fake-signed `.pkg` files.

## Features

- **Every mount format**: debug FPKG, plain and packed game folders, and the images that ShadowMount+'s tools
  and PS5 Dump Forge make, mounted read-only. For large, demanding games, install the FPKG natively to the
  internal SSD instead.
- **Library**: every game found on the console's drives, with covers, search and drive filters, and the
  games installed on the console beside them.
- **PS4 games**: PS4 game folders and images get their own tile the same way, and a fake-signed PS4 base `.pkg`
  is fake-installed without unpacking it.
- **Console installer**: FPKG games, patches and DLC install through the console's own installer, PS4 ones too.
- **Network storages**: SMB, FTP and NFS shares and a paired Dump Forge show up in Files, and the packages in a
  folder you pick on them join the Install lists.
- **NTFS USB drives**: a built-in NTFS driver reads and writes them, in Files and on the Storage screen.
- **Backports**: a `backports/<TITLE_ID>` folder is applied at launch, to installed games too.
- **ampr-emu-ng bundled**, plus the DLC and PlayGo emulators for games that need them and ship none.
- **Fan control**: a fan target temperature while a game runs or all the time, with per-game targets.
- **Crash reports**: the last crash of each game, with an issue report one button away.
- **ShadowMount+ API**: launchers such as Playden and RecompStore work with it.
- **Self-update** from GitHub, and a ps5-payload-manager catalog.

## Download and run

- **Load it**: download `kraken-mount.elf` from [Releases](https://github.com/quer3q/kraken-mount/releases)
  and send it to elfldr's port 9021 (`nc -w 3 <ps5-ip> 9021 < kraken-mount.elf`) or load it with
  payload-manager. The ELF you send saves a slim copy of itself and its bundled files under
  `/data/krakenmount/`, starts that copy and exits, so the copy that keeps running is the one the tile
  starts. ShadowMount+ must not be running; Kraken Mount waits until it stops. Kraken Mount starts
  without kstuff, but fake-signed games need kstuff to start, and Kraken Mount shows a notification when one
  fails to start without it.
- **Add games**: put each game in a scan root, or in a folder directly inside one (for example
  `/data/homebrew/rpg/<game>`). By default deeper folders are not scanned (the Scan depth setting raises it), and a drive root only takes games placed
  directly in it:
  - internal SSD: `/data/homebrew`, `/data/etaHEN/games`
  - M.2 or extended drive (`/mnt/ext0`, `/mnt/ext1`): `homebrew`, `etaHEN/games` or the drive root
  - USB drive (`/mnt/usb0` to `/mnt/usb7`): `homebrew`, `etaHEN/games` or the drive root

  Each game gets a "<name> registered" notification and its own home-screen tile.
- **Open the UI** from the "Kraken Mount" home-screen tile, or in any browser on the same network:
  `http://<ps5-ip>:8097`.
- **Keep it updated with [ps5-payload-manager](https://github.com/itsPLK/ps5-payload-manager)**: add
  `https://github.com/quer3q/kraken-mount/releases/latest/download/payloads.json` as a custom
  repository. Each published release carries that catalog (the `.elf` and its SHA-256, which the manager
  checks on every download); `latest` is the newest release that is not a pre-release. Kraken Mount's own
  **Update** does not change the manager's copy: if the manager loads Kraken Mount at boot, it starts the
  version the manager last installed, so update it in the manager too.

## Web UI

The screens are Library, Install, Backports, Storage, Hidden, Files, Fan and Settings. The Hidden screen lists the
games hidden through the `exclude` setting, with **Unhide**. The Files screen browses the console's folders and makes folders, renames, copies, moves, unpacks and deletes, with refusals for system and mounted paths. Settings > Scan rules browses the scan folders: a switch before each name keeps a folder or file out of the scan or brings it back, even inside an excluded folder (the `include` setting), and a folder can be added as a scan path or a scan path removed.

When a game crashes, its game sheet shows the last crash and a **Report** button that builds an issue
report. Crashes are kept in `/data/krakenmount/crashes.json`.

## Installing to the console

FPKG games install from their game sheet in the Library (**Install**), and the Install tab lists the patch
and DLC `.pkg` files found in the scan roots. Both send the `.pkg` to the console's installer. The Install
tab appears while something is queued, installable or kept, and shows the queue and the results. A patch
needs its game installed first. Installing needs fpkg-enable and ppr-patch loaded, along with kstuff.

With the `install_delete_source` setting (the Install tab's checkbox, off by default), Kraken Mount deletes
the source `.pkg` once the install is done.

Games installed on the console (`/user/app`, extended storage) show in the Library too. Kraken Mount never
mounts, hides or deletes them.

## PS4 games

A PS4 game (title id `CUSA...`) is found by its `sce_sys/param.sfo` and shows under the PS4 filter in the
Library. A game folder or an image registers like a PS5 game. A fake-signed PS4 base `.pkg` is
fake-installed: Kraken Mount writes the files an install leaves behind, links them to the `.pkg` where it
lies, and the console reads the package itself at launch. A package that can't be fake-installed gets a
card with only **Install**, which sends it to the console's installer.

PS4 games get no ampr-emu-ng, no DLC or PlayGo emulator, no fakelib and no backport. Trophies work only for an
installed or fake-installed game; a folder or image game runs without them. A patch needs the game installed
through the console's installer first: a registered folder or image game and a fake install don't take one.
DLC `.pkg` files install from the Install tab. [docs/ps4.md](docs/ps4.md) walks through a base game, its update
and DLC.

## Backports

Put the backport files in a folder `backports/<TITLE_ID>*` in any scan root: `/data/homebrew/backports` or
`/data/etaHEN/games/backports` on the internal SSD, and with the default roots `<drive>/backports`,
`<drive>/homebrew/backports` or `<drive>/etaHEN/games/backports` on a USB or M.2 drive. Kraken Mount looks
in the game's own root first (the first root for a game installed on the console), then in the other roots,
then in `/data/homebrew/backports`. The `backports` setting (on by default) applies them.

A game installed on the console takes the whole backport too. Its lib dir goes into the fakelib, and NSFS
redirects put its other files into the game's `/app0` at each launch; the install itself does not change.
The Backports screen lists these folders with **Delete**.

## ampr-emu-ng

[ampr-emu-ng](https://github.com/quer3q/ampr-emu-ng) comes bundled, and Kraken Mount installs it into
`/data/krakenmount/ampr/` at start. To run another build, put its `libSceAmpr.sprx` there; it stays until
you delete it.

A game installed on the console uses ampr-emu-ng only with the `ampr_installed` setting, which is off by
default and can be set per game in the game sheet. While it is off, the game's own `libSceAmpr.sprx` stays
out (the install's copy is hidden at launch through NSFS, and the backport's is dropped), so the system's
runs. An internal debug FPKG install whose package carries its own ampr emulator always runs through
ampr-emu-ng, because on the system's AMPR it hangs the console. The game sheet locks the switch on for it.

## DLC and PlayGo emulators

A game that needs the DLC or PlayGo emulator and ships none gets the bundled one in its fakelib (setting
`add_emulators`, on by default). Kraken Mount keeps a game's own copy unless it is a known older release of
the bundled one, which it upgrades. The PlayGo stub can be turned off per game in the game's details. See
[DLC emulator](docs/dlcemu.md) and [PlayGo stub](docs/playgo.md).

## Fan control

The Fan screen sets the console's fan target temperature (setting `fan_on`, off by default). You can pick a
preset or a custom value, apply it only while a game runs or all the time, and set targets per game; a live
chart shows the temperatures. Kraken Mount writes the console's own value back when the game exits and when
Kraken Mount itself stops.

## Launchers

Launchers on the console that use ShadowMount+'s API, such as Playden and RecompStore, work with Kraken
Mount. It answers that API on port 8097 and on `127.0.0.1:10101`.

## Updates

At start, Kraken Mount checks GitHub for the latest release. When a newer one is out, the web UI shows
"Kraken Mount <version> is available". **Update** downloads it and sends it to elfldr (port 9021), and the
new copy takes over. Close the running game first.

## Network storages and NTFS drives

Add a storage on the Storage screen's Network tab. SMB, FTP and NFS need the address; SMB and FTP also take a user
and password (SMB without one logs in as guest). A Dump Forge on a PC or another console is paired instead: Kraken
Mount asks, and you allow it in Dump Forge once both show the same six-digit number. Storages connect in the
background when Kraken Mount starts. Their files show in the Files tab, where you can copy and move between them and
the console's drives, and a storage's packages folder adds its packages to the Install tab. The storages and their
passwords are kept in `/data/krakenmount/network.json` (mode 0600). Dump Forge traffic is authenticated, not
encrypted.

The PS5 can't read NTFS, so Kraken Mount reads NTFS USB drives itself with NTFS-3G. They
appear on the Storage screen's USB tab and in Files. A drive Windows shut down cleanly is writable (the switch on its
card turns that off); one left dirty or hibernated by Fast Startup stays read-only. Eject an NTFS drive on its card
before you unplug it.

## Files

Kraken Mount keeps game caches in `/data/krakenmount/caches/<TITLE_ID>`, its settings in
`/data/krakenmount/config.toml` and its log in `/data/krakenmount/kraken.log`.

## Build

The payload builds in Docker with `ps5/build.sh`; the output is `target/ps5/kraken-mount.elf`.

To fix a translation or add a language, see [locales/README.md](locales/README.md).

See [AGENTS.md](AGENTS.md) for the layout and the rules, and [DESIGN.md](DESIGN.md) for the paths, settings,
cache rules and web API.

## Thanks

Big thanks to **[drakmor](https://github.com/drakmor)**, author of
**[ShadowMountPlus](https://github.com/drakmor/ShadowMountPlus)**: home-screen registration, the fakelib
sandbox overlay, backports, image mounts and the fan control are ported from it.

Thanks again to **[drakmor](https://github.com/drakmor)** for the two bundled emulators.
**[dlc_emu](https://github.com/drakmor/dlc_emu)** (`libSceAppContent.sprx`,
`libSceNpEntitlementAccess.sprx`, `libSceGameUpdate.sprx`) is added to a game's fakelib when the game has a
`dlc_emu.ini` at its root. **[pgo_stub](https://github.com/drakmor/pgo_stub)** (`libScePlayGo.sprx`) is
added when the game's `eboot.bin` imports `libScePlayGo` and the game ships none. A known older release the
game ships is upgraded; any other copy is kept.

Thanks to **[ps5-payload-sdk](https://github.com/ps5-payload-dev/sdk)** for the PS5 toolchain, and to
**[ps5-dump-forge](https://github.com/quer3q/ps5-dump-forge)** for the console install path
(`ps5/installer.c`), the build setup, the self copy, the home-screen tile, the toasts, the image readers and the
SMB, FTP, NFS and Dump Forge (FLINK) clients.

Thanks to **[gasb07](https://github.com/gasb07)** for **[ps4mount](https://github.com/gasb07/ps4mount)**: the
PS4 fake install is ported from it.

Thanks to **[abcde6543](https://github.com/abcde6543)** for
**[PS5-NTFS-BROWSER](https://github.com/abcde6543/PS5-NTFS-BROWSER)**: its raw-disk and partition code is built in for NTFS USB drives.

Thanks to **[owendswang](https://github.com/owendswang)** for the PS5 port of NTFS-3G in
**[ps5-web-file-manager](https://github.com/owendswang/ps5-web-file-manager)**, which Kraken Mount's NTFS driver follows.

## License

GPL-3.0-or-later (`LICENSE`). Third-party notices are in `THIRD_PARTY_NOTICES`.
