#!/bin/bash
# Build the Linux version of Anarchia and package it as a .deb, into dist/.
#
# Built inside a Debian 12 (bookworm) build root, so the binary only needs glibc 2.36: the
# package installs on Debian 12+, Ubuntu 24.04+ and similar. Dependencies are worked out from
# the binary (dpkg-shlibdeps). The build root is kept in /var/tmp/anarchia-buildroot and reused.
#
# Run as root inside WSL/Linux (it uses a chroot):
#   tools/linux/build-deb.sh            -> dist/anarchia_<version>_amd64.deb
# `cargo xtask deb` / `cargo xtask dist` run this through WSL.
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/../.." && pwd)
OUT=${OUT:-$ROOT/dist}
BR=${BUILDROOT:-/var/tmp/anarchia-buildroot}
VERSION=$(grep -m1 '^version' "$ROOT/apps/reaper-desktop/Cargo.toml" | cut -d'"' -f2)
KEYRING=/usr/share/keyrings/debian-archive-keyring.gpg

BUILD_DEPS=(
  build-essential pkg-config curl ca-certificates git clang libclang-dev cmake dpkg-dev
  libssl-dev libgtk-3-dev libwebkit2gtk-4.1-dev libasound2-dev libudev-dev libv4l-dev
  libxcb1-dev libxrandr-dev libxkbcommon-dev libwayland-dev libegl1-mesa-dev libgbm-dev
  libdbus-1-dev libpipewire-0.3-dev libxdo-dev
)

mounted=()
cleanup() { set +e; for m in "${mounted[@]}"; do umount -l "$m"; done; }
trap cleanup EXIT
bind() { mount --bind "$1" "$2"; mounted=("$2" "${mounted[@]}"); }

if [ ! -x "$BR/usr/bin/gcc" ]; then
  echo "== build root (Debian 12, once)"
  [ -f "$KEYRING" ] || { echo "install debian-archive-keyring first"; exit 1; }
  rm -rf "$BR"
  mmdebstrap --keyring="$KEYRING" --variant=minbase --include="$(IFS=,; echo "${BUILD_DEPS[*]}")" bookworm "$BR" http://deb.debian.org/debian
fi
cp /etc/resolv.conf "$BR/etc/resolv.conf"
for d in dev proc sys; do bind "/$d" "$BR/$d"; done
if [ ! -x "$BR/root/.cargo/bin/cargo" ]; then
  echo "== rust (once)"
  chroot "$BR" /bin/bash -c 'curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal >/dev/null'
fi

echo "== source"
mkdir -p "$BR/src"
rsync -a --delete --exclude target --exclude dist --exclude .git "$ROOT/" "$BR/src/"

echo "== build"
chroot "$BR" /bin/bash -lc "source /root/.cargo/env && cd /src && CARGO_TARGET_DIR=/build cargo build --release -p reaper-desktop --target x86_64-unknown-linux-gnu 2>&1 | grep -E '^(error|warning: unused)|Finished' ; test -x /build/x86_64-unknown-linux-gnu/release/anarchia"

echo "== package"
chroot "$BR" /bin/bash -e <<EOF
P=/pkg/anarchia_${VERSION}_amd64
rm -rf /pkg; mkdir -p \$P/DEBIAN \$P/opt/anarchia \$P/usr/bin \$P/usr/share/applications \$P/usr/share/icons/hicolor/256x256/apps
install -m755 /build/x86_64-unknown-linux-gnu/release/anarchia \$P/opt/anarchia/anarchia
strip \$P/opt/anarchia/anarchia
ln -s /opt/anarchia/anarchia \$P/usr/bin/anarchia
install -m644 /src/apps/reaper-desktop/assets/icon.png \$P/usr/share/icons/hicolor/256x256/apps/anarchia.png
cat > \$P/usr/share/applications/anarchia.desktop <<D
[Desktop Entry]
Type=Application
Name=Anarchia
Comment=Private chat over Tor
Exec=/opt/anarchia/anarchia
Icon=anarchia
Categories=Network;InstantMessaging;Chat;
Terminal=false
D
# Dependencies from the libraries the binary actually links.
mkdir -p /pkg/shl/debian && cd /pkg/shl && printf 'Source: anarchia\n\nPackage: anarchia\nArchitecture: amd64\n' > debian/control
DEPS=\$(dpkg-shlibdeps -O -e \$P/opt/anarchia/anarchia 2>/dev/null | sed -n 's/^shlibs:Depends=//p')
SIZE=\$(du -sk \$P | cut -f1)
cat > \$P/DEBIAN/control <<C
Package: anarchia
Version: ${VERSION}
Section: net
Priority: optional
Architecture: amd64
Installed-Size: \$SIZE
Depends: \$DEPS, libwebkit2gtk-4.1-0, xdg-utils, zenity
Recommends: fonts-noto-core, fonts-noto-cjk, fonts-noto-color-emoji, gstreamer1.0-plugins-good, gstreamer1.0-plugins-bad, gstreamer1.0-libav
Maintainer: Anarchia <noreply@localhost>
Description: Anarchia - private chat over Tor
 End-to-end encrypted chat, servers, communities, calls and screen sharing,
 all over Tor, with optional fallback through your own Google Drive or Dropbox.
C
dpkg-deb --root-owner-group --build \$P /pkg/anarchia_${VERSION}_amd64.deb >/dev/null
EOF

mkdir -p "$OUT"
cp "$BR/pkg/anarchia_${VERSION}_amd64.deb" "$OUT/"
echo "done: $OUT/anarchia_${VERSION}_amd64.deb"
