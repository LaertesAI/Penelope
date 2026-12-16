#!/usr/bin/env bash
# penelope-telegram "TEXT" (or text on stdin): sends one message to the owner's Telegram chat.
# Reads only TELEGRAM_BOT_TOKEN and TELEGRAM_HOME_CHANNEL from the environment or from
# $PENELOPE_TELEGRAM_ENV (default ~/.hermes/.env). Text is cut at 4000 characters.
set -euo pipefail
envf="${PENELOPE_TELEGRAM_ENV:-$HOME/.hermes/.env}"
val() { [ -r "$envf" ] && sed -n "s/^$1=//p" "$envf" | tail -n1 | sed -e 's/^["'\'']//' -e 's/["'\'']$//'; }
token="${TELEGRAM_BOT_TOKEN:-$(val TELEGRAM_BOT_TOKEN || true)}"
chat="${TELEGRAM_HOME_CHANNEL:-$(val TELEGRAM_HOME_CHANNEL || true)}"
[ -n "$token" ] && [ -n "$chat" ] || { echo "telegram not configured ($envf)" >&2; exit 2; }
text="${1:-$(cat)}"
code=$(printf 'url = "https://api.telegram.org/bot%s/sendMessage"\n' "$token" |
  curl -sS -m 20 -K - --data-urlencode "chat_id=$chat" --data-urlencode "text=${text:0:4000}" \
    --data-urlencode "disable_web_page_preview=true" -o /dev/null -w '%{http_code}')
[ "$code" = 200 ] && echo "sent" || { echo "telegram http $code" >&2; exit 1; }
