#!/bin/bash
# clean.sh images: removes built images (keeps downloads, the build environment and the home disk).
# clean.sh all:    removes everything in $LAZARET_CACHE, including the home disk.
set -euo pipefail
source "$(dirname "$0")/common.sh"

vm_running && die "the VM is running; stop it first with 'make stop'."
case ${1:-} in
    images)
        step "Removing built images in $OUT_DIR"
        remove_tree "$OUT_DIR"
        ;;
    all)
        step "Removing $LAZARET_CACHE (downloads, build environment, images, home disk)"
        remove_tree "$LAZARET_CACHE"
        ;;
    *) die "usage: clean.sh images|all" ;;
esac
