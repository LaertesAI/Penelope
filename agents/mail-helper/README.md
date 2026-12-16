# mail-helper

Drafts replies. `mail_access` is `ask`: the agent asks the person before it opens the mail client. A file cannot set `allow`; only the person does, in the desktop app or the terminal interface.

```bash
penelope agents add agents/mail-helper
penelope agents chat mail-helper "draft a polite no to the invitation from Anna"
```

- Role `lead`, budget 0.50 EUR, no desktop.
- Checked by `cli/tests/samples_cli.rs`.

Deutsch: siehe [README.de.md](README.de.md).
