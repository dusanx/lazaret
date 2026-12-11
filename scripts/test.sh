#!/bin/bash
# Runs the checks that CI would run: formatting, lints (host and guest target), unit tests,
# and a syntax check of the scripts. VM boot tests are not included yet.
set -euo pipefail
source "$(dirname "$0")/common.sh"

cd "$REPO_DIR"
step "Formatting"
cargo fmt --all --check
step "Clippy (host)"
cargo clippy --locked --workspace --all-targets -- -D warnings
step "Clippy (guest init, musl)"
cargo clippy --locked --target x86_64-unknown-linux-musl -p lazaret-init -- -D warnings
step "Unit tests"
cargo test --locked --workspace --quiet
step "Script syntax"
for f in scripts/*.sh; do bash -n "$f"; done
for f in scripts/guest/*.sh; do sh -n "$f"; done
if command -v shellcheck >/dev/null; then
    shellcheck -x -S warning scripts/*.sh scripts/guest/*.sh
else
    info "shellcheck not installed; skipped"
fi
echo "${GREEN}All tests passed.${RESET}"
