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
#   See docs/iso.md. Without a persistence volume it still boots fine (changes live in RAM).
#
# BOOTLOADER: the standard live layout — ISOLINUX for BIOS, GRUB for UEFI, assembled with xorriso
#   into an isohybrid image. This boots directly (dd'd USB) and plays nicely with Ventoy, and
#   auto-boots into Anarchia after ~2 s.
#
# Run as root inside WSL/Linux (needs chroot + squashfs/xorriso tooling):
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
ISO=$WORK/iso             # the ISO tree (kernel, initrd, squashfs, bootloaders)

cleanup() {
  set +e
  for d in dev/pts dev proc sys run; do umount -l "$RFS/$d" 2>/dev/null; done
  rm -rf "$WORK"
}
trap cleanup EXIT

# Host-side tools the ISO build needs.
echo "== host tools"
need=""
for b in mksquashfs xorriso mmdebstrap grub-mkstandalone mcopy; do command -v "$b" >/dev/null || need=1; done
[ -f /usr/lib/ISOLINUX/isolinux.bin ] || need=1
if [ -n "$need" ]; then
  apt-get update -qq
  DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends \
    mmdebstrap squashfs-tools xorriso isolinux syslinux-common \
    grub-pc-bin grub-efi-amd64-bin mtools dosfstools debian-archive-keyring >/dev/null
fi

# Everything the live image installs. Kiosk X stack + live-boot + NetworkManager + WiFi/GPU firmware.
PKGS=(
  linux-image-amd64 live-boot systemd-sysv systemd-resolved dbus libpam-systemd locales ca-certificates zstd
  # Networking: WiFi (NM + wpa), wired (DHCP via NM), mobile broadband / USB dongles, rfkill unblock.
  network-manager modemmanager wpasupplicant iw wireless-regdb rfkill usb-modeswitch usb-modeswitch-data
  # WiFi + GPU firmware (non-free-firmware): without GPU firmware, KMS fails and X finds no screen;
  # the full WiFi set so most adapters come up as a device (so the picker can actually offer them).
  firmware-linux-free firmware-misc-nonfree firmware-linux-nonfree firmware-amd-graphics
  # Trixie split NVIDIA (nouveau GSP) and Intel (i915/xe) GPU firmware out of firmware-misc-nonfree,
  # and firmware-linux-nonfree doesn't pull them in. Without them those GPUs fall back to the
  # firmware framebuffer (simpledrm): one fixed resolution that nothing can change.
  firmware-nvidia-graphics firmware-intel-graphics firmware-intel-misc
  firmware-iwlwifi firmware-realtek firmware-atheros firmware-brcm80211
  firmware-ti-connectivity firmware-libertas firmware-zd1211 firmware-mediatek
  xserver-xorg-core xserver-xorg-legacy xserver-xorg-video-all xserver-xorg-input-libinput
  xinit x11-xserver-utils matchbox-window-manager zenity pcmanfm
  # (Vulkan: newer NVIDIA cards are drawn on through it.)
  libgl1-mesa-dri libegl1 libgles2 libglx-mesa0 mesa-vulkan-drivers libvulkan1 mesa-utils
  # Compressed swap in memory: Minecraft alone needs over 4 GB.
  systemd-zram-generator
  libgtk-3-0t64 libwebkit2gtk-4.1-0 gstreamer1.0-plugins-base gstreamer1.0-plugins-good gstreamer1.0-plugins-bad gstreamer1.0-libav gstreamer1.0-alsa
  libasound2t64 alsa-utils libv4l-0t64 libxdo3 libdbus-1-3 libxkbcommon0 libxkbcommon-x11-0
  # Sound server: without one, WebKit/GStreamer embeds have no audio sink and the app can hog ALSA.
  # PipeWire + WirePlumber route app and embeds through one sink; pactl/wpctl let us pick the output.
  pipewire pipewire-pulse pipewire-alsa wireplumber pulseaudio-utils rtkit
  fonts-noto-core fonts-noto-color-emoji xdg-utils
  # Java for hosting a Minecraft world (26.2 needs 25).
  openjdk-25-jre-headless
)

