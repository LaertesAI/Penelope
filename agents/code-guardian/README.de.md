# code-guardian

**Abgelöst:** Penelope hat den Code Guardian jetzt als Blob-Aufgabe (docs/BLOBS.md). Er läuft nur, solange Penelope offen ist oder der Blob dauerhaft läuft. Skript und Timer hier sind der alte Weg.

Blob, der jeden neuen Commit der beobachteten Repositories prüft, kleine und sichere Fehler im eigenen Branch behebt, einen Pull Request öffnet und pro Repository eine Telegram-Nachricht schickt.

```bash
agents/code-guardian/install.sh          # systemd-Timer, alle 20 Minuten
systemctl --user start code-guardian     # sofort ein Lauf
tail -f ~/.penelope/guardian/logs/$(date +%F).log
```

- Erster Lauf merkt sich nur den Stand; danach werden höchstens 20 neue Commits je Repository geprüft.
- Das Skript führt die Tests selbst aus. Rote Tests verwerfen den Fix, nur grüne Fixes kommen als PR.
- Kein automatischer Merge. Höchstens 30 geänderte Zeilen je Fix.
- Triangle Protocol, Projekt-Graphen und Sparmechanismen nur bei Absturz, Datenverlust oder Sicherheitslücke.
- Einstellungen in `~/.penelope/guardian/guardian.env`, Telegram aus `~/.hermes/.env` (nur Token und Chat-ID).
