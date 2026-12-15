#!/bin/bash
# Runs the checks that CI would run: formatting, lints (host and guest target), unit tests,
# and a syntax check of the scripts. VM boot tests are not included yet.
set -euo pipefail
source "$(dirname "$0")/../crates/lazaret-cli/src/build/common.sh"

cd "$(dirname "$0")/.."
step "Formatting"
cargo fmt --all --check
step "Clippy (host)"
cargo clippy --locked --workspace --all-targets -- -D warnings
step "Clippy (guest init, musl)"
cargo clippy --locked --target x86_64-unknown-linux-musl -p lazaret-init -- -D warnings
step "Unit tests"
cargo test --locked --workspace --quiet
step "Script syntax"
B=crates/lazaret-cli/src/build
for f in scripts/*.sh $B/*.sh; do bash -n "$f"; done
for f in $B/guest/*.sh; do sh -n "$f"; done
if command -v shellcheck >/dev/null; then
    shellcheck -x -S warning scripts/*.sh $B/*.sh $B/guest/*.sh
else
    info "shellcheck not installed; skipped"
fi
echo "${GREEN}All tests passed.${RESET}"
