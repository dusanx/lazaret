#!/bin/sh
# mmdebstrap customize hook ($1 = the new root): hostname and the guest's normal user.
set -eu
root=$1

echo lazaret > "$root/etc/hostname"
printf '127.0.0.1\tlocalhost\n127.0.1.1\tlazaret\n::1\tlocalhost ip6-localhost ip6-loopback\n' > "$root/etc/hosts"

# Root inside the guest is not a security boundary (the VM is), so sudo needs no password.
chroot "$root" useradd --uid 1000 --user-group --no-create-home --home-dir /home/user \
    --shell /bin/bash user
echo 'user ALL=(ALL:ALL) NOPASSWD: ALL' > "$root/etc/sudoers.d/user"
chmod 0440 "$root/etc/sudoers.d/user"
