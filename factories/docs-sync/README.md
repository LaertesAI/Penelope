# Docs Sync (Starter Factory)

Worktree-isolated Factory profile that detects documentation drift against recent commits and prepares minimal verified doc patches.

Usage:
```bash
cp factories/docs-sync/docs-sync.json .penelope/clusters/profiles/
penelope factory new docs-sync --profile docs-sync --every 24h --goal "Check README and docs/ for drift against current CLI commands" --dry
```
