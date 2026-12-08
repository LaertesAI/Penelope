# Nightly Test Fix (Starter Factory)

Worktree-isolated Factory profile that runs project tests on a schedule, diagnoses regressions, and prepares a judge-verified patch without touching the live working tree.

Usage:
```bash
cp factories/nightly-test-fix/nightly-test-fix.json .penelope/clusters/profiles/
penelope factory new nightly-fix --profile nightly-test-fix --at 03:00 --goal "Run test suite and fix failing unit tests in worktree" --dry
```