echo "== debian ($SUITE) rootfs"
KEYRING=/usr/share/keyrings/debian-archive-keyring.gpg
[ -f "$KEYRING" ] || { echo "install debian-archive-keyring first"; exit 1; }
mkdir -p "$OUT" "$RFS" "$ISO/live" "$ISO/isolinux" "$ISO/boot/grub" "$ISO/EFI/boot"
# Small: no recommends, no docs/man/info, only English locale. (Firmware is explicit above.)
SLIM=(--aptopt='APT::Install-Recommends "false"'
  --dpkgopt='path-exclude=/usr/share/doc/*' --dpkgopt='path-include=/usr/share/doc/*/copyright'
  --dpkgopt='path-exclude=/usr/share/man/*' --dpkgopt='path-exclude=/usr/share/info/*'
  --dpkgopt='path-exclude=/usr/share/locale/*' --dpkgopt='path-include=/usr/share/locale/en*'
  --dpkgopt='path-exclude=/usr/share/lintian/*'
  # (Java's installer links its manual page into this folder, and fails if it's missing.)
  --setup-hook='mkdir -p "$1/usr/share/man/man1"'
  --setup-hook="cp $WORK/newer \"\$1/etc/apt/preferences.d/anarchia-newer\"")
# The kernel, graphics drivers and firmware come from Debian's backports: the ones in the stable release
# don't know recent graphics cards (the processor then draws everything, far too slowly for 4K).
cat > "$WORK/newer" <<'EOF'
Package: src:mesa src:libdrm src:linux src:linux-signed-amd64 src:linux-base src:firmware-nonfree src:firmware-free
Pin: release n=trixie-backports
Pin-Priority: 600
EOF
COMPS="main contrib non-free-firmware"
mmdebstrap "${SLIM[@]}" --keyring="$KEYRING" --variant=minbase \
  --include="$(IFS=,; echo "${PKGS[*]}")" "$SUITE" "$RFS" \
  "deb $MIRROR $SUITE $COMPS" "deb $MIRROR $SUITE-backports $COMPS"
chroot "$RFS" dpkg-query -W -f '${Package} ${Version}\n' mesa-libgallium libdrm2 firmware-nvidia-graphics firmware-intel-graphics; ls "$RFS/boot"

echo "== system setup"
echo "anarchia" > "$RFS/etc/hostname"
printf '127.0.0.1 localhost\n127.0.1.1 anarchia\n' > "$RFS/etc/hosts"
# Build stamp (UTC date + git commit) — the app shows it on the login screen so it's obvious which
# ISO is actually booted. (.git is here on the host; the deb build root doesn't have it.)
printf '%s  %s\n' "$(date -u '+%Y-%m-%d %H:%M UTC')" "$(git -C "$ROOT" -c safe.directory='*' rev-parse --short HEAD 2>/dev/null || echo nogit)" > "$RFS/etc/anarchia-build"
echo "en_US.UTF-8 UTF-8" > "$RFS/etc/locale.gen"
printf '[zram0]\nzram-size = ram / 2\ncompression-algorithm = zstd\n' > "$RFS/etc/systemd/zram-generator.conf"
# Saving to a thumb drive is slow: little and often, so nothing waits long for a big pile.
mkdir -p "$RFS/etc/sysctl.d"
printf 'vm.dirty_background_bytes = 8388608\nvm.dirty_bytes = 67108864\n' > "$RFS/etc/sysctl.d/60-anarchia.conf"
# Let a non-root user start X on a VT, and run the server with root rights (avoids logind/seat DRM
# issues in a live session).
mkdir -p "$RFS/etc/X11"
printf 'allowed_users=anybody\nneeds_root_rights=yes\n' > "$RFS/etc/X11/Xwrapper.config"
# Last-resort Xorg config used by anarchia-boot's 3rd attempt.
cat > "$RFS/etc/X11/anarchia-fbdev.conf" <<'EOF'
Section "Device"
    Identifier "anarchia-fb"
    Driver "fbdev"
