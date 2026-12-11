# Early developer tooling: build the guest and run it. Run 'make' to see the targets.
# This is interim; building images and running VMs will move into the lazaret binary.

SHELL := /bin/bash

export LAZARET_CACHE ?= $(or $(XDG_CACHE_HOME),$(HOME)/.cache)/lazaret
CARGO_TARGET := $(or $(CARGO_TARGET_DIR),$(CURDIR)/target)

DOWNLOADS_READY := $(LAZARET_CACHE)/downloads/.ready
BUILDENV_READY := $(LAZARET_CACHE)/buildenv/.ready
BASE := $(LAZARET_CACHE)/out/base.ext4
INITRAMFS := $(LAZARET_CACHE)/out/initramfs.cpio
CLI := $(CARGO_TARGET)/release/lazaret
RUST_SOURCES := $(shell find crates -name '*.rs' -o -name Cargo.toml) Cargo.toml Cargo.lock rust-toolchain.toml

.DEFAULT_GOAL := help
.PHONY: help check build start attach shell stop clean distclean

help:
	@echo "Lazaret (experimental). Targets:"
	@echo
	@echo "  make check      check that this machine can build and run Lazaret"
	@echo "  make start      build what is missing, then run the VM in this terminal"
	@echo "  make attach     (another terminal) terminal in tmux session 'main'"
	@echo "  make shell      (another terminal) plain shell, like ssh"
	@echo "  make stop       power the VM off (Ctrl-C in the 'make start' terminal does the same)"
	@echo "  make build      only build"
	@echo "  make clean      remove built images (keeps downloads and the home disk)"
	@echo "  make distclean  remove everything in $(LAZARET_CACHE), including the home disk"
	@echo
	@echo "Files live in $(LAZARET_CACHE) (set LAZARET_CACHE to change)."

check:
	@scripts/check-host.sh

build:
	@scripts/check-host.sh --quiet
	@$(MAKE) --no-print-directory --silent artifacts

.PHONY: artifacts
artifacts: $(BASE) $(INITRAMFS) $(CLI)

start: build
	@scripts/start-vm.sh

attach shell stop: $(CLI)
	@scripts/vm-cmd.sh $@

$(DOWNLOADS_READY): scripts/downloads.txt scripts/fetch.sh
	@scripts/fetch.sh
	@touch $@

$(BUILDENV_READY): $(DOWNLOADS_READY) scripts/build-env.sh
	@scripts/build-env.sh
	@touch $@

$(BASE): $(BUILDENV_READY) scripts/build-base.sh
	@scripts/build-base.sh

$(INITRAMFS): $(BUILDENV_READY) scripts/build-initramfs.sh $(RUST_SOURCES)
	@scripts/build-initramfs.sh

$(CLI): $(RUST_SOURCES)
	@echo "==> Building the lazaret command"
	@cargo build --release --locked -p lazaret-cli
	@touch $@

clean:
	@scripts/clean.sh images

distclean:
	@scripts/clean.sh all
