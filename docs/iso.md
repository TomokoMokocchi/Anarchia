# Anarchia live OS (bootable USB)

A whole little operating system that boots straight into Anarchia — no install, no desktop, no
accounts to set up. It's a **live system**: it runs from the USB stick (or from RAM), shows a
**WiFi picker** so you can get online for Tor, then launches Anarchia full screen.

- Debian 13 (trixie), minimal, SquashFS live image.
- Auto-logs in as the `anarchia` user and starts X11 with Anarchia as the only app (kiosk).
- WiFi: a picker runs first (NetworkManager + zenity), skipped if you're already online (e.g. wired).
  Anarchia's **login screen also has its own WiFi control** (and a resolution picker), so you can get
  online or fix the screen mode without relying on that pre-boot dialog.
- The login screen shows a **build stamp** (date + git commit) so you can confirm which ISO is running.
- Portable: nothing is installed to the computer's disk. With a **persistence** volume it saves your
  Anarchia data (identities, messages, settings) and remembered WiFi back to the stick.
- **No saved login and multiple identities** — see [Logins and identities](#logins-and-identities).

## Build it

Needs WSL (or Linux) with the same toolchain the `.deb`/VM builds use. From the repo root on Windows:

```powershell
cargo xtask dist   # builds the .deb that the ISO installs (if you don't already have one)
cargo xtask iso    # builds dist\Anarchia.iso
```

`cargo xtask iso` runs [`tools/iso/build-iso.sh`](../tools/iso/build-iso.sh) as root in WSL. It
bootstraps the rootfs with `mmdebstrap`, installs the Anarchia `.deb` plus the kiosk/WiFi stack,
packs it into a SquashFS, and assembles the standard live boot layout — ISOLINUX (BIOS) + GRUB
(UEFI) — into a hybrid ISO with `xorriso`. First run installs a few host tools (`squashfs-tools
xorriso isolinux syslinux-common grub-*-bin mtools dosfstools`) automatically.

Output: `dist/Anarchia.iso`.

## Put it on a USB stick

The ISO is **isohybrid**, so any of these work:

- **Ventoy** (recommended, keeps the stick reusable): copy `Anarchia.iso` onto the Ventoy partition
  and pick it from Ventoy's menu at boot. Use Ventoy's **Normal** boot mode.
- **dd** (Linux/macOS): `sudo dd if=dist/Anarchia.iso of=/dev/sdX bs=4M status=progress && sync`
  (replace `/dev/sdX` with the stick — this erases it).
- **Rufus / balenaEtcher** (Windows): write the ISO in **DD / image mode**.

Then boot the target PC from the USB stick (BIOS/UEFI both supported; disable Secure Boot, or the
GRUB bootloader may be blocked — the image is not signed).

## Saving data to the stick (persistence)

By default the live OS runs read-only and forgets everything on shutdown. To **keep your account and
messages on the stick**, give it a persistence volume. The ISO already boots with the `persistence`
kernel option, so live-boot looks for a volume labelled `persistence` that contains a file
`persistence.conf` whose contents are:

```
/ union
```

That one line persists the whole system overlay — your Anarchia data **and** saved WiFi networks.

### With Ventoy
Use Ventoy's **Persistence plugin**:
1. Create a persistence image with Ventoy's tool (`CreatePersistentImg.sh` / VentoyPlugson), size as
   you like (e.g. 4–16 GB), filesystem **ext4**, label **persistence**.
2. List it for `Anarchia.iso` in `ventoy/ventoy.json` under the `persistence` plugin.
3. Boot the ISO as normal — Ventoy supplies the persistence image automatically.

### With a plain dd'd stick
After writing the ISO, add a second partition on the stick and seed it:

```bash
# (the ISO used the first part of the stick; add a 2nd partition in the free space, then:)
sudo mkfs.ext4 -L persistence /dev/sdX2
sudo mount /dev/sdX2 /mnt
echo "/ union" | sudo tee /mnt/persistence.conf
sudo umount /mnt
```

Boot again and your changes now land on `/dev/sdX2` and survive reboots.

## Logins and identities

The live USB behaves differently from the installed app on purpose, because a USB stick is easy to
lose or lend:

- **No saved login.** The desktop app offers "Remember my passphrase on this device" (kept in the OS
  secret store). The live USB never does — the option isn't shown, and nothing is ever written to a
  secret store. Every identity must be unlocked with its passphrase each time, so if someone gets the
  stick they still can't open an account without knowing the passphrase. The data is encrypted
  (Argon2id + XChaCha20-Poly1305) regardless.
- **Multiple identities.** Before unlocking, the live USB shows an **identity picker**. Each identity
  is a completely separate folder under `~/.local/share/anarchia/identities/<name>/` — its own vault,
  Tor state, friends, servers and settings. Nothing is shared or synced between them: when you unlock
  one, you only see that identity's data. Create as many as you like ("work", "personal", …); with a
  persistence volume they all survive reboots. You can switch with **Use a different identity** on the
  unlock/create screen, which returns you to the picker (no logout of the other identities — they were
  never unlocked).

The identity names are stored in plain text (folder names) so the picker can list them; the accounts
themselves stay encrypted. The app turns this on when it sees the `ANARCHIA_LIVE=1` environment
variable, which the live session sets.

## Boot menu

- **Anarchia** — normal boot (hardware graphics).
- **Anarchia (safe graphics)** — `nomodeset` + forced software OpenGL, for PCs where the normal
  entry shows a black screen or Anarchia won't start. The kiosk also falls back to software GL on its
  own if Anarchia keeps crashing immediately.

## Troubleshooting

- **Black screen / Anarchia won't open:** the boot script already retries automatically (auto →
  software OpenGL → fbdev/vesa) before giving up. If all three fail it drops to a shell and prints
  the Xorg error; rebooting into the *safe graphics* menu entry is the next thing to try.
- **No WiFi networks listed:** some adapters need firmware the image may not carry; try wired, or a
  USB WiFi adapter. Both the pre-boot picker and the in-app WiFi control have a **Rescan** button.
- **Wrong/low resolution:** use the **Screen** dropdown on Anarchia's login screen to pick the
  monitor's native mode (it's remembered). If only one low mode is listed, the GPU fell back to a
  basic framebuffer (a driver/firmware limitation, not the picker).
- **Logs:** switch to a text console with `Ctrl+Alt+F2`, log in as `anarchia` (no password), and read
  `/tmp/boot.log`, `/tmp/startx.1.log` (…`.2`/`.3` for the fallbacks), `/tmp/session.log`,
  `/tmp/wifi.err`. Boot messages and those logs are also sent to the first serial port (ttyS0).

## How it fits together

| Piece | File |
|---|---|
| Build script | [`tools/iso/build-iso.sh`](../tools/iso/build-iso.sh) |
| WiFi picker | [`tools/iso/wifi-picker.sh`](../tools/iso/wifi-picker.sh) (installed as `/usr/local/bin/anarchia-wifi`) |
| xtask command | `cargo xtask iso` → [`xtask/src/main.rs`](../xtask/src/main.rs) |

The ISO reuses the same Anarchia `.deb` as the Linux desktop and VM builds, so it's always in step
with the normal Linux app.
