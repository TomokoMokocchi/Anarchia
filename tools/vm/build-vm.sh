#!/bin/bash
# Build a VirtualBox appliance (.ova) that boots straight into Anarchia.
#
#   Debian 13 (trixie), minimal: no desktop, just X11 running Anarchia full screen as user
#   "anarchia" (auto-login). Tor runs inside Anarchia. Data lives on the VM's disk.
#
# Run as root inside WSL/Linux (it needs loop devices and chroot):
#   sudo tools/vm/build-vm.sh dist/anarchia_<version>_amd64.deb   (from tools/linux/build-deb.sh)
# Output: dist/Anarchia.ova (double-click it to import into VirtualBox).
#
# Cloud sign-in inside the VM: Anarchia listens on port 53682 (0.0.0.0 in the VM). The import
# helper forwards 127.0.0.1:53682 on the host to it, so opening http://127.0.0.1:53682/start in
# the host's browser signs in, and the provider's redirect back reaches the VM.
set -euo pipefail

PKG=${1:?usage: build-vm.sh <anarchia .deb>}
HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/../.." && pwd)
OUT=${OUT:-$ROOT/dist}
SIZE=${SIZE:-8G}
SUITE=${SUITE:-trixie}
MIRROR=${MIRROR:-http://deb.debian.org/debian}
WORK=$(mktemp -d /var/tmp/anarchia-vm.XXXXXX)
MNT=$WORK/mnt
LOOP=""

cleanup() {
  set +e
  for d in dev/pts dev proc sys; do umount -l "$MNT/$d" 2>/dev/null; done
  umount -l "$MNT" 2>/dev/null
  [ -n "$LOOP" ] && losetup -d "$LOOP" 2>/dev/null
  rm -rf "$WORK"
}
trap cleanup EXIT

PKGS=(
  linux-image-amd64 systemd-sysv systemd-resolved dbus libpam-systemd systemd-zram-generator grub-pc locales ca-certificates zstd
  xserver-xorg-legacy matchbox-window-manager
  xserver-xorg-core xserver-xorg-video-vmware xserver-xorg-video-fbdev xserver-xorg-input-libinput xinit x11-xserver-utils
  libgl1-mesa-dri libegl1 libgles2 libglx-mesa0
  libgtk-3-0t64 libwebkit2gtk-4.1-0 gstreamer1.0-plugins-base gstreamer1.0-plugins-good gstreamer1.0-plugins-bad gstreamer1.0-libav gstreamer1.0-alsa ffmpeg
  libasound2t64 alsa-utils libv4l-0t64 libxdo3 libpipewire-0.3-0t64 libdbus-1-3 libxkbcommon0 libxkbcommon-x11-0
  fonts-noto-core fonts-noto-color-emoji xdg-utils pcmanfm
  # Java for hosting a Minecraft world (26.2 needs 25).
  openjdk-25-jre-headless
)

echo "== disk"
mkdir -p "$OUT" "$MNT"
truncate -s "$SIZE" "$WORK/disk.raw"
parted -s "$WORK/disk.raw" mklabel msdos mkpart primary ext4 1MiB 100% set 1 boot on
LOOP=$(losetup --find --show --partscan "$WORK/disk.raw")
# The partition must be a real partition of $LOOP: grub-install has to see that /boot sits on the
# disk it installs to (a separate offset loop device left GRUB unable to find /boot at boot, "grub>").
# WSL may not create /dev/loopNp1, or leave a stale one from an earlier run: (re)make the node from
# what the kernel reports in sysfs.
partx -u "$LOOP" 2>/dev/null || partprobe "$LOOP" 2>/dev/null || true
LN=$(basename "$LOOP")
for i in $(seq 1 40); do [ -e "/sys/block/$LN/${LN}p1/dev" ] && break; sleep 0.25; done
[ -e "/sys/block/$LN/${LN}p1/dev" ] || { echo "the kernel didn't create the partition for $LOOP"; exit 1; }
PART="${LOOP}p1"
rm -f "$PART"; mknod "$PART" b $(tr ':' ' ' < "/sys/block/$LN/${LN}p1/dev")
mkfs.ext4 -q -L anarchia "$PART"
mount "$PART" "$MNT"

echo "== debian ($SUITE)"
KEYRING=/usr/share/keyrings/debian-archive-keyring.gpg
[ -f "$KEYRING" ] || { echo "install debian-archive-keyring first"; exit 1; }
# Small: no recommended extras, no docs / man pages / translations other than English.
SLIM=(--aptopt='APT::Install-Recommends "false"'
  --dpkgopt='path-exclude=/usr/share/doc/*' --dpkgopt='path-include=/usr/share/doc/*/copyright'
  --dpkgopt='path-exclude=/usr/share/man/*' --dpkgopt='path-exclude=/usr/share/info/*'
  --dpkgopt='path-exclude=/usr/share/locale/*' --dpkgopt='path-include=/usr/share/locale/en*'
  --dpkgopt='path-exclude=/usr/share/lintian/*'
  # (Java's installer links its manual page into this folder, and fails if it's missing.)
  --setup-hook='mkdir -p "$1/usr/share/man/man1"')
mmdebstrap "${SLIM[@]}" --keyring="$KEYRING" --variant=minbase --components=main,contrib,non-free-firmware --include="$(IFS=,; echo "${PKGS[*]}")" "$SUITE" "$MNT" "$MIRROR"

echo "== system setup"
UUID=$(blkid -s UUID -o value "$PART")
echo "anarchia-vm" > "$MNT/etc/hostname"
printf '127.0.0.1 localhost\n127.0.1.1 anarchia-vm\n' > "$MNT/etc/hosts"
echo "UUID=$UUID / ext4 errors=remount-ro 0 1" > "$MNT/etc/fstab"
mkdir -p "$MNT/etc/systemd/network"
# Compressed swap in memory: Minecraft (Eaglercraft) alone needs over 4 GB.
printf '[zram0]\nzram-size = ram / 2\ncompression-algorithm = zstd\n' > "$MNT/etc/systemd/zram-generator.conf"
printf '[Match]\nName=en* eth*\n\n[Network]\nDHCP=yes\n' > "$MNT/etc/systemd/network/20-wired.network"
echo "en_US.UTF-8 UTF-8" > "$MNT/etc/locale.gen"

# Anarchia itself: the .deb (apt pulls in what it depends on), or a bare binary.
rm -f "$MNT/etc/resolv.conf"; cp -L /etc/resolv.conf "$MNT/etc/resolv.conf"  # a link to /run in the image: real file for the build
case "$PKG" in
  *.deb) cp "$PKG" "$MNT/tmp/anarchia.deb" ;;
  *) install -Dm755 "$PKG" "$MNT/opt/anarchia/anarchia" ;;
