# PR Triage Reviewer (Starter Factory)

Read-only Factory profile that reviews diffs and PRs for blast radius, missing tests, and merge readiness.

Usage:
```bash
cp factories/pr-triage-reviewer/pr-triage-reviewer.json .penelope/clusters/profiles/
penelope factory new pr-triage --profile pr-triage-reviewer --every 6h --goal "Summarize recent git diffs and open PR risks" --dry
```
