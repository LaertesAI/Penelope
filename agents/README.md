# Example agents

Three agents in the format of `penelope agents add FILE|DIR`: a JSON object with `name`, `role`, `goal` and the limits. The goal becomes the first line of the agent's memory. Keys that only the person may set (`user_desktop`, `mail_access: allow`, a hosted machine, apps beyond `browser_sandbox`) are refused in a file.

| agent | role | what it shows |
|---|---|---|
| `screen-tester` | lead | virtual desktop, ScreenCodec, `browser_sandbox` |
| `repo-reviewer` | judge | read-only review, no write tool |
| `mail-helper` | lead | `mail_access: ask` |

`cli/tests/samples_cli.rs` adds each one, lists it and sends one chat turn with a fake model.
