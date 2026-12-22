#!/bin/bash
# Builds the release binary for this computer's platform, the same bytes on every machine of
# that kind (paths remapped), and prints its sha256. Linux: linked against glibc 2.28 with
# cargo-zigbuild. macOS: for macOS 13 and newer, unsigned except for the linker's ad-hoc
# signature.
set -euo pipefail
source "$(dirname "$0")/../crates/lazaret/src/build/common.sh"

ZIGBUILD_VERSION=0.24.1
ABOUT_VERSION=0.9.3
GLIBC=2.28
# The oldest macOS it runs on, as 'lazaret check' says (MIN_MACOS in check.rs).
MACOS=13.0
REPO=$(cd "$(dirname "$0")/.." && pwd)
TOOLS=$LAZARET_CACHE/tools
CARGO_TARGET=${CARGO_TARGET_DIR:-$REPO/target}
REMAP="--remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo --remap-path-prefix=$REPO=/lazaret"
# ABOUT: what the license notices cover, the binary and its init (Linux: about.toml's list).
case $(uname -s) in
Linux) TARGET=x86_64-unknown-linux-gnu NAME=lazaret-x86_64-linux ABOUT=() ;;
Darwin)
    TARGET=aarch64-apple-darwin NAME=lazaret-aarch64-macos
    ABOUT=(--target aarch64-apple-darwin --target aarch64-unknown-linux-musl)
    ;;
*) die "no release build for $(uname -s)" ;;
esac
sha256() {
    if command -v sha256sum >/dev/null; then sha256sum "$@"; else shasum -a 256 "$@"; fi
}

# Zig and cargo-zigbuild for the glibc 2.28 link, on Linux only.
linux_tools() {
    command -v xz >/dev/null ||
        die "xz not found; the release build needs it to unpack Zig (package xz-utils)"
    command -v objdump >/dev/null ||
        die "objdump not found; the release build checks the glibc versions with it (package binutils)"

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
}
[ "$NAME" != lazaret-x86_64-linux ] || linux_tools

ABOUT_DIR=$TOOLS/cargo-about-$ABOUT_VERSION
if [ ! -x "$ABOUT_DIR/bin/cargo-about" ]; then
    step "Building cargo-about $ABOUT_VERSION"
    (cd "$REPO" && cargo install --locked --quiet cargo-about --version "$ABOUT_VERSION" --features cli \
        --root "$ABOUT_DIR" --target-dir "$TOOLS/about-target")
fi

cd "$REPO"
BIN=$CARGO_TARGET/$TARGET/release/lazaret
if [ "$NAME" = lazaret-x86_64-linux ]; then
    step "Building the release binary ($TARGET, glibc $GLIBC)"
    # Zig and cargo-zigbuild keep their caches in ours, not in ~/.cache.
    PATH=$ZIG_DIR:$ZIGBUILD_DIR/bin:$PATH \
        XDG_CACHE_HOME=$TOOLS/cache ZIG_GLOBAL_CACHE_DIR=$TOOLS/cache/zig RUSTFLAGS=$REMAP \
        cargo zigbuild --release --locked -p lazaret --target "$TARGET.$GLIBC"
    NEWEST=$(objdump -T "$BIN" | grep -o 'GLIBC_[0-9.]*' | sort -uV | tail -1)
    [ "$(printf '%s\n' "$NEWEST" "GLIBC_$GLIBC" | sort -V | tail -1)" = "GLIBC_$GLIBC" ] ||
        die "$BIN needs $NEWEST, newer than glibc $GLIBC"
    NEEDS="needs $NEWEST or newer"
else
    step "Building the release binary ($TARGET, macOS $MACOS)"
    # -S: no debug stabs, whose object paths change the linker's UUID with the build folder.
    MACOSX_DEPLOYMENT_TARGET=$MACOS RUSTFLAGS="$REMAP -C link-arg=-Wl,-S" \
        cargo build --release --locked -p lazaret --target "$TARGET"
    MINOS=$(otool -l "$BIN" | awk '/minos/ {print $2; exit}')
    [ "$MINOS" = "$MACOS" ] || die "$BIN is for macOS $MINOS, not $MACOS"
    NEEDS="needs macOS $MACOS or newer"
fi
VERSION=$("$BIN" --version | cut -d' ' -f2)
# Names without the version, so GitHub's releases/latest/download/<name> links never change.
DIR=$CARGO_TARGET/release-binary/$VERSION
OUT=$DIR/$NAME
mkdir -p "$DIR"
cp "$BIN" "$OUT"
step "Writing the third-party license notices"
"$ABOUT_DIR/bin/cargo-about" generate --locked "${ABOUT[@]}" -m crates/lazaret/Cargo.toml \
    -c scripts/about.toml -o "$OUT-licenses.txt" scripts/about.hbs
# On a Mac, SHA256SUMS lists the Mac files; the release's own SHA256SUMS is made on Linux.
(cd "$DIR" && sha256 "$NAME" "$NAME-licenses.txt" >SHA256SUMS)
echo "${GREEN}Built lazaret $VERSION${RESET} ($NEEDS) in $DIR:"
cat "$DIR/SHA256SUMS"
