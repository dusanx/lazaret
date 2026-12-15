#!/bin/bash
# Builds the guest's read-only base: a minimal Debian (mmdebstrap) as an ext4 image.
# The same inputs give byte-identical output.
set -euo pipefail
source "$(dirname "$0")/common.sh"

PACKAGES=tmux,less,procps,ca-certificates,mount,sudo,passwd,curl,locales
IMAGE_SIZE=1G
FS_UUID=6c617a61-7265-7400-0000-000000000001

ensure_buildenv
cp "$SCRIPTS_DIR/guest/customize-base.sh" "$OUT_DIR/customize-base.sh"
step "Building the Debian base image (downloads packages; takes a minute or two)"
in_buildenv "
    set -o pipefail
    export SOURCE_DATE_EPOCH=$SNAPSHOT_EPOCH
    rm -f /out/base.tar /out/base.ext4.new
    mmdebstrap --quiet --mode=root --variant=apt --include=$PACKAGES \
        --aptopt='Acquire::Check-Valid-Until \"false\"' \
        --customize-hook='sh /out/customize-base.sh \"\$1\"' \
        trixie /out/base.tar \
        'deb http://snapshot.debian.org/archive/debian/$SNAPSHOT trixie main' \
        'deb http://snapshot.debian.org/archive/debian/$SNAPSHOT trixie-updates main' \
        'deb http://snapshot.debian.org/archive/debian-security/$SNAPSHOT trixie-security main' \
        2>&1 | { grep -vE '/sys: permission denied|dmesg\\(1\\) may have more' || true; }

    E2FSPROGS_FAKE_TIME=$SNAPSHOT_EPOCH mke2fs -q -t ext4 \
        -L lazaret-base -U $FS_UUID -E hash_seed=$FS_UUID,root_owner=0:0 \
        -d /out/base.tar /out/base.ext4.new $IMAGE_SIZE
    rm /out/base.tar /out/customize-base.sh
    mv /out/base.ext4.new /out/base.ext4
"
sha256sum "$BASE_IMG" | cut -d' ' -f1 > "$BASE_SUM"
info "base image sha256 $(cat "$BASE_SUM")"