esac
[ -d "$ROOT/dist/models" ] && cp -r "$ROOT/dist/models" "$MNT/opt/anarchia/models"

# Auto-login on tty1, then X with only Anarchia (restarted if it exits).
mkdir -p "$MNT/etc/systemd/system/getty@tty1.service.d"
printf '[Service]\nExecStart=\nExecStart=-/sbin/agetty --autologin anarchia --noclear %%I $TERM\n' > "$MNT/etc/systemd/system/getty@tty1.service.d/autologin.conf"
cat > "$WORK/xinitrc" <<'EOF'
#!/bin/sh
xset s off -dpms 2>/dev/null
# Follow the VirtualBox window size (the size it asks for shows up as the screen's preferred mode).
out() { xrandr | awk '/ connected/{print $1; exit}'; }
xrandr --output "$(out)" --auto 2>/dev/null
(while sleep 2; do xrandr --output "$(out)" --auto >/dev/null 2>&1; done) &
# A tiny kiosk window manager: keeps Anarchia full screen and focused (keyboard input).
matchbox-window-manager -use_titlebar no -use_cursor yes &
export ANARCHIA_KIOSK=1 ANARCHIA_NO_BROWSER=1 ANARCHIA_OAUTH_BIND=0.0.0.0 LIBGL_ALWAYS_SOFTWARE=1 WEBKIT_DISABLE_DMABUF_RENDERER=1
while true; do /opt/anarchia/anarchia >>/tmp/anarchia.log 2>&1; echo "anarchia exited: $?" | tee -a /tmp/anarchia.log >/dev/ttyS0 2>/dev/null; sleep 2; done
EOF
cat > "$WORK/profile" <<'EOF'
# Start Anarchia on the first console.
if [ -z "$DISPLAY" ] && [ "$(tty)" = "/dev/tty1" ]; then startx >/tmp/startx.log 2>&1; echo "X stopped:"; tail -20 /tmp/startx.log; fi
EOF

