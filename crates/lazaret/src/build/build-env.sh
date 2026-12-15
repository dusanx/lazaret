#!/bin/bash
# Creates the Debian build environment (rootless, from the pinned official rootfs) with the
# tools the image builds need. Packages come from the pinned Debian snapshot.
set -euo pipefail
source "$(dirname "$0")/common.sh"

[ -f "$DEBIAN_ROOTFS" ] || die "missing $DEBIAN_ROOTFS; run 'lazaret setup'."
step "Creating the Debian build environment"
remove_tree "$BUILDENV"
mkdir -p "$BUILDENV"
in_userns "tar -xzf '$DEBIAN_ROOTFS' -C '$BUILDENV' --numeric-owner"

cat > "$BUILDENV/etc/apt/sources.list.d/debian.sources" <<EOF
Types: deb
URIs: http://snapshot.debian.org/archive/debian/$SNAPSHOT
Suites: trixie trixie-updates
Components: main
Signed-By: /usr/share/keyrings/debian-archive-keyring.pgp

Types: deb
URIs: http://snapshot.debian.org/archive/debian-security/$SNAPSHOT
Suites: trixie-security
Components: main
Signed-By: /usr/share/keyrings/debian-archive-keyring.pgp
EOF
# Snapshot Release files are past their expiry date; signatures are still checked.
echo 'Acquire::Check-Valid-Until "false";' > "$BUILDENV/etc/apt/apt.conf.d/99snapshot"

chroot_buildenv "
    apt-get update -q
    DEBIAN_FRONTEND=noninteractive apt-get install -y -q --no-install-recommends \
        mmdebstrap e2fsprogs libarchive13t64 gpg cpio
    apt-get clean
"
touch "$BUILDENV/.ready"
