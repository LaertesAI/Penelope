#!/usr/bin/env bash
# Installs the Code Guardian as a systemd user timer (Linux).
set -euo pipefail
src="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
dst="$HOME/.local/share/penelope/code-guardian"
mkdir -p "$dst" "$HOME/.config/systemd/user"
install -m 755 "$src/guardian.sh" "$dst/guardian.sh"
install -m 644 "$src/agent.json" "$dst/agent.json"
install -m 644 "$src/code-guardian.service" "$src/code-guardian.timer" "$HOME/.config/systemd/user/"
systemctl --user daemon-reload
systemctl --user enable --now code-guardian.timer
systemctl --user list-timers code-guardian.timer --no-pager
