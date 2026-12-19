#!/usr/bin/env bash
# Builds target/ps5/kraken-mount.elf, the PS5 payload, in Docker (toolchain from ps5-dump-forge).
set -euo pipefail
cd "$(dirname "$0")/.."

if [[ "${1:-}" != --inside ]]; then
  # The NTFS-3G patch lives in vendor/ntfs-3g: a named build context, the image's own context stays ps5/.
  docker build --build-context ntfs3g=vendor/ntfs-3g -t kraken-mount-ps5 ps5
  exec docker run --rm --user "$(id -u):$(id -g)" -e HOME=/tmp \
    -e CARGO_HOME=/work/target/ps5/cargo -v "$PWD:/work" kraken-mount-ps5 ps5/build.sh --inside
fi

# The bundled ampr-emu-ng must be the released file (SHA256SUMS copied from its GitHub release).
(cd vendor/ampr-emu-ng && sha256sum -c --ignore-missing --strict SHA256SUMS)
# The bundled dlc_emu and pgo_stub (src/cache.rs EMUS) too.
(cd vendor/dlc_emu && sha256sum -c --strict SHA256SUMS)
(cd vendor/pgo_stub && sha256sum -c --strict SHA256SUMS)
# The vendored raw-disk and partition code (PS5-NTFS-BROWSER, VERSION) is byte for byte, and so is the
# NTFS-3G patch the image was built with (VERSION).
(cd vendor/ntfs-browser && sha256sum -c --strict SHA256SUMS)
(cd vendor/ntfs-3g && sha256sum -c --strict SHA256SUMS)

out=target/ps5
cc="$PS5_PAYLOAD_SDK/bin/prospero-clang"
mkdir -p "$out/shim"
for src in ps5/shim/freebsd11.c ps5/shim/syscalls.S ps5/entry.c ps5/compat.c ps5/usb.c ps5/installer.c; do
  name=$(basename "${src%.*}")
  "$cc" -O2 -Wall -Wextra -Werror -c "$src" -o "$out/shim/$name.o"
done
"$cc" -O2 -Wall -Wextra -Werror -I/opt/sqlite -c ps5/appdb.c -o "$out/shim/appdb.o"
# The NTFS shim over libntfs-3g (Dockerfile, /opt/ntfs-3g); its headers are third-party: -isystem.
"$cc" -O2 -Wall -Wextra -Werror -isystem /opt/ntfs-3g/include -Ivendor/ntfs-browser -c ps5/ntfs3g.c -o "$out/shim/ntfs3g.o"
# bdev and part are third-party code: no -Werror (ntfsb_ prefix keeps the objects apart).
rm -f "$out"/shim/ntfsb_*.o
for name in bdev part; do
  "$cc" -O2 -Ivendor/ntfs-browser -c "vendor/ntfs-browser/$name.c" -o "$out/shim/ntfsb_$name.o"
done
# The SQLite amalgamation (Dockerfile) is third-party code: no -Werror.
"$cc" -Os -DSQLITE_THREADSAFE=1 -DSQLITE_OMIT_LOAD_EXTENSION -DSQLITE_DEFAULT_MEMSTATUS=0 \
  -c /opt/sqlite/sqlite3.c -o "$out/shim/sqlite3.o"

export RUSTC_BOOTSTRAP=1
# The PS5 kernel fills FreeBSD 11 structs (stat 120 bytes, dirent 264, old statfs); libc and the
# std built here default to FreeBSD 12's. libc >= 0.2.187 reads this cfg; rustflags reach std
# too under -Z build-std.
export CARGO_TARGET_X86_64_PS5_FREEBSD_RUSTFLAGS='--cfg libc_unstable_freebsd_version="11"'
export CARGO_TARGET_DIR="$out"
export CARGO_TARGET_X86_64_PS5_FREEBSD_LINKER=/work/ps5/linker.sh
export CC_x86_64_ps5_freebsd="$cc" AR_x86_64_ps5_freebsd="$PS5_PAYLOAD_SDK/bin/prospero-ar"
# cc-rs (blake3's SIMD assembly, through ps5-dump-forge's readers) passes
# --target=x86_64-unknown-freebsd-ps5, which clang refuses; a later --target wins, so put the SDK's
# own target back (as ps5-dump-forge's build.sh does).
export CFLAGS_x86_64_ps5_freebsd='--target=x86_64-sie-ps5 -mno-red-zone -femulated-tls'
# Cargo doesn't see the C objects or linker.sh: drop the linked output so a shim change relinks.
build() {
  rm -f "$out"/x86_64-ps5-freebsd/release/deps/kraken_mount-*
  cargo build --release --locked \
    --target ps5/x86_64-ps5-freebsd.json -Z json-target-spec \
    -Z build-std=std,panic_abort -Z build-std-features=panic-unwind "$@"
}
# The page both stages embed (feature ui-gz): version filled in, gzipped; -n keeps the build reproducible.
version=$(tr -d '\r' < Cargo.toml | sed -n 's/^version = "\(.*\)"$/\1/p' | head -n1)
[[ -n "$version" ]]
sed "s/__VERSION__/$version/g" src/ui.html | gzip -9n > "$out/ui.html.gz"
export KRAKEN_UI_GZ="/work/$out/ui.html.gz"
# Stage 1 is the copy the tile starts (/data/krakenmount/kraken-mount.elf) and the one that keeps
# running; stage 2, the ELF you push, embeds it and the assets (vendor/, icon0.png), saves them and
# hands over to it (as Dump Forge's self copy).
build --features ui-gz
cp "$out/x86_64-ps5-freebsd/release/kraken-mount" "$out/kraken-mount-stage1.elf"
KRAKEN_SELF_ELF="/work/$out/kraken-mount-stage1.elf" build --features self-copy,ui-gz
cp "$out/x86_64-ps5-freebsd/release/kraken-mount" "$out/kraken-mount.elf"
llvm-readelf -h -d "$out/kraken-mount.elf" > "$out/kraken-mount.elf.txt"
ls -l "$out/kraken-mount-stage1.elf" "$out/kraken-mount.elf"
