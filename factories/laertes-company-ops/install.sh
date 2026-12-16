#!/usr/bin/env bash
# Installs the morning report as a systemd user timer (Linux) and the penelope-telegram helper.
set -euo pipefail
src="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
dst="$HOME/.local/share/penelope/company-ops"
mkdir -p "$dst" "$HOME/.config/systemd/user" "$HOME/.local/bin"
install -m 755 "$src/company-ops.sh" "$dst/company-ops.sh"
install -m 755 "$src/telegram-notify.sh" "$HOME/.local/bin/penelope-telegram"
install -m 644 "$src/company-ops.service" "$src/company-ops.timer" "$HOME/.config/systemd/user/"
systemctl --user daemon-reload
systemctl --user enable --now company-ops.timer
systemctl --user list-timers company-ops.timer --no-pager
