#!/bin/sh
# The graphical session started by startx (via anarchia-boot). Brings up a kiosk WM, runs the WiFi
# picker, then keeps Anarchia on screen. Everything is logged to /tmp/session.log and the serial port.
exec >>/tmp/session.log 2>&1
set -x

xset s off -dpms 2>/dev/null || true
# Match the screen's preferred mode, and keep matching if the display changes/hotplugs.
out() { xrandr 2>/dev/null | awk '/ connected/{print $1; exit}'; }
xrandr --output "$(out)" --auto 2>/dev/null || true
(while sleep 3; do xrandr --output "$(out)" --auto >/dev/null 2>&1; done) &

# Kiosk WM: Anarchia stays full screen and keeps keyboard focus.
matchbox-window-manager -use_titlebar no -use_cursor yes &
sleep 1

# Get online first (skipped if already connected). Never fatal.
anarchia-wifi || true

# Software GL when asked (the "safe graphics" boot entry, or the boot script's fallback).
grep -qw 'anarchia.softgl=1' /proc/cmdline 2>/dev/null && export LIBGL_ALWAYS_SOFTWARE=1
[ -n "${ANARCHIA_SOFTGL:-}" ] && export LIBGL_ALWAYS_SOFTWARE=1

export ANARCHIA_KIOSK=1 ANARCHIA_NO_BROWSER=1 WEBKIT_DISABLE_DMABUF_RENDERER=1
# Keep Anarchia on screen; restart it if it ever exits.
while true; do
  /opt/anarchia/anarchia
  echo "anarchia exited: $? (restarting)"
  sleep 2
done
