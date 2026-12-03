#!/bin/sh
# Start the X kiosk on tty1, with automatic fallbacks so a fussy GPU still gets a screen instead of
# dumping the user at a prompt. Progress/errors go to the screen AND the serial port (ttyS0), so a
# failed boot is debuggable. Run from the anarchia user's ~/.bash_profile on tty1.

log() {
  echo "[anarchia-boot] $*"
  echo "[anarchia-boot] $*" >/dev/ttyS0 2>/dev/null || true
}
# startx runs the X server + our session; it only returns if X fails to start or the session ends.
run_x() { startx /usr/local/bin/anarchia-xsession -- vt1 -keeptty -nolisten tcp "$@" ; }

log "attempt 1/3: auto graphics (kernel modesetting)"
run_x >/tmp/startx.1.log 2>&1
log "X attempt 1 returned $? — trying a fallback"

log "attempt 2/3: software OpenGL"
ANARCHIA_SOFTGL=1 run_x >/tmp/startx.2.log 2>&1
log "X attempt 2 returned $? — trying a fallback"

log "attempt 3/3: fbdev/vesa + software OpenGL"
ANARCHIA_SOFTGL=1 run_x -config anarchia-fbdev.conf >/tmp/startx.3.log 2>&1
log "X attempt 3 returned $?"

log "X could not start after 3 attempts. Logs below, then a shell on tty1."
for f in /tmp/startx.1.log /tmp/startx.2.log /tmp/startx.3.log; do
  [ -f "$f" ] || continue
  echo "==== $f (last 40 lines) ===="
  echo "==== $f (last 40 lines) ====" >/dev/ttyS0 2>/dev/null || true
  tail -n 40 "$f"
  tail -n 40 "$f" >/dev/ttyS0 2>/dev/null || true
done
echo "Try rebooting and choosing 'Anarchia (safe graphics)'. You are logged in as 'anarchia'."
exec /bin/bash
