#!/usr/bin/env bash
set -euo pipefail

export DISPLAY="${DISPLAY:-:99}"
export PENELOPE_ROOT="${PENELOPE_ROOT:-/var/lib/penelope/.penelope}"
# Enforce PII redaction, Privacy Shield & Safety Gate on every cloud worker
export PENELOPE_PRIVACY_SHIELD=1
export PENELOPE_PII_REDACT=1
export PENELOPE_SAFETY_GATE=strict

mkdir -p "${PENELOPE_ROOT}/apps" "${PENELOPE_ROOT}/agents/desktops"

# 1. Start headless virtual desktop (Xvfb) for hosted agents & ScreenCodec
Xvfb "${DISPLAY}" -screen 0 1440x900x24 -nolisten tcp &
XVFB_PID=$!

# 2. Start lightweight local Apps static server (behind reverse proxy / auth tunnel)
python3 -m http.server 8090 --bind 0.0.0.0 --directory "${PENELOPE_ROOT}/apps" >/tmp/penelope-apps.log 2>&1 &
APPS_PID=$!

cleanup() {
  kill "${APPS_PID}" "${XVFB_PID}" 2>/dev/null || true
}
trap cleanup EXIT INT TERM

echo "Penelope Worker bereit (DISPLAY=${DISPLAY}, Apps Port 8090, Control=${LAERTES_CONTROL_URL:-default})"
exec /usr/local/bin/penelope cloud agent
