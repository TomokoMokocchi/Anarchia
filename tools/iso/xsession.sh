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
cur_mode() { xrandr 2>/dev/null | awk '/\*/{print $1; exit}' | sed 's/_.*//'; }
apply_res() {
  o=$(out); [ -n "$o" ] || return
  want=""; [ -f "$DISPLAY_CONF" ] && want=$(cat "$DISPLAY_CONF" 2>/dev/null)
  # Already right: leave it alone (re-setting the same mode every few seconds flickers on some GPUs).
  if [ -n "$want" ] && [ "$(cur_mode)" = "$want" ]; then return; fi
  if [ -z "$want" ] && [ -n "$(native_mode)" ] && [ "$(cur_mode)" = "$(native_mode)" ]; then return; fi
  if [ -n "$want" ]; then
    if xrandr 2>/dev/null | grep -qw "$want"; then
      xrandr --output "$o" --mode "$want" 2>/dev/null && return
    fi
    name=$(force_mode "$o" "$want")
    if [ -n "$name" ]; then xrandr --output "$o" --mode "$name" 2>/dev/null && return; fi
  fi
  m=$(native_mode)
  if [ -n "$m" ]; then xrandr --output "$o" --mode "$m" 2>/dev/null || xrandr --output "$o" --auto 2>/dev/null || true
  else xrandr --output "$o" --auto 2>/dev/null || true; fi
}
apply_res
(while sleep 3; do apply_res >/dev/null 2>&1; done) &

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

# Software GL when asked (the "safe graphics" boot entry, or the boot script's fallback).
grep -qw 'anarchia.softgl=1' /proc/cmdline 2>/dev/null && export LIBGL_ALWAYS_SOFTWARE=1
[ -n "${ANARCHIA_SOFTGL:-}" ] && export LIBGL_ALWAYS_SOFTWARE=1

# Live USB: no saved login (the stick is useless without the passphrase) and a multi-identity
# picker, each identity kept in its own folder so nothing is shared between them.
export ANARCHIA_LIVE=1
export ANARCHIA_KIOSK=1 ANARCHIA_NO_BROWSER=1 WEBKIT_DISABLE_DMABUF_RENDERER=1
# Keep Anarchia on screen; restart it if it ever exits.
while true; do
  /opt/anarchia/anarchia
  echo "anarchia exited: $? (restarting)"
  sleep 2
done
