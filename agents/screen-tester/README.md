# screen-tester

Test agent with its own virtual desktop. Role `lead`, allowed app `browser_sandbox`, mail off.

```bash
penelope agents add agents/screen-tester          # asks for the desktop; the capacity test of this PC decides
penelope agents chat screen-tester "open http://localhost:8000 and click every button"
```

- The desktop needs Xvfb or another backend (`penelope agents capacity`). Without it the agent is stored and the answer says so. `penelope agents desktop screen-tester on` tries again.
- An agent with a virtual desktop gets the `screen` and `cursor` tools whatever its role is, on an API model and on the claude command.
- `--no-desktop` stores the agent and leaves the desktop off.
- Checked by `cli/tests/samples_cli.rs`.

Deutsch: siehe [README.de.md](README.de.md).
