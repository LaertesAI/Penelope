# DSGVO Repo Scanner (Starter Factory)

Read-only Factory profile that checks a repository for leaked secrets, plain-HTTP endpoints, and unmasked PII without exposing sensitive payloads.

Usage:
```bash
cp factories/dsgvo-repo-scanner/dsgvo-repo-scanner.json .penelope/clusters/profiles/
penelope factory new dsgvo-scan --profile dsgvo-repo-scanner --every 24h --goal "Scan repository for PII and secret leaks" --dry
```
