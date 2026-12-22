# PS4 games from a .pkg

A PS4 game usually comes as three kinds of package: the base game, an update and a few DLC. Kraken Mount
fake-installs only the base `.pkg`. The update is merged into the base on a computer first, and the DLC go
through the console's own installer.

No patch goes into the console's `/user/patch`, and Kraken Mount never mounts a PS4 package itself: the
console mounts the base `.pkg` at launch, the way it mounts an installed game. Kraken Mount only writes the
files an install leaves behind and links them to the `.pkg` where it lies.

## 1. Merge the update into the base

Use [ps5-dump-forge](https://github.com/quer3q/ps5-dump-forge/releases/latest) v0.7.1 or newer. v0.7.0 keeps
a malformed `SERVICE_ID_ADDCONT_ADD_n` from the update's `param.sfo`, and Kraken Mount refuses such a package;
v0.7.1 blanks that field. Open the
base `.pkg` in Build, add the update on the **Apply update** step and build an **FPKG**. Workbench's
**Apply patch** does the same. The result is one base `.pkg` at the update's version.

The CLI does it too:

```sh
./ps5-dump-forge convert CUSA01234-update.pkg --patch-base CUSA01234.pkg --to pkg
```

The update must be for the same title and newer than the base. A delta update can't be merged.

## 2. Put the merged .pkg in a scan root

Copy the merged `.pkg` to a scan root, for example `/data/homebrew` on the internal SSD or the root of a
USB drive. Keep only the merged package: delete the old base `.pkg` or hide it in the Library. Kraken
Mount fake-installs it on the next scan, and the game shows under the PS4 filter.

Don't install the update package on top. A fake-installed game doesn't take a patch.

## 3. Install the DLC

Copy the DLC `.pkg` files to a scan root too, next to the merged package, so the Install tab lists them.
Open the **Install** tab, pick each DLC `.pkg` and install it. The console's installer adds it to the game.

## Changing versions

For a newer update, merge it into the original base again and replace the merged `.pkg` in the scan root.
Kraken Mount removes the old fake install and places the new package on the next scan.
