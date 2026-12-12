#!/bin/bash
# clean.sh buildenv: removes the build environment (recreated when needed).
# clean.sh images:   removes built images and runtime files (keeps downloads and bases).
# clean.sh all:      removes everything in $LAZARET_CACHE. Machines are kept.
set -euo pipefail
source "$(dirname "$0")/common.sh"

case ${1:-} in
    buildenv)
        remove_tree "$BUILDENV"
        ;;
    images)
        step "Removing built images and runtime files"
        remove_tree "$OUT_DIR"
        remove_tree "$RUNTIME_DIR"
        ;;
    all)
        step "Removing $LAZARET_CACHE (downloads, images, bases)"
        remove_tree "$LAZARET_CACHE"
        info "Machines are kept ('lazaret list'), with their own base; run 'make build' to start them."
        ;;
    *) die "usage: clean.sh buildenv|images|all" ;;
esac
