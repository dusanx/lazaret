#!/bin/bash
# Downloads the pinned files listed in scripts/downloads.txt into $LAZARET_CACHE/downloads.
set -euo pipefail
source "$(dirname "$0")/common.sh"

mkdir -p "$DOWNLOADS"
grep -vE '^\s*(#|$)' "$SCRIPTS_DIR/downloads.txt" | while read -r name sha url; do
    file=$DOWNLOADS/$name
    if [ -f "$file" ] && echo "$sha  $file" | sha256sum -c --quiet - 2>/dev/null; then
        continue
    fi
    step "Downloading $name"
    curl -fL --retry 3 --progress-bar -o "$file.part" "$url" \
        || die "download failed: $url (check your internet connection and try again)"
    if ! echo "$sha  $file.part" | sha256sum -c --quiet - 2>/dev/null; then
        rm -f "$file.part"
        die "$name does not match its pinned sha256; refusing to use it.
       URL: $url
       This can mean a broken download or a changed upstream file. Try again; if it persists, please report it."
    fi
    mv "$file.part" "$file"
    case $name in cloud-hypervisor-*) chmod +x "$file" ;; esac
done
