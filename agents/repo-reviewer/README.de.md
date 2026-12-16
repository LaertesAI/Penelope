# repo-reviewer

Prüfer, der nur liest. Rolle `judge`: liest, sucht und führt Befehle aus, hat aber kein `write` und kein `edit` und keinen Bildschirm.

```bash
penelope agents add agents/repo-reviewer
penelope agents chat repo-reviewer "prüfe den letzten Commit"
```

- Budget 0,50 EUR, `verify` aus, kein Desktop, Mail aus.
- Geprüft von `cli/tests/samples_cli.rs`.
