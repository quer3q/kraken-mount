# PlayGo stub (pgo_stub)

Kraken Mount mounts folder and pkg games instead of installing them, so the console has no PlayGo
install record for them (a game installed on the console has its own). A game that asks PlayGo about its install state can then decide it is not fully installed and ask
you to finish the download. Kraken Mount bundles drakmor's
[pgo_stub](https://github.com/drakmor/pgo_stub) (release 0.6, GPL-3.0), a replacement
`libScePlayGo.sprx` that reports every chunk as available and installed.

## When it is added

When Kraken Mount builds or refreshes a game's cache, it adds `libScePlayGo.sprx` to the cache's
`fakelib/` if both are true:

- the game's `eboot.bin` imports `libScePlayGo` (with a backport that has its own `eboot.bin`, that
  one is checked; a game just installed on the console, whose files the system has not mounted yet,
  is checked through the `eboot.bin` inside its `app.pkg`);
- neither the game's `fakelib/` nor the backport's has a `libScePlayGo.sprx` yet (where a `fakelib2/`
  is used, only that folder counts: the backport's first, then the game's when the backport has no lib folder).

It replaces a `libScePlayGo.sprx` the game or backport ships only when that file is a known older
pgo_stub release (0.4 or 0.5), upgraded to the bundled one (log line `fakelib: upgraded`); any other
copy is kept as it is.

## Check that it was added

Look in `/data/krakenmount/kraken.log` for a line like this:

```text
<TID>: fakelib: added libScePlayGo.sprx (pgo_stub 0.6)
```

If a game has no such line, its `eboot.bin` did not match, the game already has its own file, or
`add_emulators` is off, or the stub is turned off for that game (`playgo_off`).

## Optional config: playgo_stub.dat

The stub reads `/app0/playgo_stub.dat` when the game runs. Without it, the stub reports 1000 chunks,
all languages, and everything installed. To change that, put `playgo_stub.dat` here:

- folder game: in the game folder, next to `eboot.bin`;
- pkg game: in the root of the pkg, and Kraken Mount extracts it to the cache. You can also put it
  straight into `/data/krakenmount/caches/<TID>/`, which is the pkg game's `/app0`;
- installed game (installed on the console): its `/app0` is the console's install and cannot be
  edited, so put `playgo_stub.dat` at the game's backport root: at each launch Kraken Mount
  redirects the backport's files (an `eboot.bin` too) into the game's `/app0`. Without one, only a
  `playgo_stub.dat` the installed game ships is read.

The file has up to 3 lines:

1. a chunk count, or a comma-separated list of chunk IDs;
2. optional: a scenario count from 0 to 5;
3. optional: languages, as a `0x` hex mask or a comma-separated list of language names or IDs.

Example:

```text
1000
5
english_us,russian,english_gb
```

The upstream README lists every language name and the fallback for each invalid value.

## Use another build

Put your own `libScePlayGo.sprx` into the game's `fakelib/` (an installed game: the backport's `fakelib/`,
since the install cannot be edited). A backport's `fakelib/` file wins over the game's file of the same name, and
with a backport `fakelib2/` the game's `fakelib/` is not used. Kraken Mount sees that the game ships one and leaves it alone, unless it is
a known older pgo_stub release (see above).

## Turn it off for one game

Open the game's details in the web UI and clear "PlayGo stub". The switch is shown when the game's
`eboot.bin` imports PlayGo, or when the stub is already off for it. Turn it off if the game stays on a
black screen with the stub; turn it back on if the game asks you to finish the download.

Kraken Mount stores the choice in `/data/krakenmount/config.toml` as a list of title IDs,
`playgo_off = ["PPSA01556"]`, and refreshes the game's `fakelib/`. For a title in the list the bundled
stub is neither added nor upgraded (log line `fakelib: PlayGo stub off (playgo_off)`); a
`libScePlayGo.sprx` that the game or backport ships stays as it is. The DLC emulator is not affected.

## Turn it off for all games

Set `add_emulators = false` in `/data/krakenmount/config.toml`, or clear the "Add the bundled DLC
(dlc_emu) and PlayGo (pgo_stub) emulators" checkbox in the web UI. This also turns off the bundled DLC
emulator (dlc_emu).

## Limits

- Only `eboot.bin` is checked. A PlayGo import that sits only in another prx module is missed.
- An encrypted `eboot.bin` never matches, so such a game gets no stub.
