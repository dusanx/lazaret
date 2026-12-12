#!/bin/bash
# Puts what the lazaret command reads into the cache: runtime/ (hypervisor, kernel, initramfs)
# and the base image under its sha256 in bases/, kept for machines made on it.
set -euo pipefail
source "$(dirname "$0")/common.sh"

link() {
    ln -f "$1" "$2" 2>/dev/null || cp -f --sparse=always "$1" "$2"
}

mkdir -p "$RUNTIME_DIR" "$BASES_DIR"
link "$CH" "$RUNTIME_DIR/cloud-hypervisor"
link "$KERNEL" "$RUNTIME_DIR/vmlinux"
link "$INITRAMFS" "$RUNTIME_DIR/initramfs.cpio"

[ -f "$BASE_SUM" ] && [ "$BASE_SUM" -nt "$BASE_IMG" ] || sha256sum "$BASE_IMG" | cut -d" " -f1 > "$BASE_SUM"
hash=$(cat "$BASE_SUM")
[ -f "$BASES_DIR/$hash.ext4" ] || link "$BASE_IMG" "$BASES_DIR/$hash.ext4"
echo "$hash" > "$BASES_DIR/current.new"
mv "$BASES_DIR/current.new" "$BASES_DIR/current"
