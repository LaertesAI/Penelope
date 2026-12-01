# repo-reviewer

Read-only reviewer. Role `judge`: it reads, greps and runs commands, but has no `write` or `edit` tool and no screen.

```bash
penelope agents add agents/repo-reviewer
penelope agents chat repo-reviewer "review the last commit"
```

- Budget 0.50 EUR, `verify` off, no desktop, mail off.
- Checked by `cli/tests/samples_cli.rs`.

Deutsch: siehe [README.de.md](README.de.md).
