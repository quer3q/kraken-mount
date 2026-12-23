# Translations

Each language has two files here:

- `ui/<language>.json`: the web page (11 languages).
- `toasts/<language>.json`: the console's notifications (27 languages).

`en.json` is the original in both folders. The other files use its keys.

## Change a translation

Edit the text on the right of the colon and leave the key on the left alone. You don't need the PS5 toolchain. To
check your work:

```
python3 locales/build.py              # finds typos in keys and {names}, and lists what is missing
python3 locales/build.py review de    # prints each English text with the German one under it
```

- Keep every `{name}` as it is. The page puts a value there. You can move it to another place in the sentence.
- These stay in English: Kraken Mount, ShadowMount+, ampr-emu-ng, Dump Forge, PlayGo, FPKG, PKG, LZ4, ZSTD, DLC, kstuff,
  L2/R2, file names and paths.
- Buttons, tabs and badges have little room, so keep them about as long as the English text.
- A text that is missing from a file shows in English. Leave it out rather than guess.

Many UI keys start with the screen they belong to: `sc` scan status, `st` game status, `sr` scan rules, `fl` Files, `net` and `pair`
network storage, `hd` Hidden, `bp` Backports, `i`, `it` and `ph` Install, `un` uninstall dialog, `upd` update banner, `fan` Fan.

## Add a language

For the web page, copy `ui/en.json` to `ui/<language>.json` and translate it. Then add the language to `LANGS` in
`src/ui.html` (its own name, and `rtl: true` if it is written right to left) and to `UI_LANGS` in `src/config.rs`.
The check fails if one of the three is missing.

The notifications already cover every console language except those that share a file, such as British and American English.
`from_console` in `src/i18n.rs` picks the file.
