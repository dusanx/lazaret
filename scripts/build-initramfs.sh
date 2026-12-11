#!/bin/bash
# Builds the guest init (static musl binary) and packs it as the whole initramfs.
set -euo pipefail
source "$(dirname "$0")/common.sh"

TARGET=x86_64-unknown-linux-musl

step "Building lazaret-init"
(cd "$REPO_DIR" && cargo build --release --locked --target $TARGET -p lazaret-init)

mkdir -p "$OUT_DIR"
cp "$CARGO_TARGET/$TARGET/release/lazaret-init" "$OUT_DIR/lazaret-init"
in_buildenv "
    R=/out/initramfs-root
    rm -rf \$R
    mkdir -p \$R
    install -m 0755 /out/lazaret-init \$R/init
    cd \$R
    find . -print0 | LC_ALL=C sort -z | xargs -0 touch -h -d @$SNAPSHOT_EPOCH
    find . -print0 | LC_ALL=C sort -z | cpio --null --create --format=newc --owner=0:0 --reproducible --quiet \
        > /out/initramfs.cpio.new
    mv /out/initramfs.cpio.new /out/initramfs.cpio
    rm -rf \$R /out/lazaret-init
"
