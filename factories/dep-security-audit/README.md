# Dependency Security Audit (Starter Factory)

Read-only scheduled Factory profile that checks project manifests and lockfiles for vulnerable or stale dependencies.

Usage:
```bash
cp factories/dep-security-audit/dep-security-audit.json .penelope/clusters/profiles/
penelope factory new dep-audit --profile dep-security-audit --every 24h --goal "Audit dependencies for security advisories" --dry
```
