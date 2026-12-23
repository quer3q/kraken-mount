# PS5 payload toolchain: Rust (build-std) + ps5-payload-dev SDK. Built by ps5/build.sh.
# Runs on arm64 or x86-64 hosts: everything here cross-compiles, nothing is emulated.
# ponytail: the Rust base image is pinned by digest and the SDK by SHA-256; the 1.100.1 toolchain
# comes from rustup (the channel manifest's checksums), Docker Hub has no 1.100.1 image yet: switch
# to it when it exists. Debian's clang-19 packages float within trixie (point releases only). Pin a
# snapshot.debian.org date if that ever bites.
FROM rust:1.100.0-slim-trixie@sha256:24516ae4487ab804e3db145c93f7240e58e225587ab9b7c62ea31a218727bf67
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates clang-19 lld-19 llvm-19 make curl unzip python3 \
    && rm -rf /var/lib/apt/lists/*
ENV PS5_PAYLOAD_SDK=/opt/ps5-payload-sdk LLVM_CONFIG=/usr/bin/llvm-config-19
ENV PATH=/usr/lib/llvm-19/bin:$PATH
# Override the repo's rust-toolchain.toml (stable): build-std needs this toolchain's patched rust-src.
ENV RUSTUP_TOOLCHAIN=1.100.1 RUSTUP_AUTO_INSTALL=0
ARG SDK_URL=https://github.com/ps5-payload-dev/sdk/releases/download/v0.50/ps5-payload-sdk.zip
ARG SDK_SHA256=2993a69e52fea04a32bf1753318fc60b3f918ab635bdf946870e7d1849557bb2
RUN curl -fsSL --proto =https --retry 3 "$SDK_URL" -o /tmp/sdk.zip \
    && echo "$SDK_SHA256  /tmp/sdk.zip" | sha256sum -c - \
    && unzip -q /tmp/sdk.zip -d /opt && rm /tmp/sdk.zip \
    && test -x "$PS5_PAYLOAD_SDK/bin/prospero-clang"
# The SDK's master on top (kernel offsets up to FW 14.42, not in a release yet). The release stays for its
# prebuilt libc++/libunwind. Drop this step when a release has these commits.
ARG SDK_COMMIT=dfcd88c5b30c6afd60a8ee771e46fef23e6a6aa0
ARG SDK_SRC_SHA256=f7c0c8f221c4634355576b4e12d83bda072df0f0614e77147828bc43c6cb1955
RUN curl -fsSL --proto =https --retry 3 "https://github.com/ps5-payload-dev/sdk/archive/$SDK_COMMIT.tar.gz" -o /tmp/sdk.tar.gz \
    && echo "$SDK_SRC_SHA256  /tmp/sdk.tar.gz" | sha256sum -c - \
    && mkdir /tmp/sdk && tar xzf /tmp/sdk.tar.gz -C /tmp/sdk --strip-components=1 \
    && make -C /tmp/sdk install DESTDIR="$PS5_PAYLOAD_SDK" && rm -rf /tmp/sdk /tmp/sdk.tar.gz
# SQLite 3.46.1 for ps5/appdb.c: app.db's snd0info. Kept on purpose: with 3.54.1 the snd0info update
# at game launch failed with "database is locked (5)" (2026-11-29, The Quarry), where 3.46.1 sets it.
ARG SQLITE_URL=https://www.sqlite.org/2024/sqlite-amalgamation-3460100.zip
ARG SQLITE_SHA256=77823cb110929c2bcb0f5d48e4833b5c59a8a6e40cdea3936b99e199dbbe5784
RUN curl -fsSL --proto =https --retry 3 "$SQLITE_URL" -o /tmp/sqlite.zip \
    && echo "$SQLITE_SHA256  /tmp/sqlite.zip" | sha256sum -c - \
    && unzip -q /tmp/sqlite.zip -d /tmp && mv /tmp/sqlite-amalgamation-3460100 /opt/sqlite \
    && rm /tmp/sqlite.zip && test -f /opt/sqlite/sqlite3.c && test -f /opt/sqlite/sqlite3.h
# The image ships 1.100.0: rustup installs the patch release (build-std: no prebuilt std target needed).
RUN rustup toolchain install 1.100.1 --profile minimal --component rust-src
COPY prepare-rust-std.py /tmp/
RUN python3 /tmp/prepare-rust-std.py && rm /tmp/prepare-rust-std.py
# NTFS-3G's libntfs-3g (static, library only) for ps5/ntfs3g.c, with ps5-web-file-manager's library patch
# (vendor/ntfs-3g, passed by build.sh as the ntfs3g build context). Installed under /opt/ntfs-3g.
ARG NTFS3G_URL=https://github.com/tuxera/ntfs-3g/archive/76c5f3de5103c50889c7ad1709bb423139489eba.tar.gz
ARG NTFS3G_SHA256=907f92a808a912130a584643c4eef2cded142243bb5aed31b5409f09e849df68
COPY --from=ntfs3g ntfs-3g-library.patch /tmp/
RUN apt-get update && apt-get install -y --no-install-recommends autoconf automake libtool pkg-config patch \
    && rm -rf /var/lib/apt/lists/* \
    && curl -fsSL --proto =https --retry 3 "$NTFS3G_URL" -o /tmp/ntfs-3g.tar.gz \
    && echo "$NTFS3G_SHA256  /tmp/ntfs-3g.tar.gz" | sha256sum -c - \
    && mkdir /tmp/ntfs-3g && tar xzf /tmp/ntfs-3g.tar.gz -C /tmp/ntfs-3g --strip-components=1 \
    && cd /tmp/ntfs-3g && patch -p1 < /tmp/ntfs-3g-library.patch && autoreconf -fi \
    && ./configure --disable-shared --enable-static --disable-ntfs-3g --disable-ntfsprogs --disable-plugins \
       --disable-crypto --disable-ldconfig --host=x86_64-unknown-freebsd \
       CC="$PS5_PAYLOAD_SDK/bin/prospero-clang" AR="$PS5_PAYLOAD_SDK/bin/prospero-ar" \
       RANLIB="$PS5_PAYLOAD_SDK/bin/prospero-ranlib" STRIP="$PS5_PAYLOAD_SDK/bin/prospero-strip" \
       CFLAGS='-Os -ffunction-sections -fdata-sections' \
    && make -C libntfs-3g -j"$(nproc)" \
    && mkdir -p /opt/ntfs-3g/lib /opt/ntfs-3g/include \
    && cp libntfs-3g/.libs/libntfs-3g.a /opt/ntfs-3g/lib/ && cp -R include/ntfs-3g /opt/ntfs-3g/include/ \
    && cd / && rm -rf /tmp/ntfs-3g /tmp/ntfs-3g.tar.gz /tmp/ntfs-3g-library.patch
WORKDIR /work
