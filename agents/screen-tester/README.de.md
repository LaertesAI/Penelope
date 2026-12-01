# screen-tester

Testagent mit eigenem virtuellem Desktop. Rolle `lead`, erlaubte App `browser_sandbox`, Mail aus.

```bash
penelope agents add agents/screen-tester --desktop   # fragt den Desktop an; der Kapazitätstest dieses PCs entscheidet
penelope agents chat screen-tester "öffne http://localhost:8000 und klicke jeden Knopf"
```

- Der Desktop braucht Xvfb oder ein anderes Backend (`penelope agents capacity`). Ohne Backend wird der Agent gespeichert und die Antwort sagt es. `penelope agents desktop screen-tester on` versucht es erneut.
- Ein Agent mit virtuellem Desktop bekommt die Werkzeuge `screen` und `cursor`, egal welche Rolle er hat, mit einem API-Modell und mit dem claude-Befehl.
- Ohne `--desktop` wird der Agent gespeichert und der Desktop bleibt aus; die Bildschirm-Werkzeuge brauchen den Desktop oder `screen` in `agents.tools` deiner eigenen `~/.penelope/config.json`.
- Geprüft von `cli/tests/samples_cli.rs`.
