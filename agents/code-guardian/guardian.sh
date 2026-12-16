#!/usr/bin/env bash
# Code Guardian: checks new commits of the watched GitHub repositories with the
# Penelope agent `code-guardian`, opens a pull request for small fixes and sends
# one Telegram message per checked repository.
#
# Settings (environment or $GUARDIAN_HOME/guardian.env):
#   GUARDIAN_REPOS          space-separated owner/name list
#   GUARDIAN_HOME           state, clones and logs (default ~/.penelope/guardian)
#   GUARDIAN_TELEGRAM_ENV   file with TELEGRAM_BOT_TOKEN and TELEGRAM_HOME_CHANNEL
#                           (default ~/.hermes/.env); only these two keys are read
#   GUARDIAN_MAX_COMMITS    newest commits reviewed per run (default 20)
#   GUARDIAN_DRY=1          review and report, but no push and no pull request
set -euo pipefail

GUARDIAN_HOME="${GUARDIAN_HOME:-$HOME/.penelope/guardian}"
mkdir -p "$GUARDIAN_HOME/state" "$GUARDIAN_HOME/repos" "$GUARDIAN_HOME/logs"
[ -f "$GUARDIAN_HOME/guardian.env" ] && . "$GUARDIAN_HOME/guardian.env"

GUARDIAN_REPOS="${GUARDIAN_REPOS:-LaertesAI/Penelope LaertesAI/Penelope-Desktop LaertesAI/server-infrastructure LaertesAI/web LaertesAI/Panto-Engine}"
GUARDIAN_TELEGRAM_ENV="${GUARDIAN_TELEGRAM_ENV:-$HOME/.hermes/.env}"
GUARDIAN_MAX_COMMITS="${GUARDIAN_MAX_COMMITS:-20}"
GUARDIAN_DRY="${GUARDIAN_DRY:-0}"
AGENT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BOT_NAME="Laertes Code Guardian"
LOG="$GUARDIAN_HOME/logs/$(date +%F).log"

log() { printf '%s %s\n' "$(date +%T)" "$*" >>"$LOG"; }

# One run at a time: a slow review must not overlap with the next timer tick.
exec 9>"$GUARDIAN_HOME/run.lock"
flock -n 9 || { log "previous run still active, skip"; exit 0; }

env_value() { # KEY FILE -> value of KEY=..., quotes removed; nothing else of the file is read
  [ -r "$2" ] || return 0
  sed -n "s/^$1=//p" "$2" | tail -n1 | sed -e 's/^["'\'']//' -e 's/["'\'']$//'
}
TG_TOKEN="${TELEGRAM_BOT_TOKEN:-$(env_value TELEGRAM_BOT_TOKEN "$GUARDIAN_TELEGRAM_ENV")}"
TG_CHAT="${TELEGRAM_HOME_CHANNEL:-$(env_value TELEGRAM_HOME_CHANNEL "$GUARDIAN_TELEGRAM_ENV")}"

telegram() { # TEXT
  if [ -z "$TG_TOKEN" ] || [ -z "$TG_CHAT" ]; then log "telegram not configured: $1"; return 0; fi
  # The token is part of the Bot API path; curl reads the URL from stdin so it never appears in ps.
  printf 'url = "https://api.telegram.org/bot%s/sendMessage"\n' "$TG_TOKEN" |
    curl -sS -m 20 -K - --data-urlencode "chat_id=$TG_CHAT" --data-urlencode "text=$1" \
      --data-urlencode "disable_web_page_preview=true" -o /dev/null -w '%{http_code}' |
    { read -r code; [ "$code" = 200 ] || log "telegram http $code"; }
}

gh_user_id="$(gh api user --jq .id)"
gh_login="$(gh api user --jq .login)"
BOT_EMAIL="${gh_user_id}+${gh_login}@users.noreply.github.com"

