# web-pilot

Browser-driving Blob that operates websites through ScreenCodec (persistent embedded profile or loopback-attached Chrome tab) using Markdown playbooks from `~/.penelope/vault/sites/*.md`. Role `lead`, daily budget (`1.0 EUR/day`), allowed app `browser_sandbox`, mail off.

The browser window is visible when the agent has `vault_sites`, `browser_mode` is `embedded` and a display is there, so you can sign in yourself. `"browser_show": false` in the agent file keeps it headless.

```bash
penelope agents add agents/web-pilot --desktop --vault   # requests a virtual desktop (PC capacity check decides) and allows the vault sites of the file
penelope vault add x-renelaertes --url https://x.com --username @renelaertes
penelope agents chat web-pilot "Erstelle einen X-Post-Entwurf mit dem letzten Benchmark aus docs/bench/"
```

- Reads site rules and `vault:<slug>.<field>` references via `vault_list` / `vault_read` / `vault_note`. Never sees plaintext passwords; `fill_secret` injects credentials locally only after origin-binding checks and explicit approval.
- Stops before every public commit action (Post, Reply, Send, Save, Delete, Submit, Follow, Pay) and requests user confirmation via `SDL_MCP_CONFIRM_DIR`.
- Emits `WAITING_FOR_HUMAN` on login walls, 2FA, CAPTCHAs, or payment gates — never attempts to bypass them.
- Stage uploadable images in `.penelope/agents/web-pilot/uploads/` (single-segment filenames only).

Deutsch: siehe [README.de.md](README.de.md).
