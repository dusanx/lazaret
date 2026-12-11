#!/bin/bash
# Creates empty, formatted templates for the scratch and home disks, so starting the VM only
# copies a file and never needs the build environment.
set -euo pipefail
source "$(dirname "$0")/common.sh"

DISK_SIZE=4G

ensure_buildenv
step "Creating empty disk templates"
in_buildenv "
    for disk in scratch home; do
        rm -f /out/\$disk-template.ext4.new
        truncate -s $DISK_SIZE /out/\$disk-template.ext4.new
        mke2fs -q -t ext4 -L lazaret-\$disk -E root_owner=0:0 /out/\$disk-template.ext4.new
        mv /out/\$disk-template.ext4.new /out/\$disk-template.ext4
    done
"
# A sparse copy stores the zeroed journal as holes: about 3 MB instead of 68 MB each.
for template in "$SCRATCH_TEMPLATE" "$HOME_TEMPLATE"; do
    cp --sparse=always "$template" "$template.sparse"
    mv "$template.sparse" "$template"
done
