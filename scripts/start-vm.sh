#!/bin/bash
# Runs the VM in the foreground of this terminal and shows its log.
# Ctrl-C here asks the guest to shut down cleanly.
set -euo pipefail
source "$(dirname "$0")/common.sh"

STOP_TIMEOUT=10

if vm_running; then
    die "the VM is already running (pid $(cat "$PID_FILE")). Use 'make attach', or 'make stop' first."
fi
for f in "$CH" "$KERNEL" "$BASE_IMG" "$INITRAMFS" "$LAZARET_BIN"; do
    [ -f "$f" ] || die "missing $f; run 'make start' (it builds everything first)."
done

step "Preparing disks"
# Scratch (the writable layer over the base) is new on every boot; home is created once and kept.
in_buildenv "
    rm -f /vm/scratch.ext4
    truncate -s 4G /vm/scratch.ext4
    mke2fs -q -t ext4 -L lazaret-scratch -E root_owner=0:0 /vm/scratch.ext4
    if [ ! -f /vm/home.ext4 ]; then
        truncate -s 4G /vm/home.ext4.new
        mke2fs -q -t ext4 -L lazaret-home -E root_owner=0:0 /vm/home.ext4.new
        mv /vm/home.ext4.new /vm/home.ext4
    fi
"

step "Starting the VM"
rm -f "$VSOCK_SOCKET" "$SERIAL_LOG"
# Own session: Ctrl-C in this terminal must reach only this script, which then
# asks the guest to shut down instead of the VMM dying on the signal.
setsid "$CH" \
    --kernel "$KERNEL" \
    --initramfs "$INITRAMFS" \
    --cmdline "console=ttyS0 quiet" \
    --cpus boot=2 \
    --memory size=1G \
    --disk path="$BASE_IMG",readonly=on,image_type=raw \
           path="$VM_DIR/scratch.ext4",image_type=raw \
           path="$VM_DIR/home.ext4",image_type=raw \
    --vsock cid=3,socket="$VSOCK_SOCKET" \
    --serial file="$SERIAL_LOG" \
    --console off \
    > "$VM_DIR/vmm.log" 2>&1 &
vmm=$!
echo "$vmm" > "$PID_FILE"
log_pid=

finish() {
    [ -n "$log_pid" ] && kill -- "-$log_pid" 2>/dev/null
    rm -f "$PID_FILE"
}
trap finish EXIT

stop_vm() {
    echo
    step "Stopping the VM"
    "$LAZARET_BIN" stop "$VSOCK_SOCKET" >/dev/null 2>&1 &
    for _ in $(seq $((STOP_TIMEOUT * 10))); do
        kill -0 "$vmm" 2>/dev/null || return 0
        sleep 0.1
    done
    info "the guest did not power off within ${STOP_TIMEOUT}s; killing the VMM"
    kill "$vmm" 2>/dev/null || true
}
trap stop_vm INT TERM

for _ in $(seq 100); do
    grep -q 'lazaret-init: ready' "$SERIAL_LOG" 2>/dev/null && break
    if ! kill -0 "$vmm" 2>/dev/null; then
        echo "${RED}The VM exited during boot.${RESET} VMM output ($VM_DIR/vmm.log):" >&2
        cat -v "$VM_DIR/vmm.log" >&2
        exit 1
    fi
    sleep 0.1
done
grep -q 'lazaret-init: ready' "$SERIAL_LOG" 2>/dev/null \
    || die "the guest did not report ready within 10s; see $SERIAL_LOG and $VM_DIR/vmm.log"

cat <<EOF

${GREEN}${BOLD}The VM is running.${RESET} In another terminal, in this directory:
  make attach    terminal in tmux session 'main' (detach with Ctrl-b d)
  make shell     plain shell (like ssh)
  make stop      power off (Ctrl-C here does the same)

Guest log (kernel and init; control characters shown escaped):
EOF
# The log is guest output: never print it raw to a host terminal.
# Own session too, so it keeps showing the shutdown; cat -v escapes, sed drops the CR of CR LF.
setsid bash -c 'tail -n +1 -F "$1" 2>/dev/null | cat -v | sed -u "s/\^M\$//"' _ "$SERIAL_LOG" &
log_pid=$!

while kill -0 "$vmm" 2>/dev/null; do
    wait "$vmm" 2>/dev/null || true
done
sleep 0.2
echo
step "The VM has stopped."
