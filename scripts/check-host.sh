#!/bin/bash
# Checks that this machine can build and run Lazaret, and explains how to fix what is missing.
# With --quiet, prints only problems (and one line when everything passes).
set -uo pipefail
source "$(dirname "$0")/common.sh"

FAILED=0
MIN_FREE_GB=4
QUIET=0
[ "${1:-}" = --quiet ] && QUIET=1

ok() { [ $QUIET = 1 ] || echo "  ${GREEN}ok${RESET}    $*"; }
warn() {
    echo "  ${YELLOW}warn${RESET}  $1"
    shift
    for line in "$@"; do echo "        $line"; done
}
fail() {
    echo "  ${RED}FAIL${RESET}  $1"
    shift
    for line in "$@"; do echo "        $line"; done
    FAILED=$((FAILED + 1))
}

distro_hint() {
    # Prints an install command for the package providing a tool, per distro family.
    local debian=$1 fedora=$2 arch=$3
    if command -v apt-get >/dev/null; then
        echo "Install: sudo apt-get install $debian"
    elif command -v dnf >/dev/null; then
        echo "Install: sudo dnf install $fedora"
    elif command -v pacman >/dev/null; then
        echo "Install: sudo pacman -S $arch"
    else
        echo "Install the package that provides it (Debian: $debian, Fedora: $fedora, Arch: $arch)."
    fi
}

[ $QUIET = 1 ] || echo "${BOLD}Checking this machine for Lazaret${RESET}"

# Platform.
if [ "$(uname -s)" = Linux ] && [ "$(uname -m)" = x86_64 ]; then
    ok "Linux on x86_64"
else
    fail "Linux on x86_64 is required (this is $(uname -s) on $(uname -m))" \
        "macOS, Windows and arm64 are planned but not supported yet."
fi

# KVM.
if [ ! -e /dev/kvm ]; then
    fail "/dev/kvm does not exist, so hardware virtualization is not available" \
        "On a physical machine: enable virtualization (Intel VT-x or AMD-V/SVM) in the BIOS/UEFI settings," \
        "then check that the kvm_intel or kvm_amd module is loaded (lsmod | grep kvm)." \
        "Inside a VM: enable nested virtualization for that VM on its host."
elif [ ! -r /dev/kvm ] || [ ! -w /dev/kvm ]; then
    fail "/dev/kvm exists but your user cannot use it" \
        "Add yourself to its group, then log out and back in:" \
        "  sudo usermod -aG $(stat -c %G /dev/kvm) $USER"
else
    ok "/dev/kvm is usable"
fi

# Tools.
for tool in bash curl sha256sum tar make; do
    if command -v "$tool" >/dev/null; then
        ok "$tool"
    else
        fail "$tool not found" "$(distro_hint "$tool" "$tool" "$tool")"
    fi
done
# mke2fs creates machine disks; often in sbin, outside a normal user's PATH.
if command -v mke2fs >/dev/null || [ -x /usr/sbin/mke2fs ] || [ -x /sbin/mke2fs ]; then
    ok "mke2fs"
else
    fail "mke2fs not found (it creates the machines' disks)" "$(distro_hint e2fsprogs e2fsprogs e2fsprogs)"
fi

if ! command -v unshare >/dev/null; then
    fail "unshare not found (part of util-linux)" "$(distro_hint util-linux util-linux util-linux)"
elif ! unshare --help 2>&1 | grep -q -- '--map-auto'; then
    fail "unshare is too old: --map-auto needs util-linux 2.38 or newer (you have $(unshare --version | grep -oE '[0-9.]+$'))" \
        "Ubuntu 22.04 and other older releases ship 2.37. Use a newer distribution release."
else
    ok "unshare supports --map-auto"
fi

if command -v newuidmap >/dev/null && command -v newgidmap >/dev/null; then
    ok "newuidmap and newgidmap"
else
    fail "newuidmap/newgidmap not found; they give rootless user namespaces a range of user ids" \
        "$(distro_hint uidmap shadow-utils shadow)"
fi

# Subordinate id ranges.
range_ok() {
    awk -F: -v user="$USER" -v uid="$(id -u)" \
        '($1 == user || $1 == uid) && $3 >= 65536 { found = 1 } END { exit !found }' "$1" 2>/dev/null
}
if range_ok /etc/subuid && range_ok /etc/subgid; then
    ok "subordinate uid/gid ranges for $USER (65536 or more)"
