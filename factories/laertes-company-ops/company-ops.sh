#!/usr/bin/env bash
# Laertes Company Ops: weekday morning report to Telegram.
# 1. The script collects raw data (pull requests, security alerts, machine and container health).
# 2. Penelope writes the report from that file; it only reads, so the taint gate has nothing to refuse.
# 3. The script sends the report with penelope-telegram.
# Penelope's factory scouts may only run safe-list commands, and after reading outside data the gate
# refuses a network send; collecting and sending therefore stay in this script.
set -euo pipefail
OWNER="${OPS_OWNER:-LaertesAI}"
HOME_DIR="${OPS_HOME:-$HOME/.penelope/company-ops}"
mkdir -p "$HOME_DIR"
raw="$HOME_DIR/raw-$(date +%F).md"
exec 9>"$HOME_DIR/run.lock"; flock -n 9 || exit 0

{
  echo "# Rohdaten $(date '+%F %H:%M')"
  echo; echo "## Offene Pull Requests"
  gh search prs --owner "$OWNER" --state open --limit 50 \
    --json repository,number,title,author,createdAt,isDraft \
    --jq '.[] | "- \(.repository.name)#\(.number) \(.title) | von \(.author.login) | seit \(.createdAt[0:10])\(if .isDraft then " | Entwurf" else "" end)"' || echo "- gh search fehlgeschlagen"
  echo; echo "## Sicherheitswarnungen (offen)"
  for r in $(gh repo list "$OWNER" --limit 50 --json name --jq '.[].name'); do
    d=$(gh api "repos/$OWNER/$r/dependabot/alerts?state=open&per_page=100" --jq 'length' 2>/dev/null || echo aus)
    s=$(gh api "repos/$OWNER/$r/secret-scanning/alerts?state=open&per_page=100" --jq 'length' 2>/dev/null || echo aus)
    echo "- $r: Dependabot $d, Secret-Scanning $s"
  done
  echo; echo "## Rechner"
  echo '```'; uptime; free -h; df -h /home | tail -n1; echo '```'
  echo; echo "## Container mit Neustarts oder Neustart-Schleife"
  if command -v docker >/dev/null; then
    ids=$(docker ps -aq)
    [ -n "$ids" ] && docker inspect -f '{{.Name}} restarts={{.RestartCount}} status={{.State.Status}}' $ids |
      awk '{split($2,a,"="); if (a[2]+0>5 || $3 ~ /restarting/) print "- " $0}' || true
  fi
  echo; echo "## Timer"
  systemctl --user list-timers --all --no-pager | grep -E 'code-guardian|penelope|company-ops' || echo "- keine"
} >"$raw" 2>&1

prompt="Lies die Datei $raw. Schreibe daraus den Laertes Morgenbericht auf Deutsch, höchstens 25 Zeilen, nur Fakten aus der Datei:
Zeile 1: 'Laertes Morgenbericht $(date +%d.%m.)'.
Dann drei Blöcke: PRs (Anzahl, PRs älter als 3 Tage zuerst, Guardian-PRs markieren), Sicherheit (nur Repos mit einer Zahl größer 0; 'aus' heißt Funktion abgeschaltet und ist keine Warnung, nenne die Anzahl abgeschalteter Repos in einem Satz), Rechner (Last, Swap in Prozent, Platte, Container mit Neustarts).
Am Ende eine Zeile 'Heute zuerst:' mit dem einen wichtigsten Punkt. Gib nur den Bericht aus, ohne Einleitung."
report="$(cd "$HOME_DIR" && timeout 10m nice -n 10 penelope ask -q "$prompt" 2>>"$HOME_DIR/errors.log" || true)"
[ -n "$report" ] || report="Laertes Morgenbericht $(date +%d.%m.): Penelope hat keinen Bericht geschrieben. Rohdaten: $raw"
printf '%s\n' "$report" >"$HOME_DIR/report-$(date +%F).md"
penelope-telegram "$report"
find "$HOME_DIR" -name 'raw-*.md' -mtime +14 -delete