for d in dev dev/pts proc sys; do mount --bind "/$d" "$MNT/$d"; done
chroot "$MNT" /bin/bash -e <<EOF
locale-gen >/dev/null
if [ -f /tmp/anarchia.deb ]; then apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends /tmp/anarchia.deb >/dev/null && rm /tmp/anarchia.deb; fi
apt-get clean; rm -rf /var/lib/apt/lists/* /var/cache/apt/*.bin
useradd -m -s /bin/bash -G audio,video,dialout,tty,input anarchia
passwd -d anarchia >/dev/null
systemctl enable systemd-networkd systemd-resolved >/dev/null 2>&1
ln -sf /run/systemd/resolve/stub-resolv.conf /etc/resolv.conf
sed -i 's/^GRUB_TIMEOUT=.*/GRUB_TIMEOUT=1/; s/^GRUB_CMDLINE_LINUX_DEFAULT=.*/GRUB_CMDLINE_LINUX_DEFAULT="quiet console=tty0 console=ttyS0,115200"/' /etc/default/grub
# Boot messages on the first serial port too (VirtualBox: Settings > Serial Ports, to a file).
echo 'GRUB_TERMINAL="console serial"' >> /etc/default/grub
echo 'GRUB_SERIAL_COMMAND="serial --unit=0 --speed=115200"' >> /etc/default/grub
EOF
install -m755 -o 1000 -g 1000 "$WORK/xinitrc" "$MNT/home/anarchia/.xinitrc"
install -m644 -o 1000 -g 1000 "$WORK/profile" "$MNT/home/anarchia/.bash_profile"
# "Open folder" / "Show in folder" use xdg-open; this minimal kiosk has no desktop to guess a handler,
# so point directories at pcmanfm (otherwise those buttons did nothing).
mkdir -p "$MNT/home/anarchia/.config"
printf '[Default Applications]\ninode/directory=pcmanfm.desktop\n' > "$MNT/home/anarchia/.config/mimeapps.list"
chown -R 1000:1000 "$MNT/home/anarchia/.config"

echo "== bootloader"
grub-install --target=i386-pc --boot-directory="$MNT/boot" --modules="part_msdos ext2" "$LOOP"
chroot "$MNT" update-grub >/dev/null 2>&1 || true
# update-grub inside a chroot can miss the root device: point it at the label.
sed -i "s|root=[^ ]*|root=UUID=$UUID|g" "$MNT/boot/grub/grub.cfg"

for d in dev/pts dev proc sys; do umount -l "$MNT/$d"; done
# Zero the free space: blocks of files deleted during setup would otherwise bloat the image.
dd if=/dev/zero of="$MNT/zero.fill" bs=4M status=none 2>/dev/null || true
rm -f "$MNT/zero.fill"; sync
umount "$MNT"
PART=""
losetup -d "$LOOP"; LOOP=""

echo "== appliance"
qemu-img convert -O vmdk -o subformat=streamOptimized "$WORK/disk.raw" "$WORK/Anarchia-disk1.vmdk"
"$HERE/make-ova.sh" "$WORK/Anarchia-disk1.vmdk" "$OUT/Anarchia.ova" "$SIZE"
echo "done: $OUT/Anarchia.ova"
