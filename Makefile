# Developer tooling: checks the host, builds the guest images and the lazaret command,
# runs the tests. Machines are run with the lazaret command. Run 'make' to see the targets.

SHELL := /bin/bash

export LAZARET_CACHE ?= $(or $(XDG_CACHE_HOME),$(HOME)/.cache)/lazaret
CARGO_TARGET := $(or $(CARGO_TARGET_DIR),$(CURDIR)/target)

DOWNLOADS_READY := $(LAZARET_CACHE)/downloads/.ready
BASE := $(LAZARET_CACHE)/out/base.ext4
INITRAMFS := $(LAZARET_CACHE)/out/initramfs.cpio
CLI := $(CARGO_TARGET)/release/lazaret
RUST_SOURCES := $(shell find crates -name '*.rs' -o -name Cargo.toml) Cargo.toml Cargo.lock rust-toolchain.toml
# The build environment is created on demand by the scripts, so it is not a make target:
# removing it after a build must not make the images look out of date.
BUILDENV_INPUTS := scripts/build-env.sh scripts/common.sh $(DOWNLOADS_READY)

.DEFAULT_GOAL := help
.PHONY: help check build test clean distclean artifacts

help:
	@echo "Lazaret (experimental). Targets:"
	@echo
	@echo "  make check      check that this machine can build and run Lazaret"
	@echo "  make build      build the guest images and the lazaret command"
	@echo "  make test       formatting, lints, unit tests, script checks"
	@echo "  make clean      remove built images (keeps downloads, bases and machines)"
	@echo "  make distclean  remove everything in $(LAZARET_CACHE) (machines are kept)"
	@echo
	@echo "Then run machines with $(CLI) (see its --help)."
	@echo "Build files live in $(LAZARET_CACHE) (set LAZARET_CACHE to change)."
	@echo "The build environment is removed after each build; LAZARET_KEEP_BUILDENV=1 keeps it."

check:
	@scripts/check-host.sh

build:
	@scripts/check-host.sh --quiet
	@$(MAKE) --no-print-directory --silent artifacts
	@scripts/install-runtime.sh
	@if [ "$${LAZARET_KEEP_BUILDENV:-}" != 1 ]; then scripts/clean.sh buildenv; fi
	@echo "Built. The lazaret command: $(CLI)"

artifacts: $(BASE) $(INITRAMFS) $(CLI)

test:
	@scripts/test.sh

$(DOWNLOADS_READY): scripts/downloads.txt scripts/fetch.sh
	@scripts/fetch.sh
	@touch $@

$(BASE): $(BUILDENV_INPUTS) scripts/build-base.sh scripts/guest/customize-base.sh
	@scripts/build-base.sh

$(INITRAMFS): $(BUILDENV_INPUTS) scripts/build-initramfs.sh $(RUST_SOURCES)
	@scripts/build-initramfs.sh

$(CLI): $(RUST_SOURCES)
	@echo "==> Building the lazaret command"
	@cargo build --release --locked -p lazaret-cli
	@touch $@

clean:
	@scripts/clean.sh images

distclean:
	@scripts/clean.sh all
