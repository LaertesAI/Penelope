#!/usr/bin/env bash
# Installs Argos: the runner script, the Blob definition and three systemd user units (Linux).
# The path unit starts Argos as soon as /error writes a report; the timer is the fallback every 15 minutes.
set -euo pipefail
src="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
dst="$HOME/.local/share/penelope/argos"
mkdir -p "$dst" "$HOME/.config/systemd/user" "$HOME/.penelope/bugs"
install -m 755 "$src/argos.sh" "$dst/argos.sh"
install -m 644 "$src/agent.json" "$dst/agent.json"
install -m 644 "$src/argos.service" "$src/argos.path" "$src/argos.timer" "$HOME/.config/systemd/user/"
systemctl --user daemon-reload
systemctl --user enable --now argos.path argos.timer
systemctl --user list-timers argos.timer --no-pager
