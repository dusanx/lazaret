#!/bin/bash
# Talks to the running VM: vm-cmd.sh attach | shell | stop
set -euo pipefail
source "$(dirname "$0")/common.sh"

if ! vm_running || [ ! -S "$VSOCK_SOCKET" ]; then
    die "the VM is not running. Start it with 'make start' in its own terminal."
fi
# The shell's own exit status is not an error for make; lazaret prints real errors itself.
case ${1:-} in
    attach) "$LAZARET_BIN" attach --tmux "$VSOCK_SOCKET" || true ;;
    shell) "$LAZARET_BIN" attach "$VSOCK_SOCKET" || true ;;
    stop) exec "$LAZARET_BIN" stop "$VSOCK_SOCKET" ;;
    *) die "usage: vm-cmd.sh attach|shell|stop" ;;
esac
