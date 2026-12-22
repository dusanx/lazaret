#!/bin/bash
# make base: builds the base from the scripts here and makes it current, RUNS times (2 checks
# that the builds match). On macOS the build runs in a throwaway Lazaret machine, since the
# scripts need Linux.
set -euo pipefail
cd "$(dirname "$0")/.."
source crates/lazaret/src/build/common.sh

L=$1 RUNS=${2:-1}
PIN=crates/lazaret/src/build/base-$ARCH.sha256
NAME=lazaret-base-build
MACHINE=${XDG_DATA_HOME:-$HOME/.local/share}/lazaret/machines/$NAME
WORK=''

sha256() { if command -v sha256sum >/dev/null; then sha256sum "$1"; else shasum -a 256 "$1"; fi | cut -d' ' -f1; }

# The pinned Debian rootfs, checked against downloads.txt. Docker Hub wants a token for it.
fetch_rootfs() {
    local sum url token
    read -r _ sum url < <(grep "^$(basename "$DEBIAN_ROOTFS") " crates/lazaret/src/downloads.txt)
    [ -f "$DEBIAN_ROOTFS" ] && [ "$(sha256 "$DEBIAN_ROOTFS")" = "$sum" ] && return
    step "Downloading $(basename "$DEBIAN_ROOTFS")"
    token=$(curl -fsS "https://auth.docker.io/token?service=registry.docker.io&scope=repository:library/debian:pull" |
        sed -n 's/.*"token" *: *"\([^"]*\)".*/\1/p')
    mkdir -p "$DOWNLOADS"
    curl -fL --progress-bar -H "Authorization: Bearer $token" -o "$DEBIAN_ROOTFS.part" "$url"
    [ "$(sha256 "$DEBIAN_ROOTFS.part")" = "$sum" ] || die "$url: wrong sha256"
    mv "$DEBIAN_ROOTFS.part" "$DEBIAN_ROOTFS"
}

cleanup() {
    "$L" stop "$NAME" >/dev/null 2>&1 || true
    rm -rf "$MACHINE"
    [ -z "$WORK" ] || rm -rf "$WORK"
}

# One build in a fresh machine; files the image in the cache and makes it current.
build_in_machine() {
    [ ! -e "$MACHINE" ] || die "$MACHINE exists, left from an earlier run? Remove it first."
    trap cleanup EXIT
    # Outside Lazaret's own folders, which maps may not use.
    WORK=$(mktemp -d -t lazaret-base)
    mkdir -p "$WORK/map/downloads"
    cp -R crates/lazaret/src/build "$WORK/map/scripts"
    cp "$DEBIAN_ROOTFS" "$WORK/map/downloads/"
    cat >"$WORK/map/run.sh" <<'EOF'
#!/bin/bash
set -euo pipefail
exec >~/build/log.txt 2>&1
trap 'echo $? >~/build/exit' EXIT
export LAZARET_CACHE=$HOME/cache
sudo DEBIAN_FRONTEND=noninteractive apt-get update -q
sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -q --no-install-recommends uidmap
sudo usermod --add-subuids 100000-165535 --add-subgids 100000-165535 user
mkdir -p "$LAZARET_CACHE/downloads"
cp ~/build/downloads/* "$LAZARET_CACHE/downloads/"
bash ~/build/scripts/build-base.sh
tar -C "$LAZARET_CACHE/out" -cSzf ~/build/base.tar.gz base.ext4
EOF
    "$L" init "$NAME" --memory-gb 2 --swap-gb 0 >/dev/null
    # Only Debian's servers: uidmap for the build machine, the snapshot for the base.
    printf '%s\n' 'default = "deny"' '[hosts]' '"deb.debian.org" = "allow"' \
        '"security.debian.org" = "allow"' '"snapshot.debian.org" = "allow"' \
        >"$MACHINE/firewall.toml"

    step "Building the base in the Lazaret machine $NAME"
    "$L" start "$NAME" --map "$WORK/map:build" >"$WORK/start.log" 2>&1 &
    local start=$! i
    for i in $(seq 120); do
        grep -q 'is running' "$WORK/start.log" && break
        kill -0 $start 2>/dev/null || { cat "$WORK/start.log"; die "the machine did not start"; }
        sleep 0.5
    done
    printf 'tmux new-session -d "bash ~/build/run.sh"; exit\n' |
        script -q /dev/null "$L" shell "$NAME" >/dev/null
    # Sync replaces the log as it grows: show what is new each time.
    local log=$WORK/map/log.txt shown=0
    show() {
        local size
        size=$(($(wc -c <"$log" 2>/dev/null || echo 0)))
        [ "$size" -le $shown ] || tail -c +$((shown + 1)) "$log" | head -c $((size - shown))
        shown=$size
    }
    while [ ! -f "$WORK/map/exit" ]; do
        kill -0 $start 2>/dev/null || { cat "$WORK/start.log"; die "the machine stopped"; }
        show
        sleep 1
    done
    # Stopping waits for the guest's last folder changes, the image among them.
    "$L" stop "$NAME" >/dev/null
    wait $start || true
    show
    [ "$(cat "$WORK/map/exit")" = 0 ] || die "the build failed (log above)"

    tar -xzf "$WORK/map/base.tar.gz" -C "$WORK"
    local hash
    hash=$(sha256 "$WORK/base.ext4")
    if [ ! -f "$BASES_DIR/$hash.ext4" ]; then
        chmod 444 "$WORK/base.ext4"
        mv "$WORK/base.ext4" "$BASES_DIR/$hash.ext4"
    fi
    echo "$hash" >"$BASES_DIR/current.new"
    mv "$BASES_DIR/current.new" "$BASES_DIR/current"
    cleanup
    trap - EXIT
}

if [ "$(uname -s)" = Darwin ]; then
    fetch_rootfs
fi
hash=''
for i in $(seq "$RUNS"); do
    if [ "$(uname -s)" = Darwin ]; then
        build_in_machine
    else
        LAZARET_UNPINNED_BASE=1 "$L" setup --build
    fi
    built=$(cat "$BASES_DIR/current")
    [ -z "$hash" ] || [ "$built" = "$hash" ] || die "build $i gave $built, build 1 gave $hash"
    hash=$built
done

echo
info "base $hash"
info "in $BASES_DIR/$hash.ext4"
[ "$RUNS" = 1 ] || info "$RUNS builds, same sha256"
if [ "$hash" = "$(cat "$PIN")" ]; then
    info "it matches the pin. For a release: $L setup --pack <folder>"
else
    info "it differs from the pin: put it in $PIN, then make build."
    info "For a release, after that: $L setup --pack <folder>"
fi
