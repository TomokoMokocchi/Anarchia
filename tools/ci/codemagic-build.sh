#!/usr/bin/env bash
# Trigger a Codemagic build from the terminal (no dashboard) and optionally watch it.
#
#   tools/ci/codemagic-build.sh                   # ios-app on main
#   tools/ci/codemagic-build.sh --watch           # + poll status until it finishes
#   tools/ci/codemagic-build.sh mac-app --watch   # a different workflow
#   tools/ci/codemagic-build.sh ios-app dev       # a different branch
#
# Codemagic builds the branch's LATEST PUSHED commit on GitHub, so push first.
# Token: $CODEMAGIC_API_TOKEN, else ~/Documents/Secrets/codemagic_token.txt (never commit it).
set -euo pipefail

WORKFLOW="ios-app"; BRANCH="main"; WATCH=0; POS=0
for a in "$@"; do
  case "$a" in
    --watch) WATCH=1 ;;
    -*) echo "unknown flag $a" >&2; exit 2 ;;
    *) POS=$((POS+1)); if [ "$POS" = "1" ]; then WORKFLOW="$a"; else BRANCH="$a"; fi ;;
  esac
done

APP_ID="${CODEMAGIC_APP_ID:-6b10e5ec99e643e8212b8dd6}"
TOKEN_FILE="${CODEMAGIC_TOKEN_FILE:-$HOME/Documents/Secrets/codemagic_token.txt}"
TOKEN="${CODEMAGIC_API_TOKEN:-}"
if [ -z "$TOKEN" ] && [ -f "$TOKEN_FILE" ]; then TOKEN="$(tr -d '[:space:]' < "$TOKEN_FILE")"; fi
if [ -z "$TOKEN" ]; then echo "No Codemagic API token. Set CODEMAGIC_API_TOKEN or put it in $TOKEN_FILE" >&2; exit 1; fi

PY=python3; command -v "$PY" >/dev/null 2>&1 || PY=python
jqget() { "$PY" -c "import sys,json; print(json.load(sys.stdin)$1)" 2>/dev/null; }

echo "Starting Codemagic build: workflow=$WORKFLOW branch=$BRANCH"
RESP="$(curl -fsS -X POST https://api.codemagic.io/builds \
  -H "x-auth-token: $TOKEN" -H "Content-Type: application/json" \
  -d "{\"appId\":\"$APP_ID\",\"workflowId\":\"$WORKFLOW\",\"branch\":\"$BRANCH\"}")" || {
    echo "Trigger failed. Check the token, that workflow '$WORKFLOW' exists in codemagic.yaml, and that the branch is pushed." >&2; exit 1; }
BUILD_ID="$(printf '%s' "$RESP" | jqget "['buildId']")"
URL="https://codemagic.io/app/$APP_ID/build/$BUILD_ID"
echo "Build started: $BUILD_ID"
echo "Logs / artifacts: $URL"
[ "$WATCH" = "1" ] || exit 0

echo "Watching (Ctrl+C to stop watching; the build keeps running)..."
while :; do
  sleep 20
  B="$(curl -fsS https://api.codemagic.io/builds/"$BUILD_ID" -H "x-auth-token: $TOKEN")" || { echo "  (status check failed, retrying)"; continue; }
  STATUS="$(printf '%s' "$B" | jqget "['build']['status']")"
  echo "  $(date +%H:%M:%S)  $STATUS"
  case "$STATUS" in
    finished) echo; echo "BUILD PASSED. Artifacts: $URL"; break ;;
    failed|canceled|timeout|skipped) echo; echo "BUILD ${STATUS} — open the log: $URL"; break ;;
  esac
done
