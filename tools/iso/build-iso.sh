#!/bin/bash
# Build a bootable Anarchia live OS as a hybrid ISO (BIOS + UEFI).
#
#   Debian 13 (trixie), minimal: no desktop. Boots straight to X11 running Anarchia full screen
#   as the auto-login user "anarchia". A WiFi picker (NetworkManager + zenity) runs first so the
#   user can get online for Tor. Tor itself runs inside Anarchia.
#
# PORTABLE / USB: this is a live system (SquashFS), not an installer. Write the ISO to a USB stick
#   (dd / Rufus / balenaEtcher) or drop it on a Ventoy stick. It runs entirely from the stick/RAM.
#
# PERSISTENCE (save data to the stick): the kernel boots with "persistence", so live-boot looks for
#   a volume labelled "persistence" that holds a file "persistence.conf" containing "/ union".
#   - Ventoy: use Ventoy's Persistence plugin (create a persistence .dat and list it in ventoy.json).
#   - Plain USB: add a 2nd partition, ext4, label "persistence", with a one-line persistence.conf.
#   See docs/iso.md. Without a persistence volume it still boots fine (changes live in RAM).
#
# Run as root inside WSL/Linux (needs chroot + loop/squashfs tooling):
#   sudo tools/iso/build-iso.sh dist/anarchia_<version>_amd64.deb
# Output: dist/Anarchia.iso
set -euo pipefail

