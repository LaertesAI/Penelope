# argos

Blob, der gemeldete Fehler im Harness behebt, während du weiterarbeitest. Benannt nach dem Hund, der Odysseus erkannte.

```bash
penelope error "Der Senden-Knopf im Blob-Chat reagiert nicht"   # oder /error ... in der App und im Terminal
penelope error list                                            # Zustand und PR jeder Meldung
agents/argos/install.sh                                        # Skript, Blob und systemd-Units
tail -f ~/.penelope/argos/logs/$(date +%F).log
```

- `/error TEXT` legt `~/.penelope/bugs/<id>.json` an: Text, Quelle und maskierter Kontext (Ansicht, Sitzung, letzte Oberflächenfehler).
- Penelope Desktop meldet eigene Skriptfehler selbst. So eine Meldung wartet im Zustand `watch` und startet erst beim zweiten Auftreten einen Lauf.
- `argos.path` startet Argos, sobald eine Meldung erscheint. `argos.timer` läuft alle 15 Minuten als Rückfall.
- Argos arbeitet in frischen Worktrees von Penelope und Penelope Desktop auf Zweig `argos/<id>`.
- Das Skript führt die Tests selbst aus. Rote Tests verwerfen den Fix, grüne Fixes kommen als PR. Kein automatischer Merge.
- Die Meldung bekommt `fixed`, `no_fix` oder `failed` mit PR und Zusammenfassung. Penelope Desktop zeigt das Ergebnis im Chat.
- Automatische Meldungen starten höchstens 2 Läufe je Stunde (`ARGOS_AUTO_PER_HOUR`). Einstellungen in `~/.penelope/argos/argos.env`.
