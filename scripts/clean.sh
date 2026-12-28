#!/bin/bash
# clean.sh buildenv: removes the build environment (recreated when needed).
# clean.sh built:    removes everything built, Cargo's output too (keeps downloads and bases).
# clean.sh all:      the same, and everything in $LAZARET_CACHE. Machines are kept.
set -euo pipefail
cd "$(dirname "$0")/.."
source crates/lazaret/src/build/common.sh

remove_built() {
    step "Removing Cargo's output in ${CARGO_TARGET_DIR:-$PWD/target}"
    cargo clean
    step "Removing built images"
    remove_tree "$OUT_DIR"
    remove_tree "$BUILDENV"
}

case ${1:-} in
    buildenv)
        remove_tree "$BUILDENV"
        ;;
    built)
        remove_built
        info "'make build' builds the lazaret command again."
        ;;
    all)
        remove_built
        step "Removing $LAZARET_CACHE (downloads, images, bases)"
        remove_tree "$LAZARET_CACHE"
        info "Machines are kept ('lazaret list'), with their own base; lazaret gets the rest again when needed."
        ;;
    *) die "usage: clean.sh buildenv|built|all" ;;
esac
