#!/bin/sh
# Anarchia live OS: a tiny WiFi picker shown once at boot, before Anarchia starts.
# Uses NetworkManager (nmcli) to scan/connect and zenity for the UI. If the machine is
# already online (wired, or a remembered WiFi reconnected), it exits immediately.
#
# Saved connections live in /etc/NetworkManager/system-connections, which the live OS keeps
# on the persistence volume, so a network picked once is remembered on the next boot.
set -u
export DISPLAY="${DISPLAY:-:0}"

online() { nmcli -t -f STATE general 2>/dev/null | grep -q '^connected'; }

# Already connected (wired or remembered WiFi)? Nothing to do — ethernet just works.
if online; then exit 0; fi

# Some laptops boot with WiFi soft/hard-blocked; clear it so the adapter shows up.
rfkill unblock all 2>/dev/null || true
nmcli radio wifi on 2>/dev/null || true
# Give NetworkManager a moment to enumerate the (now-unblocked) radio.
sleep 1

# No WiFi radio at all (desktop on ethernet): give wired DHCP a few seconds, then move on.
if ! nmcli -t -f TYPE device 2>/dev/null | grep -q '^wifi'; then
  i=0; while [ "$i" -lt 10 ]; do online && exit 0; i=$((i+1)); sleep 1; done
  exit 0
fi

# ASCII labels (the live image's /bin/sh is dash; its printf has no \u escapes).
RESCAN=">> Rescan"
SKIP=">> Skip (stay offline for now)"
TAB=$(printf '\t')

while true; do
  nmcli dev wifi rescan 2>/dev/null || true
  # One row per SSID (strongest signal wins), newline-separated: SSID \t signal \t security.
  NETS=$(nmcli -t -f SSID,SIGNAL,SECURITY dev wifi list 2>/dev/null \
    | awk -F: 'length($1){printf "%s\t%s%%\t%s\n",$1,$2,($3==""?"open":$3)}' \
    | sort -t"$TAB" -k2 -rn | awk -F"$TAB" '!seen[$1]++')

  # Prepend control rows so a normal list selection drives everything (no fragile exit codes).
  ROWS=$(printf '%s\t\t\n%s\t\t\n%s' "$RESCAN" "$SKIP" "$NETS")

  CHOICE=$(printf '%s\n' "$ROWS" | zenity --list \
    --title="Anarchia — Connect to WiFi" \
    --text="Pick a network, or Skip to continue offline (Anarchia needs internet for Tor):" \
    --column="Network" --column="Signal" --column="Security" \
    --width=520 --height=460 --hide-header 2>/dev/null)
  rc=$?

  # Cancel / closed window -> continue offline.
  [ "$rc" -ne 0 ] && exit 0
  [ -z "$CHOICE" ] && exit 0
  case "$CHOICE" in
    *Rescan*) continue ;;
    *Skip*) exit 0 ;;
  esac

  SSID="$CHOICE"
  # Does this network need a password?
  SEC=$(printf '%s\n' "$NETS" | awk -F"$TAB" -v s="$SSID" '$1==s{print $3; exit}')
  PW=""
  if [ "$SEC" != "open" ] && [ -n "$SEC" ]; then
    PW=$(zenity --password --title="WiFi password for \"$SSID\"" 2>/dev/null) || continue
  fi

  # Connect (with a visible progress pulse that closes when nmcli returns).
  if [ -n "$PW" ]; then
    nmcli dev wifi connect "$SSID" password "$PW"
  else
    nmcli dev wifi connect "$SSID"
  fi 2>/tmp/wifi.err | zenity --progress --pulsate --auto-close --no-cancel \
    --title="Connecting" --text="Connecting to \"$SSID\"..." 2>/dev/null

  if online; then
    exit 0
  fi
  zenity --error --title="Couldn't connect" \
    --text="Could not connect to \"$SSID\".\n\n$(tail -n1 /tmp/wifi.err 2>/dev/null)" 2>/dev/null || true
done