# Runs the tests that cover the changed files, outside the model: Penelope's taint gate keeps a model
# that has read commit text from starting runners on its own, so the script is the one that runs them.
run_tests() { # DIR -> 0 green, 1 red, 2 no runner found; output in $GUARDIAN_HOME/logs/tests-last.log
  local dir="$1" out="$GUARDIAN_HOME/logs/tests-last.log" crates="" f d
  : >"$out"
  if [ -n "${GUARDIAN_TEST_CMD:-}" ]; then (cd "$dir" && timeout 30m nice -n 15 bash -c "$GUARDIAN_TEST_CMD") >>"$out" 2>&1; return $?; fi
  if [ -f "$dir/Cargo.toml" ]; then
    for f in $(git -C "$dir" diff --name-only); do
      d="$(dirname "$f")"
      while [ "$d" != "." ] && [ ! -f "$dir/$d/Cargo.toml" ]; do d="$(dirname "$d")"; done
      [ -f "$dir/$d/Cargo.toml" ] && crates="$crates $(sed -n 's/^name *= *"\(.*\)"/\1/p' "$dir/$d/Cargo.toml" | head -n1)"
    done
    crates="$(tr ' ' '\n' <<<"$crates" | sort -u | grep . | sed 's/^/-p /' | tr '\n' ' ')"
    (cd "$dir" && CARGO_TARGET_DIR="$GUARDIAN_HOME/target/${dir##*/}" timeout 45m nice -n 15 cargo test -q -j 4 $crates) >>"$out" 2>&1
    return $?
  fi
  if [ -f "$dir/package.json" ] && grep -q '"test"' "$dir/package.json"; then
    (cd "$dir" && timeout 20m nice -n 15 npm test --silent) >>"$out" 2>&1; return $?
  fi
  if [ -f "$dir/pyproject.toml" ] || [ -d "$dir/tests" ]; then
    (cd "$dir" && timeout 20m nice -n 15 python3 -m pytest -q -x) >>"$out" 2>&1; return $?
  fi
  return 2
}