EndSection
EOF

# Anarchia itself + the kiosk/WiFi scripts.
rm -f "$RFS/etc/resolv.conf"; cp -L /etc/resolv.conf "$RFS/etc/resolv.conf"
cp "$PKG" "$RFS/tmp/anarchia.deb"
[ -d "$ROOT/dist/models" ] && cp -r "$ROOT/dist/models" "$RFS/opt/anarchia-models"
install -Dm755 "$HERE/wifi-picker.sh"   "$RFS/usr/local/bin/anarchia-wifi"
install -Dm755 "$HERE/xsession.sh"      "$RFS/usr/local/bin/anarchia-xsession"
install -Dm755 "$HERE/boot-session.sh"  "$RFS/usr/local/bin/anarchia-boot"

# Auto-login on tty1, then the X kiosk.
mkdir -p "$RFS/etc/systemd/system/getty@tty1.service.d"
printf '[Service]\nExecStart=\nExecStart=-/sbin/agetty --autologin anarchia --noclear %%I $TERM\n' \
  > "$RFS/etc/systemd/system/getty@tty1.service.d/autologin.conf"
cat > "$RFS/home-anarchia-profile" <<'EOF'
# Start the X kiosk on the first console only.
if [ -z "$DISPLAY" ] && [ "$(tty)" = "/dev/tty1" ]; then
  anarchia-boot
fi
EOF

