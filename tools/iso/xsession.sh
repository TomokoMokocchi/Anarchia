#!/bin/sh
# The graphical session started by startx (via anarchia-boot). Brings up a kiosk WM, runs the WiFi
# picker, then keeps Anarchia on screen. Everything is logged to /tmp/session.log and the serial port.
exec >>/tmp/session.log 2>&1
set -x

xset s off -dpms 2>/dev/null || true

# --- Display resolution ---------------------------------------------------------------------------
# Pick the native (largest) mode for the connected output, unless the user saved a specific one in
# Settings (~/.anarchia-display, "WxH"); re-apply on hotplug. The app writes that file and also
# applies the chosen mode live via xrandr.
DISPLAY_CONF="$HOME/.anarchia-display"
out() { xrandr 2>/dev/null | awk '/ connected/{print $1; exit}'; }
native_mode() {
  xrandr 2>/dev/null | awk '
    / connected/{o=1; next}
    /connected/{o=0}
    o && $1 ~ /^[0-9]+x[0-9]+$/ { split($1,d,"x"); a=d[1]*d[2]; if(a>best){best=a; m=$1} }
    END{ print m }'
}
# Force a "WxH" mode onto $o with cvt when the driver doesn't list it (simpledrm/vesa fallback often
# reports only 800x600). Prints the X mode name to use, or empty on failure.
force_mode() {
  o="$1"; want="$2"
  w=${want%x*}; h=${want#*x}
  [ -n "$w" ] && [ -n "$h" ] || return 1
  line=$(cvt "$w" "$h" 2>/dev/null | grep -i Modeline) || return 1
  name=$(printf '%s\n' "$line" | sed -n 's/.*Modeline *"\([^"]*\)".*/\1/p')
  params=$(printf '%s\n' "$line" | sed -n 's/.*Modeline *"[^"]*" *//p')
  [ -n "$name" ] && [ -n "$params" ] || return 1
  xrandr --newmode "$name" $params 2>/dev/null || true
  xrandr --addmode "$o" "$name" 2>/dev/null || true
  printf '%s' "$name"
}
cur_mode() { xrandr --current 2>/dev/null | awk '/\*/{print $1; exit}' | sed 's/_.*//'; }

# Software GL when asked (the "safe graphics" boot entry, or the boot script's fallback).
grep -qw 'anarchia.softgl=1' /proc/cmdline 2>/dev/null && export LIBGL_ALWAYS_SOFTWARE=1
[ -n "${ANARCHIA_SOFTGL:-}" ] && export LIBGL_ALWAYS_SOFTWARE=1
# Who draws? When it's the processor (no working driver for this graphics card), every pixel costs:
# don't start at 4K then. A resolution saved in Settings still wins.
RENDERER=$(timeout 15 glxinfo -B 2>/dev/null | sed -n 's/^OpenGL renderer string: //p')
echo "renderer: $RENDERER"
SOFT=""
case "$RENDERER" in ""|*llvmpipe*|*softpipe*|*swrast*) SOFT=1 ;; esac
best_mode() {
  if [ -z "$SOFT" ]; then native_mode; return; fi
  m=$(xrandr --current 2>/dev/null | awk '
    / connected/{o=1; next}
    /connected/{o=0}
    o && $1 ~ /^[0-9]+x[0-9]+$/ { split($1,d,"x"); a=d[1]*d[2]; if(a<=1920*1200 && a>best){best=a; m=$1} }
    END{ print m }')
  if [ -n "$m" ]; then echo "$m"; else native_mode; fi
}
apply_res() {
  o=$(out); [ -n "$o" ] || return
  want=""; [ -f "$DISPLAY_CONF" ] && want=$(cat "$DISPLAY_CONF" 2>/dev/null)
  now=$(cur_mode); best=$(best_mode)
  # Already right: leave it alone (re-setting the same mode flickers on some GPUs).
  if [ -n "$want" ] && [ "$now" = "$want" ]; then return; fi
  if [ -z "$want" ] && [ -n "$best" ] && [ "$now" = "$best" ]; then return; fi
  if [ -n "$want" ]; then
    if xrandr --current 2>/dev/null | grep -qw "$want"; then
      xrandr --output "$o" --mode "$want" 2>/dev/null && return
    fi
    name=$(force_mode "$o" "$want")
    if [ -n "$name" ]; then xrandr --output "$o" --mode "$name" 2>/dev/null && return; fi
  fi
  if [ -n "$best" ]; then xrandr --output "$o" --mode "$best" 2>/dev/null || xrandr --output "$o" --auto 2>/dev/null || true
  else xrandr --output "$o" --auto 2>/dev/null || true; fi
}
apply_res
# Again when a screen is plugged in or the saved choice changes. Asking X itself (plain `xrandr`) makes
# the graphics card question every monitor over its cable, which freezes the whole picture for a
# moment: never do that on a timer. The kernel's own list costs nothing to read.
screens() { cat /sys/class/drm/card*-*/status /sys/class/drm/card*-*/modes "$DISPLAY_CONF" 2>/dev/null | cksum; }
(set +x; seen=$(screens); while sleep 2; do s=$(screens); [ "$s" = "$seen" ] && continue; sleep 1; apply_res >/dev/null 2>&1; seen=$(screens); done) &

# Read the system into memory ahead of time (with room to spare), bit by bit: a thumb drive is slow, and
# otherwise every new window or page waits for it.
(
  set +x
  sleep 25
  [ "$(awk '/MemAvailable/{print $2}' /proc/meminfo)" -gt 4500000 ] || exit 0
  for f in /run/live/medium/live/filesystem.squashfs /usr/lib/live/mount/medium/live/filesystem.squashfs; do
    [ -r "$f" ] || continue
    n=$(( $(stat -c %s "$f") / 4194304 + 1 )); i=0
    while [ "$i" -lt "$n" ]; do nice -n 19 dd if="$f" of=/dev/null bs=4M skip="$i" count=1 2>/dev/null; i=$((i+1)); sleep 0.1; done
    break
  done
) >/dev/null 2>&1 &

# Sound server: PipeWire + WirePlumber, so Anarchia AND the WebKit embeds share one output sink
# (otherwise embeds are silent / the app hogs ALSA). WirePlumber auto-routes to the active output.
export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
mkdir -p "$XDG_RUNTIME_DIR" 2>/dev/null || true
chmod 700 "$XDG_RUNTIME_DIR" 2>/dev/null || true
pgrep -x pipewire >/dev/null || pipewire &
sleep 1
pgrep -x wireplumber >/dev/null || wireplumber &
pgrep -f pipewire-pulse >/dev/null || /usr/bin/pipewire-pulse &

# Kiosk WM: Anarchia stays full screen and keeps keyboard focus.
matchbox-window-manager -use_titlebar no -use_cursor yes &
sleep 1

# Get online first (skipped if already connected). Never fatal.
anarchia-wifi || true

# Live USB: no saved login (the stick is useless without the passphrase) and a multi-identity
# picker, each identity kept in its own folder so nothing is shared between them.
export ANARCHIA_LIVE=1
export ANARCHIA_KIOSK=1 ANARCHIA_NO_BROWSER=1
# Web pages, videos and Minecraft hand their pictures over on the graphics card where that's known to
# work (Intel and AMD). Elsewhere they go through memory: slower, but never a blank page.
DRIVERS=$(for d in /sys/class/drm/card[0-9]/device/driver /sys/class/drm/card[0-9][0-9]/device/driver; do [ -e "$d" ] && basename "$(readlink -f "$d")"; done | sort -u)
echo "graphics drivers: $DRIVERS"
DIRECT=1; [ -z "$SOFT" ] && [ -n "$DRIVERS" ] || DIRECT=""
for d in $DRIVERS; do case "$d" in i915|xe|amdgpu|radeon) ;; *) DIRECT="" ;; esac; done
# (Said either way: Anarchia turns it off by itself when nothing is set. "0" = on.)
if [ -n "$DIRECT" ]; then export WEBKIT_DISABLE_DMABUF_RENDERER=0; else export WEBKIT_DISABLE_DMABUF_RENDERER=1; fi
# Keep Anarchia on screen; restart it if it ever exits.
while true; do
  /opt/anarchia/anarchia
  echo "anarchia exited: $? (restarting)"
  sleep 2
done
