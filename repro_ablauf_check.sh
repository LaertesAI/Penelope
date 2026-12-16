#!/bin/sh
# Reproduction for the Ablauf 1-6 plan: every package must exist in the code.
# Fails on the original tree (no waves/failover/isolated/repomap/runs), passes after the fix.
fail=0
need() {
  if grep -rq "$1" core/src/ cli/src/ 2>/dev/null; then
    echo "ok: $2"
  else
    echo "MISSING: $2"
    fail=1
  fi
}
need "pub fn waves" "B11 DAG scheduler waves()"
need "fallbacks_of" "B12 model fallback settings"
need "turn_once_with_failover" "B12 failover wrapper on the turn"
need "mcp_add_full" "B19 mcp add --url/--env/--cwd"
need "verify.*--all" "B16 auth verify --all"
need "remove_full" "B15 plugin remove --delete"
need "pr_create_full" "B30 pr_create --push"
need "pub mod isolated" "Ablauf 1 isolated turn module"
need "pub mod repomap" "Ablauf 5 repo map module"
need "pub mod runs" "Ablauf 2 runs overview"
need "approvals.jsonl" "Ablauf 3 approval audit log"
need "typescript-language-server" "Ablauf 5 multi-LSP table"
exit $fail