for d in dev dev/pts proc sys run; do mkdir -p "$RFS/$d"; mount --bind "/$d" "$RFS/$d"; done
chroot "$RFS" /bin/bash -e <<'CHROOT'
locale-gen >/dev/null
apt-get update -qq
DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends /tmp/anarchia.deb >/dev/null
rm -f /tmp/anarchia.deb
[ -d /opt/anarchia-models ] && mv /opt/anarchia-models /opt/anarchia/models || true
apt-get clean; rm -rf /var/lib/apt/lists/* /var/cache/apt/*.bin

useradd -m -s /bin/bash -G audio,video,render,dialout,tty,input,netdev anarchia
passwd -d anarchia >/dev/null
install -m644 -o anarchia -g anarchia /home-anarchia-profile /home/anarchia/.bash_profile
rm -f /home-anarchia-profile
# "Open folder" / "Show in folder" use xdg-open; in this minimal kiosk there's no desktop to guess a
# handler, so point directories at pcmanfm explicitly (otherwise those buttons did nothing).
mkdir -p /home/anarchia/.config
printf '[Default Applications]\ninode/directory=pcmanfm.desktop\n' > /home/anarchia/.config/mimeapps.list
chown -R anarchia:anarchia /home/anarchia/.config

systemctl enable NetworkManager systemd-resolved >/dev/null 2>&1
ln -sf /run/systemd/resolve/stub-resolv.conf /etc/resolv.conf
CHROOT

echo "== kernel + initrd"
cp "$(ls -1 "$RFS"/boot/vmlinuz-* | sort -V | tail -1)" "$ISO/live/vmlinuz"
cp "$(ls -1 "$RFS"/boot/initrd.img-* | sort -V | tail -1)" "$ISO/live/initrd.img"

for d in dev/pts dev proc sys run; do umount -l "$RFS/$d"; done

echo "== squashfs"
rm -f "$ISO/live/filesystem.squashfs"
mksquashfs "$RFS" "$ISO/live/filesystem.squashfs" -comp zstd -Xcompression-level 19 -noappend -quiet \
  -e boot/vmlinuz-* -e boot/initrd.img-*

# Shared kernel command line. (NvGspRm: NVIDIA's own firmware sets the card's speed. Without it,
# RTX 20 and 30 cards can stay at their slowest.)
CMDLINE="boot=live components persistence persistence-encryption=none console=tty0 console=ttyS0,115200 nouveau.config=NvGspRm=1"
SAFE="$CMDLINE nomodeset anarchia.softgl=1"

echo "== isolinux (BIOS)"
cp /usr/lib/ISOLINUX/isolinux.bin "$ISO/isolinux/"
for m in ldlinux.c32 menu.c32 libutil.c32 libcom32.c32; do
  cp "/usr/lib/syslinux/modules/bios/$m" "$ISO/isolinux/"
done
cat > "$ISO/isolinux/isolinux.cfg" <<EOF
UI menu.c32
PROMPT 0
TIMEOUT 20
DEFAULT anarchia
MENU TITLE Anarchia
LABEL anarchia
    MENU LABEL Anarchia
    LINUX /live/vmlinuz
    INITRD /live/initrd.img
    APPEND $CMDLINE
LABEL safe
    MENU LABEL Anarchia (safe graphics)
    LINUX /live/vmlinuz
    INITRD /live/initrd.img
    APPEND $SAFE
EOF

echo "== grub (UEFI)"
cat > "$ISO/boot/grub/grub.cfg" <<EOF
set default=0
set timeout=2
insmod all_video
# Ask firmware for the monitor's best (native) mode and HAND THAT framebuffer to the kernel, so
# efifb/simpledrm come up at native resolution instead of a tiny 800x600 default that xrandr can
# never resize afterward (the "locked to 800x600 even though more resolutions are listed" bug).
set gfxmode=auto
set gfxpayload=keep
menuentry "Anarchia" {
    linux /live/vmlinuz $CMDLINE
    initrd /live/initrd.img
}
menuentry "Anarchia (safe graphics)" {
    linux /live/vmlinuz $SAFE
    initrd /live/initrd.img
}
EOF
# A standalone GRUB EFI binary whose embedded config finds and loads the real grub.cfg above.
# Search for a file that exists ONLY on the ISO (not in grub's own memdisk) to avoid configfile
# re-loading this embedded config forever ("maximum recursion depth exceeded").
cat > "$WORK/efi-prefix.cfg" <<'EOF'
search --no-floppy --set=root --file /live/filesystem.squashfs
configfile ($root)/boot/grub/grub.cfg
EOF
grub-mkstandalone --format=x86_64-efi --output="$WORK/bootx64.efi" \
  --modules="part_gpt part_msdos fat iso9660 normal linux echo all_video test true search search_label search_fs_uuid search_fs_file gfxterm configfile" \
  --locales="" --fonts="" "boot/grub/grub.cfg=$WORK/efi-prefix.cfg"
# FAT image that the ISO's UEFI El Torito entry boots, and a readable copy for firmware that browses the FS.
dd if=/dev/zero of="$ISO/EFI/boot/efiboot.img" bs=1M count=8 status=none
mkfs.vfat -n ANARCHIA "$ISO/EFI/boot/efiboot.img" >/dev/null
mmd   -i "$ISO/EFI/boot/efiboot.img" ::/EFI ::/EFI/BOOT
mcopy -i "$ISO/EFI/boot/efiboot.img" "$WORK/bootx64.efi" ::/EFI/BOOT/BOOTX64.EFI
install -Dm644 "$WORK/bootx64.efi" "$ISO/EFI/BOOT/BOOTX64.EFI"

echo "== iso"
xorriso -as mkisofs \
  -iso-level 3 -full-iso9660-filenames -volid ANARCHIA \
  -isohybrid-mbr /usr/lib/ISOLINUX/isohdpfx.bin \
  -eltorito-boot isolinux/isolinux.bin \
    -no-emul-boot -boot-load-size 4 -boot-info-table \
    -eltorito-catalog isolinux/boot.cat \
  -eltorito-alt-boot \
    -e EFI/boot/efiboot.img -no-emul-boot -isohybrid-gpt-basdat \
  -output "$OUT/Anarchia.iso" "$ISO"
echo "done: $OUT/Anarchia.iso ($(du -h "$OUT/Anarchia.iso" | cut -f1))"
