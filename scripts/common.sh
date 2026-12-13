# shellcheck shell=bash disable=SC2034
# Shared settings and helpers for the dev scripts. Source it, don't run it (so its variables look unused to shellcheck).
#
# Everything built or downloaded lives in $LAZARET_CACHE (default ~/.cache/lazaret),
# outside the repository: the build environment holds files owned by mapped user ids,
# which plain rm or git clean cannot remove (use 'make clean' or 'make distclean').
# The build environment is created on demand and removed after a successful build,
# unless LAZARET_KEEP_BUILDENV=1.

REPO_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
SCRIPTS_DIR=$REPO_DIR/scripts
LAZARET_CACHE=${LAZARET_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/lazaret}
DOWNLOADS=$LAZARET_CACHE/downloads
BUILDENV=$LAZARET_CACHE/buildenv
OUT_DIR=$LAZARET_CACHE/out
# What the lazaret command reads: runtime/ (hypervisor, kernel, initramfs) and bases/<sha256>.ext4.
RUNTIME_DIR=$LAZARET_CACHE/runtime
BASES_DIR=$LAZARET_CACHE/bases
CARGO_TARGET=${CARGO_TARGET_DIR:-$REPO_DIR/target}

CH=$DOWNLOADS/cloud-hypervisor-v55.0-static
KERNEL=$DOWNLOADS/ch-vmlinux-x86_64-v7.2.8-20261209
DEBIAN_ROOTFS=$DOWNLOADS/debian-trixie-amd64-rootfs-20261123.tar.gz
SNAPSHOT=20261123T000000Z
SNAPSHOT_EPOCH=$(date -u -d 2026-11-23 +%s)

BASE_IMG=$OUT_DIR/base.ext4
INITRAMFS=$OUT_DIR/initramfs.cpio
BASE_SUM=$OUT_DIR/base.sha256

if [ -t 1 ]; then
    BOLD=$'\e[1m' RED=$'\e[31m' GREEN=$'\e[32m' YELLOW=$'\e[33m' RESET=$'\e[0m'
else
    BOLD='' RED='' GREEN='' YELLOW='' RESET=''
fi

step() { echo "${BOLD}==> $*${RESET}"; }
info() { echo "    $*"; }
die() {
    echo "${RED}error:${RESET} $*" >&2
    exit 1
}

# Run a shell command as root of a rootless user namespace (full subuid range, host network).
in_userns() {
    unshare --map-root-user --map-auto --mount --pid --fork bash -euc "$1"
}

# Run a shell command inside the build environment (chroot), with $OUT_DIR at /out.
# Creates the build environment first if needed.
in_buildenv() {
    ensure_buildenv
    chroot_buildenv "$1"
}

ensure_buildenv() {
    if [ ! -f "$BUILDENV/.ready" ]; then
        "$SCRIPTS_DIR/build-env.sh"
    fi
}

# Like in_buildenv, without creating it first (used by build-env.sh itself).
chroot_buildenv() {
    mkdir -p "$OUT_DIR"
    # Inside a Lazaret machine, apt reaches the network only through the proxy.
    local proxy='' v
    for v in http_proxy https_proxy no_proxy; do
        [ -z "${!v:-}" ] || proxy+=" $(printf %q "$v=${!v}")"
    done
    in_userns "
        mount --bind '$BUILDENV' '$BUILDENV'
        mount -t proc proc '$BUILDENV/proc'
        mount --rbind /dev '$BUILDENV/dev'
        mount --rbind /sys '$BUILDENV/sys'
        mkdir -p '$BUILDENV/out'
        mount --bind '$OUT_DIR' '$BUILDENV/out'
        cp /etc/resolv.conf '$BUILDENV/etc/resolv.conf'
        env -i HOME=/root LC_ALL=C.UTF-8 PATH=/usr/sbin:/usr/bin:/sbin:/bin$proxy \
            chroot '$BUILDENV' bash -euc $(printf %q "$1")
    "
}

# Remove a directory that may hold files owned by mapped user ids.
remove_tree() {
    if [ -e "$1" ]; then
        in_userns "rm -rf '$1'"
    fi
}