review_repo() { # owner/name
  local repo="$1" name="${1#*/}" state="$GUARDIAN_HOME/state/${1//\//__}"
  local branch head last dir range count
  branch="$(gh api "repos/$repo" --jq .default_branch)"
  head="$(gh api "repos/$repo/commits/$branch" --jq .sha)"
  [ -n "$branch" ] && [ -n "$head" ] || return 1
  last="$(cat "$state.sha" 2>/dev/null || true)"

  if [ -z "$last" ]; then
    echo "$head" >"$state.sha"
    log "$repo: watching from ${head:0:7}"
    telegram "🛡 Code Guardian beobachtet jetzt $repo ab ${head:0:7}."
    return 0
  fi
  [ "$last" = "$head" ] && { log "$repo: no new commit"; return 0; }

  dir="$GUARDIAN_HOME/repos/$name"
  if [ ! -d "$dir/.git" ]; then gh repo clone "$repo" "$dir" -- -q; fi
  git -C "$dir" fetch -q origin
  git -C "$dir" checkout -q -f -B "guardian/review" "origin/$branch"
  git -C "$dir" clean -q -fdx -e .penelope/ -e target/ -e node_modules/ -e .venv/

  # The last reviewed commit may be gone after a force push: then review the newest commits only.
  if git -C "$dir" merge-base --is-ancestor "$last" "$head" 2>/dev/null; then range="$last..$head"; else range="$head~1..$head"; fi
  # Skip commits the guardian wrote itself, so its own merged fixes do not start a new round.
  local commits
  commits="$(git -C "$dir" log --format='%H %an' "$range" | grep -v " $BOT_NAME\$" | head -n "$GUARDIAN_MAX_COMMITS" | cut -d' ' -f1)"
  count="$(printf '%s' "$commits" | grep -c . || true)"
  if [ "$count" = 0 ]; then echo "$head" >"$state.sha"; log "$repo: only guardian commits"; return 0; fi

  # Local Penelope settings for this throwaway clone: run and edit without questions, nothing tracked.
  mkdir -p "$dir/.penelope" "$dir/.guardian"
  grep -qx '.penelope/' "$dir/.git/info/exclude" 2>/dev/null || printf '.penelope/\n.guardian/\n' >>"$dir/.git/info/exclude"
  [ -f "$dir/.penelope/config.json" ] || printf '{"run_policy":"all","edit_policy":"all","sandbox":"off"}\n' >"$dir/.penelope/config.json"
  rm -f "$dir/.guardian/report.json"
  (cd "$dir" && penelope agents list 2>/dev/null | grep -q '^code-guardian ') ||
    (cd "$dir" && penelope agents add "$AGENT_DIR" >>"$LOG" 2>&1)

  local list prompt
  # shellcheck disable=SC2086
  list="$(git -C "$dir" log --no-walk=unsorted --format='- %h %an: %s' $commits)"
  prompt="Repository $repo, Branch $branch. Prüfe diese $count Commits (git show HASH):
$list

Regeln:
1. Suche echte Fehler in den geänderten Zeilen und ihrem direkten Umfeld: Absturz, falsche Logik, Sicherheitslücke, kaputter Test, Doku widerspricht Code.
2. Behebe nur kleine, sichere Fehler: höchstens 30 geänderte Zeilen je Fix, keine öffentliche API ändern. Triangle Protocol (core/src/triangle), Projekt-Graphen, Subgraphen und Sparmechanismen nur bei Absturz, Datenverlust oder Sicherheitslücke anfassen.
3. Führe nach jedem Fix die passenden Tests aus (gezielt, nicht die ganze Suite).
4. Kein git commit, push, stash, checkout oder reset. Das Skript übernimmt Commit und Pull Request.
5. Schreibe zum Schluss .guardian/report.json: {\"findings\":[{\"severity\":\"high|medium|low\",\"file\":\"pfad\",\"line\":1,\"summary\":\"ein Satz\",\"fixed\":true}],\"tests\":\"welcher Test, Ergebnis\"}. Keine Funde: leere Liste."

  log "$repo: review $count commits $range"
  local rc=0
  (cd "$dir" && timeout 40m nice -n 10 penelope agents chat code-guardian "$prompt") >>"$LOG" 2>&1 || rc=$?
  if [ "$rc" != 0 ] || [ ! -s "$dir/.guardian/report.json" ]; then
    local fails; fails=$(( $(cat "$state.fail" 2>/dev/null || echo 0) + 1 )); echo "$fails" >"$state.fail"
    log "$repo: review failed rc=$rc fails=$fails"
    [ "$fails" = 1 ] && telegram "⚠️ Code Guardian: Prüfung von $repo ($range) fehlgeschlagen (Code $rc). Log: $LOG"
    return 0
  fi
  rm -f "$state.fail"

  local summary nfind nfixed pr=""
  summary="$(python3 -I - "$dir/.guardian/report.json" <<'PY'
import json, sys
try:
    r = json.load(open(sys.argv[1]))
except Exception as e:
    print(f"0\t0\tBericht unlesbar: {e}"); sys.exit()
f = r.get("findings") or []
fixed = sum(1 for x in f if x.get("fixed"))
rank = {"high": 0, "medium": 1, "low": 2}
lines = []
for x in sorted(f, key=lambda x: rank.get(x.get("severity"), 3))[:8]:
    mark = "✅" if x.get("fixed") else "❗"
    lines.append(f"{mark} [{x.get('severity','?')}] {x.get('file','?')}:{x.get('line','?')} {x.get('summary','')}"[:700])
print(f"{len(f)}\t{fixed}\t" + "\\n".join(lines))
PY
)"
  nfind="$(cut -f1 <<<"$summary")"; nfixed="$(cut -f2 <<<"$summary")"
  local details; details="$(cut -f3- <<<"$summary" | sed 's/\\n/\n/g')"

  local tests="keine Änderung, keine Tests nötig"
  if [ -n "$(git -C "$dir" status --porcelain)" ]; then
    local trc=0; run_tests "$dir" || trc=$?
    case "$trc" in
      0) tests="grün ($(grep -E 'test result|passed|ok' "$GUARDIAN_HOME/logs/tests-last.log" | tail -n1 | cut -c1-120))" ;;
      2) tests="kein Test-Runner gefunden, Fix ungetestet" ;;
      *) tests="ROT (Code $trc), Fix verworfen"
         log "$repo: tests red, discarding fix"; cp "$GUARDIAN_HOME/logs/tests-last.log" "$GUARDIAN_HOME/logs/tests-red-${head:0:7}.log"
         git -C "$dir" checkout -q -- . && git -C "$dir" clean -q -fd -e .penelope/ -e .guardian/ ;;
    esac
  fi
  if [ -n "$(git -C "$dir" status --porcelain)" ] && [ "$GUARDIAN_DRY" != 1 ]; then
    local fixbranch="guardian/${head:0:7}"
    git -C "$dir" checkout -q -B "$fixbranch"
    git -C "$dir" add -A
    git -C "$dir" -c user.name="$BOT_NAME" -c user.email="$BOT_EMAIL" commit -q \
      -m "guardian: $nfixed Fix(es) für ${range:0:7}..${head:0:7}" -m "$details"
    git -C "$dir" push -q -f origin "$fixbranch" 2>>"$LOG"
    pr="$(gh pr list -R "$repo" --head "$fixbranch" --json url --jq '.[0].url' 2>/dev/null || true)"
    [ -n "$pr" ] || pr="$(gh pr create -R "$repo" --base "$branch" --head "$fixbranch" \
      --title "guardian: $nfixed Fix(es) aus der Prüfung bis ${head:0:7}" \
      --body "$(printf 'Automatische Prüfung von %s Commits (%s).\n\n%s\n\nTests (vom Guardian-Skript ausgeführt): %s\n' "$count" "$range" "$details" "$tests")" 2>>"$LOG" || true)"
  fi

  echo "$head" >"$state.sha"
  log "$repo: $nfind findings, $nfixed fixed ${pr:+pr $pr}"
  local msg="🛡 Code Guardian · $repo
$count Commit(s) ${range:0:7}..${head:0:7}: $nfind Fund(e), $nfixed behoben. Tests: $tests"
  [ -n "$details" ] && msg="$msg
$details"
  [ -n "$pr" ] && msg="$msg
PR: $pr"
  telegram "$msg"
}

for repo in $GUARDIAN_REPOS; do
  review_repo "$repo" || { log "$repo: error $?"; telegram "⚠️ Code Guardian: Fehler bei $repo, siehe $LOG"; }
done
