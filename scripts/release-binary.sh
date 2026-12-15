#!/bin/bash
# Builds the release binary: linked against glibc 2.28 with cargo-zigbuild, and the same bytes
# on every machine (paths remapped). Prints its sha256.
set -euo pipefail
source "$(dirname "$0")/../crates/lazaret/src/build/common.sh"

ZIGBUILD_VERSION=0.24.1
ABOUT_VERSION=0.9.3
TARGET=x86_64-unknown-linux-gnu
GLIBC=2.28
REPO=$(cd "$(dirname "$0")/.." && pwd)
TOOLS=$LAZARET_CACHE/tools
CARGO_TARGET=${CARGO_TARGET_DIR:-$REPO/target}
command -v xz >/dev/null || die "xz not found; the release build needs it to unpack Zig (package xz-utils)"
command -v objdump >/dev/null || die "objdump not found; the release build checks the glibc versions with it (package binutils)"

read -r ZIG_FILE ZIG_SHA ZIG_URL < <(grep '^zig-' "$REPO/scripts/release-tools.txt")
ZIG_DIR=$TOOLS/${ZIG_FILE%.tar.xz}
if [ ! -x "$ZIG_DIR/zig" ]; then
    mkdir -p "$DOWNLOADS" "$TOOLS"
    if ! echo "$ZIG_SHA  $DOWNLOADS/$ZIG_FILE" | sha256sum -c --status 2>/dev/null; then
        step "Downloading $ZIG_FILE"
        curl -fL --retry 3 --progress-bar --proto =https --proto-redir =https \
            -o "$DOWNLOADS/$ZIG_FILE.part" "$ZIG_URL"
        echo "$ZIG_SHA  $DOWNLOADS/$ZIG_FILE.part" | sha256sum -c --status ||
            die "$ZIG_FILE does not match its pinned sha256"
        mv "$DOWNLOADS/$ZIG_FILE.part" "$DOWNLOADS/$ZIG_FILE"
    fi
    rm -rf "$ZIG_DIR.part"
    mkdir -p "$ZIG_DIR.part"
    tar -xJf "$DOWNLOADS/$ZIG_FILE" -C "$ZIG_DIR.part" --strip-components 1
    mv "$ZIG_DIR.part" "$ZIG_DIR"
fi

ZIGBUILD_DIR=$TOOLS/cargo-zigbuild-$ZIGBUILD_VERSION
if [ ! -x "$ZIGBUILD_DIR/bin/cargo-zigbuild" ]; then
    step "Building cargo-zigbuild $ZIGBUILD_VERSION"
    (cd "$REPO" && cargo install --locked --quiet cargo-zigbuild --version "$ZIGBUILD_VERSION" \
        --root "$ZIGBUILD_DIR" --target-dir "$TOOLS/zigbuild-target")
fi

ABOUT_DIR=$TOOLS/cargo-about-$ABOUT_VERSION
if [ ! -x "$ABOUT_DIR/bin/cargo-about" ]; then
    step "Building cargo-about $ABOUT_VERSION"
    (cd "$REPO" && cargo install --locked --quiet cargo-about --version "$ABOUT_VERSION" --features cli \
        --root "$ABOUT_DIR" --target-dir "$TOOLS/about-target")
fi

step "Building the release binary ($TARGET, glibc $GLIBC)"
cd "$REPO"
# Zig and cargo-zigbuild keep their caches in ours, not in ~/.cache.
PATH=$ZIG_DIR:$ZIGBUILD_DIR/bin:$PATH \
    XDG_CACHE_HOME=$TOOLS/cache ZIG_GLOBAL_CACHE_DIR=$TOOLS/cache/zig \
    RUSTFLAGS="--remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo --remap-path-prefix=$REPO=/lazaret" \
    cargo zigbuild --release --locked -p lazaret --target "$TARGET.$GLIBC"

BIN=$CARGO_TARGET/$TARGET/release/lazaret
NEWEST=$(objdump -T "$BIN" | grep -o 'GLIBC_[0-9.]*' | sort -uV | tail -1)
[ "$(printf '%s\n' "$NEWEST" "GLIBC_$GLIBC" | sort -V | tail -1)" = "GLIBC_$GLIBC" ] ||
    die "$BIN needs $NEWEST, newer than glibc $GLIBC"
VERSION=$("$BIN" --version | cut -d' ' -f2)
# Names without the version, so GitHub's releases/latest/download/<name> links never change.
DIR=$CARGO_TARGET/release-binary/$VERSION
OUT=$DIR/lazaret-x86_64-linux
mkdir -p "$DIR"
cp "$BIN" "$OUT"
step "Writing the third-party license notices"
"$ABOUT_DIR/bin/cargo-about" generate --locked -m crates/lazaret/Cargo.toml \
    -c scripts/about.toml -o "$OUT-licenses.txt" scripts/about.hbs
(cd "$DIR" && sha256sum lazaret-x86_64-linux lazaret-x86_64-linux-licenses.txt >SHA256SUMS)
echo "${GREEN}Built lazaret $VERSION${RESET} (needs $NEWEST or newer) in $DIR:"
cat "$DIR/SHA256SUMS"