else
    fail "no subordinate uid/gid range of at least 65536 for $USER in /etc/subuid and /etc/subgid" \
        "The rootless build needs them so packages can own files as different users. Add one:" \
        "  sudo usermod --add-subuids 100000-165535 --add-subgids 100000-165535 $USER" \
        "(pick another range if 100000-165535 is already used by someone else in those files)"
fi

# The real test: a rootless user namespace with a full id range.
if command -v unshare >/dev/null && unshare --help 2>&1 | grep -q -- '--map-auto'; then
    map_lines=$(unshare --map-root-user --map-auto --mount --pid --fork cat /proc/self/uid_map 2>/dev/null | wc -l)
    if [ "$map_lines" -ge 2 ]; then
        ok "rootless user namespaces work"
    elif [ "$(cat /proc/sys/kernel/apparmor_restrict_unprivileged_userns 2>/dev/null)" = 1 ]; then
        fail "rootless user namespaces are blocked by AppArmor (Ubuntu 24.04 and newer do this by default)" \
            "Quick fix, until the next reboot (this allows any program to create user namespaces):" \
            "  sudo sysctl kernel.apparmor_restrict_unprivileged_userns=0" \
            "To keep it: echo 'kernel.apparmor_restrict_unprivileged_userns=0' | sudo tee /etc/sysctl.d/60-userns.conf" \
            "Narrower alternative: an AppArmor profile that allows 'userns' only for /usr/bin/unshare."
    elif [ "$(cat /proc/sys/kernel/unprivileged_userns_clone 2>/dev/null)" = 0 ]; then
        fail "rootless user namespaces are disabled (kernel.unprivileged_userns_clone=0)" \
            "  sudo sysctl kernel.unprivileged_userns_clone=1"
    elif [ "$(cat /proc/sys/user/max_user_namespaces 2>/dev/null)" = 0 ]; then
        fail "rootless user namespaces are disabled (user.max_user_namespaces=0)" \
            "  sudo sysctl user.max_user_namespaces=15000"
    else
        fail "creating a rootless user namespace failed; run this to see why:" \
            "  unshare --map-root-user --map-auto --mount --pid --fork true" \
            "Common causes: no subordinate id range (see above), or newuidmap not installed setuid root."
    fi
fi

# Rust.
if command -v rustup >/dev/null; then
    ok "rustup (the pinned toolchain and musl target install on first build)"
elif command -v cargo >/dev/null; then
    fail "cargo found, but not rustup" \
        "The build needs the pinned Rust version and the x86_64-unknown-linux-musl target, which" \
        "distribution Rust packages usually can't provide. Install rustup: https://rustup.rs"
else
    fail "Rust not found" "Install rustup: https://rustup.rs (then open a new terminal)"
fi

# Disk space.
mkdir -p "$LAZARET_CACHE" 2>/dev/null
free_gb=$(df -BG --output=avail "$LAZARET_CACHE" 2>/dev/null | tail -1 | tr -dc 0-9)
if [ -z "$free_gb" ]; then
    fail "cannot create or read $LAZARET_CACHE" "Set LAZARET_CACHE to a writable directory."
elif [ "$free_gb" -lt "$MIN_FREE_GB" ]; then
    fail "only ${free_gb} GB free for $LAZARET_CACHE; about ${MIN_FREE_GB} GB is needed" \
        "Free some space, or set LAZARET_CACHE to a directory on a larger disk."
else
    ok "${free_gb} GB free in $LAZARET_CACHE"
fi

case "$(stat -f -c %T "$REPO_DIR" 2>/dev/null)" in
    v9fs | virtiofs | fuse*)
        [ -n "${CARGO_TARGET_DIR:-}" ] || warn "the repository is on a shared or FUSE folder; Rust builds may be slow" \
            "there. Optional: export CARGO_TARGET_DIR=\$HOME/.cache/lazaret-target"
        ;;
esac

if [ "$FAILED" -eq 0 ]; then
    if [ $QUIET = 1 ]; then
        step "Host check passed"
    else
        echo
        echo "${GREEN}All checks passed.${RESET}"
    fi
else
    echo
    echo "${RED}$FAILED check(s) failed.${RESET} Fix them and run 'make check' again."
    exit 1
fi
