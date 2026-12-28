# Developer tooling: builds the lazaret command (which gets or builds everything else itself)
# and runs the tests. Machines are run with the lazaret command. Run 'make' to see the targets.

SHELL := /bin/bash

export LAZARET_CACHE ?= $(or $(XDG_CACHE_HOME),$(HOME)/.cache)/lazaret
CARGO_TARGET := $(or $(CARGO_TARGET_DIR),$(CURDIR)/target)

CLI := $(CARGO_TARGET)/release/lazaret
# Every file in crates/: the command embeds scripts, the dialog and the pinned lists too.
RUST_SOURCES := $(shell find crates -type f) Cargo.toml Cargo.lock rust-toolchain.toml

# The pinned toolchain and the musl target come through rustup.
RUST_CHECK := command -v rustup >/dev/null || { echo "rustup not found. The build needs the pinned Rust version and the musl target for the guest, which distribution Rust packages usually can't provide. Install rustup: https://rustup.rs (then open a new terminal)"; exit 1; }

.DEFAULT_GOAL := help
.PHONY: help check build base test release-binary clean distclean

help:
	@echo "Lazaret. Targets:"
	@echo
	@echo "  make check      build the lazaret command, then check this machine (lazaret check)"
	@echo "  make build      build the lazaret command, then get the pinned base (lazaret setup)"
	@echo "  make base       build the base from the scripts here, even if it differs from the pin"
	@echo "                 (TWICE=1: build it twice, check the sha256 matches)"
	@echo "  make test       formatting, lints, unit tests, script checks"
	@echo "  make release-binary  the release build (glibc 2.28, same bytes everywhere), its sha256"
	@echo "  make clean      remove everything built, with all of $(CARGO_TARGET)"
	@echo "                 (keeps downloads, bases and machines)"
	@echo "  make distclean  the same, and everything in $(LAZARET_CACHE) (machines are kept)"
	@echo
	@echo "Then run machines with $(CLI) (see its --help)."
	@echo "Build files live in $(LAZARET_CACHE) (set LAZARET_CACHE to change)."
	@echo "The build environment is removed after each build; LAZARET_KEEP_BUILDENV=1 keeps it."

check:
	@$(RUST_CHECK)
	@$(MAKE) --no-print-directory --silent $(CLI)
	@$(CLI) check

build:
	@$(RUST_CHECK)
	@$(MAKE) --no-print-directory --silent $(CLI)
	@$(CLI) check --quiet
	@$(CLI) setup
	@echo "Built. The lazaret command: $(CLI)"

# After changing the base scripts: put the sha256 it prints in build/base-ARCH.sha256.
# TWICE=1 builds it twice and compares. On macOS it builds in a Lazaret machine.
base:
	@$(RUST_CHECK)
	@$(MAKE) --no-print-directory --silent $(CLI)
	@scripts/base.sh $(CLI) $(if $(TWICE),2,1)

test:
	@scripts/test.sh

release-binary:
	@$(RUST_CHECK)
	@scripts/release-binary.sh

$(CLI): $(RUST_SOURCES)
	@echo "==> Building the lazaret command"
	@cargo build --release --locked -p lazaret
	@touch $@

clean:
	@$(RUST_CHECK)
	@scripts/clean.sh built

distclean:
	@$(RUST_CHECK)
	@scripts/clean.sh all