PKG=${1:?usage: build-iso.sh <anarchia .deb>}
HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/../.." && pwd)
OUT=${OUT:-$ROOT/dist}
SUITE=${SUITE:-trixie}
MIRROR=${MIRROR:-http://deb.debian.org/debian}
WORK=$(mktemp -d /var/tmp/anarchia-iso.XXXXXX)
RFS=$WORK/rootfs          # the live filesystem (becomes the SquashFS)
ISO=$WORK/iso             # the ISO tree (kernel, initrd, squashfs, grub)

cleanup() {
  set +e
  for d in dev/pts dev proc sys run; do umount -l "$RFS/$d" 2>/dev/null; done
  rm -rf "$WORK"
}
trap cleanup EXIT

# Host-side tools the ISO build needs (mmdebstrap + keyring come from the .deb/VM builds already).
echo "== host tools"
need=""
for b in mksquashfs xorriso grub-mkrescue mmdebstrap; do command -v "$b" >/dev/null || need=1; done
if [ -n "$need" ]; then
  apt-get update -qq
  DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends \
    mmdebstrap squashfs-tools xorriso grub-pc-bin grub-efi-amd64-bin mtools dosfstools debian-archive-keyring >/dev/null
fi

# Everything the live image installs. Mirrors the VM's kiosk stack, plus live-boot, NetworkManager
# and WiFi firmware/drivers for real hardware.
PKGS=(
  linux-image-amd64 live-boot systemd-sysv systemd-resolved dbus libpam-systemd locales ca-certificates zstd
  network-manager wpasupplicant iw wireless-regdb
  firmware-linux-free firmware-iwlwifi firmware-realtek firmware-atheros firmware-brcm80211 firmware-misc-nonfree
  xserver-xorg-core xserver-xorg-legacy xserver-xorg-video-all xserver-xorg-input-libinput
  xinit x11-xserver-utils matchbox-window-manager zenity
  libgl1-mesa-dri libegl1 libgles2 libglx-mesa0
  libgtk-3-0t64 libwebkit2gtk-4.1-0 gstreamer1.0-plugins-base gstreamer1.0-plugins-good gstreamer1.0-libav gstreamer1.0-alsa
  libasound2t64 alsa-utils libv4l-0t64 libxdo3 libpipewire-0.3-0t64 libdbus-1-3 libxkbcommon0 libxkbcommon-x11-0
  fonts-noto-core fonts-noto-color-emoji xdg-utils
)

echo "== debian ($SUITE) rootfs"
KEYRING=/usr/share/keyrings/debian-archive-keyring.gpg
[ -f "$KEYRING" ] || { echo "install debian-archive-keyring first"; exit 1; }
mkdir -p "$OUT" "$RFS" "$ISO/live" "$ISO/boot/grub"
# Small: no recommends, no docs/man/info, only English locale.
SLIM=(--aptopt='APT::Install-Recommends "false"'
  --dpkgopt='path-exclude=/usr/share/doc/*' --dpkgopt='path-include=/usr/share/doc/*/copyright'
  --dpkgopt='path-exclude=/usr/share/man/*' --dpkgopt='path-exclude=/usr/share/info/*'
  --dpkgopt='path-exclude=/usr/share/locale/*' --dpkgopt='path-include=/usr/share/locale/en*'
  --dpkgopt='path-exclude=/usr/share/lintian/*')
mmdebstrap "${SLIM[@]}" --keyring="$KEYRING" --variant=minbase \
  --components=main,contrib,non-free-firmware --include="$(IFS=,; echo "${PKGS[*]}")" \
  "$SUITE" "$RFS" "$MIRROR"

echo "== system setup"
echo "anarchia" > "$RFS/etc/hostname"
printf '127.0.0.1 localhost\n127.0.1.1 anarchia\n' > "$RFS/etc/hosts"
echo "en_US.UTF-8 UTF-8" > "$RFS/etc/locale.gen"
# Let a non-root user start X on a VT (xserver-xorg-legacy).
mkdir -p "$RFS/etc/X11"
printf 'allowed_users=anybody\nneeds_root_rights=yes\n' > "$RFS/etc/X11/Xwrapper.config"

# Anarchia itself.
rm -f "$RFS/etc/resolv.conf"; cp -L /etc/resolv.conf "$RFS/etc/resolv.conf"
cp "$PKG" "$RFS/tmp/anarchia.deb"
[ -d "$ROOT/dist/models" ] && cp -r "$ROOT/dist/models" "$RFS/opt/anarchia-models"

# The WiFi picker.
install -Dm755 "$HERE/wifi-picker.sh" "$RFS/usr/local/bin/anarchia-wifi"

# Auto-login on tty1, then X with the WiFi picker followed by Anarchia (restarted if it exits).
mkdir -p "$RFS/etc/systemd/system/getty@tty1.service.d"
printf '[Service]\nExecStart=\nExecStart=-/sbin/agetty --autologin anarchia --noclear %%I $TERM\n' \
  > "$RFS/etc/systemd/system/getty@tty1.service.d/autologin.conf"

cat > "$RFS/home-anarchia-xinitrc" <<'EOF'
#!/bin/sh
xset s off -dpms 2>/dev/null
# Match the screen's preferred mode, and keep matching if the display changes.
out() { xrandr | awk '/ connected/{print $1; exit}'; }
xrandr --output "$(out)" --auto 2>/dev/null
(while sleep 3; do xrandr --output "$(out)" --auto >/dev/null 2>&1; done) &
# Kiosk WM: Anarchia stays full screen and keeps keyboard focus.
matchbox-window-manager -use_titlebar no -use_cursor yes &
sleep 1
# Get online first (skipped if already connected).
anarchia-wifi || true
# "anarchia.softgl=1" on the kernel cmdline (the "safe graphics" menu entry) forces software GL.
SOFT=""; grep -qw 'anarchia.softgl=1' /proc/cmdline 2>/dev/null && SOFT=1
export ANARCHIA_KIOSK=1 ANARCHIA_NO_BROWSER=1 WEBKIT_DISABLE_DMABUF_RENDERER=1
fails=0
while true; do
  [ -n "$SOFT" ] && export LIBGL_ALWAYS_SOFTWARE=1 || unset LIBGL_ALWAYS_SOFTWARE
  start=$(date +%s)
  /opt/anarchia/anarchia >>/tmp/anarchia.log 2>&1
  end=$(date +%s)
  # If it died almost immediately, the GPU driver is likely the problem: fall back to software GL.
  if [ $((end - start)) -lt 6 ]; then fails=$((fails+1)); [ "$fails" -ge 1 ] && SOFT=1; fi
  sleep 2
done
EOF

cat > "$RFS/home-anarchia-profile" <<'EOF'
# Start X (and thus Anarchia) on the first console only.
if [ -z "$DISPLAY" ] && [ "$(tty)" = "/dev/tty1" ]; then
  startx >/tmp/startx.log 2>&1
  echo "X stopped:"; tail -20 /tmp/startx.log
fi
EOF

for d in dev dev/pts proc sys run; do mkdir -p "$RFS/$d"; mount --bind "/$d" "$RFS/$d"; done
chroot "$RFS" /bin/bash -e <<'CHROOT'
locale-gen >/dev/null
# Anarchia (apt resolves its library deps from the .deb's Depends).
apt-get update -qq
DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends /tmp/anarchia.deb >/dev/null
rm -f /tmp/anarchia.deb
[ -d /opt/anarchia-models ] && mv /opt/anarchia-models /opt/anarchia/models || true
apt-get clean; rm -rf /var/lib/apt/lists/* /var/cache/apt/*.bin

# The auto-login kiosk user.
useradd -m -s /bin/bash -G audio,video,dialout,tty,input,netdev anarchia
passwd -d anarchia >/dev/null
install -m755 -o anarchia -g anarchia /home-anarchia-xinitrc /home/anarchia/.xinitrc
install -m644 -o anarchia -g anarchia /home-anarchia-profile /home/anarchia/.bash_profile
rm -f /home-anarchia-xinitrc /home-anarchia-profile

# NetworkManager handles wired + WiFi (nmcli, used by the picker). resolved does DNS.
systemctl enable NetworkManager systemd-resolved >/dev/null 2>&1
ln -sf /run/systemd/resolve/stub-resolv.conf /etc/resolv.conf
CHROOT

echo "== kernel + initrd"
# live-boot regenerated the initrd on install; copy the newest kernel/initrd out to the ISO tree.
cp "$(ls -1 "$RFS"/boot/vmlinuz-* | sort -V | tail -1)" "$ISO/live/vmlinuz"
cp "$(ls -1 "$RFS"/boot/initrd.img-* | sort -V | tail -1)" "$ISO/live/initrd.img"

for d in dev/pts dev proc sys run; do umount -l "$RFS/$d"; done

echo "== squashfs"
rm -f "$ISO/live/filesystem.squashfs"
mksquashfs "$RFS" "$ISO/live/filesystem.squashfs" -comp zstd -Xcompression-level 19 -noappend -quiet \
  -e boot/vmlinuz-* -e boot/initrd.img-*

echo "== grub"
cat > "$ISO/boot/grub/grub.cfg" <<'EOF'
set default=0
set timeout=5
insmod all_video
menuentry "Anarchia" {
    linux /live/vmlinuz boot=live components quiet splash persistence persistence-encryption=none
    initrd /live/initrd.img
}
menuentry "Anarchia (safe graphics)" {
    linux /live/vmlinuz boot=live components quiet persistence persistence-encryption=none nomodeset anarchia.softgl=1
    initrd /live/initrd.img
}
EOF

echo "== iso"
# Hybrid BIOS+UEFI, isohybrid (dd-able and Ventoy-friendly).
grub-mkrescue -o "$OUT/Anarchia.iso" "$ISO" \
  -- -volid ANARCHIA >/dev/null 2>&1
echo "done: $OUT/Anarchia.iso ($(du -h "$OUT/Anarchia.iso" | cut -f1))"
