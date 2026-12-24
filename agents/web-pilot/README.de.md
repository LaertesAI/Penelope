# web-pilot

Browser-Blob für Webseiten-Workflows über ScreenCodec (eingebautes persistentes Profil oder per Loopback verbundener Chrome-Tab) anhand von Markdown-Playbooks aus `~/.penelope/vault/sites/*.md`. Rolle `lead`, Tagesbudget (`1,0 EUR/Tag`), erlaubte App `browser_sandbox`, Mail aus.

Das Browserfenster ist sichtbar, wenn der Agent `vault_sites` hat, `browser_mode` `embedded` ist und ein Bildschirm da ist, damit du dich selbst anmelden kannst. `"browser_show": false` in der Agent-Datei lässt es unsichtbar.

```bash
penelope agents add agents/web-pilot --desktop --vault   # fragt den virtuellen Desktop an (Kapazitätstest entscheidet) und erlaubt die vault_sites der Datei
penelope vault add x-renelaertes --url https://x.com --username @renelaertes
penelope agents chat web-pilot "Erstelle einen X-Post-Entwurf mit dem letzten Benchmark aus docs/bench/"
```

- Liest Seiten-Regeln und `vault:<slug>.<field>`-Referenzen über `vault_list` / `vault_read` / `vault_note`. Sieht niemals Klartext-Passwörter; `fill_secret` injiziert Zugangsdaten lokal erst nach Origin-Binding-Prüfung und ausdrücklicher Freigabe.
- Stoppt vor jeder öffentlichen Commit-Aktion (Post, Reply, Send, Save, Delete, Submit, Follow, Pay) und fordert eine Freigabe über `SDL_MCP_CONFIRM_DIR` an.
- Meldet bei Login-Wall, 2FA, CAPTCHA oder Zahlungsseite `WAITING_FOR_HUMAN` — umgeht sie niemals.
- Bilder für Uploads liegen unter `.penelope/agents/web-pilot/uploads/` (nur einzelne Dateinamen ohne Pfad-Traversal).
