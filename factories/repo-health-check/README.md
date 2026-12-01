# Repo Health Check (Penelope Test Factory)

A read-only scheduled Factory profile that inspects repository state on a schedule.

Test it (dry run):
```bash
cp factories/repo-health-check/repo-health-check.json .penelope/clusters/profiles/
penelope factory new repo-health --profile repo-health-check --every 24h --goal "Summarize git status and recent commits" --dry
```
