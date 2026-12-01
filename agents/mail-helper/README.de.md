# mail-helper

Entwirft Antworten. `mail_access` ist `ask`: Der Agent fragt die Person, bevor er das Mailprogramm öffnet. Eine Datei kann `allow` nicht setzen; nur die Person, in der Desktop-App oder der Terminal-Oberfläche.

```bash
penelope agents add agents/mail-helper
penelope agents chat mail-helper "entwirf eine höfliche Absage an die Einladung von Anna"
```

- Rolle `lead`, Budget 0,50 EUR, kein Desktop.
- Geprüft von `cli/tests/samples_cli.rs`.
