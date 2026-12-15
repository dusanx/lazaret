#!/bin/sh
# mmdebstrap customize hook ($1 = the new root): hostname and the guest's normal user.
set -eu
root=$1

echo lazaret > "$root/etc/hostname"
printf '127.0.0.1\tlocalhost\n127.0.1.1\tlazaret\n::1\tlocalhost ip6-localhost ip6-loopback\n' > "$root/etc/hosts"

# Root inside the guest is not a security boundary (the VM is), so sudo needs no password.
chroot "$root" useradd --uid 1000 --user-group --no-create-home --home-dir /home/user \
    --shell /bin/bash user
# For /dev/kvm when the machine has nested = true (init sets the device's group).
chroot "$root" groupadd --system kvm
chroot "$root" usermod -aG kvm user
echo 'user ALL=(ALL:ALL) NOPASSWD: ALL' > "$root/etc/sudoers.d/user"
chmod 0440 "$root/etc/sudoers.d/user"
# Empty password, not locked: chsh and friends accept Enter. Edited directly, since passwd
# would stamp today's date and break reproducible builds.
sed -i 's/^user:[^:]*:/user::/' "$root/etc/shadow"

# Common in dotfiles. Sessions use C.UTF-8 unless /etc/default/locale says otherwise
# (sudo update-locale LANG=...); more with sudo dpkg-reconfigure locales.
echo 'en_US.UTF-8 UTF-8' > "$root/etc/locale.gen"
chroot "$root" locale-gen >/dev/null

# Network: no network card; proxy-aware tools use lazaret-init's proxy port (net.rs PROXY_ADDR).
proxy=http://127.0.0.1:3128
local=localhost,127.0.0.1,::1
cat > "$root/etc/profile.d/lazaret-proxy.sh" <<END
export http_proxy=$proxy https_proxy=$proxy HTTP_PROXY=$proxy HTTPS_PROXY=$proxy
export no_proxy=$local NO_PROXY=$local
export NODE_USE_ENV_PROXY=1
END
printf 'Acquire::http::Proxy "%s";\nAcquire::https::Proxy "%s";\n' "$proxy" "$proxy" \
    > "$root/etc/apt/apt.conf.d/90lazaret-proxy"
echo 'Defaults env_keep += "http_proxy https_proxy HTTP_PROXY HTTPS_PROXY no_proxy NO_PROXY' \
    'NODE_USE_ENV_PROXY"' \
    > "$root/etc/sudoers.d/proxy"
chmod 0440 "$root/etc/sudoers.d/proxy"

# The image is built from a pinned snapshot; inside the VM, apt uses the live mirrors,
# with the freshness check the snapshot needed switched off turned back on.
rm -f "$root/etc/apt/sources.list" "$root/etc/apt/apt.conf.d/99mmdebstrap"
cat > "$root/etc/apt/sources.list.d/debian.sources" <<END
Types: deb
URIs: http://deb.debian.org/debian
Suites: trixie trixie-updates
Components: main
Signed-By: /usr/share/keyrings/debian-archive-keyring.pgp

Types: deb
URIs: http://security.debian.org/debian-security
Suites: trixie-security
Components: main
Signed-By: /usr/share/keyrings/debian-archive-keyring.pgp
END
