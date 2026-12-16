# Desktop (in development)

Penelope Desktop is a graphical window on the same core library as the command. It is in development. It has no release and it is not part of this repository, so nothing here can be built from `core/` and `cli/` alone.

<p align="center"><img src="screens/desktop-code.png" alt="Penelope Desktop, Code mode, empty start screen with a project folder demo and three suggestions; the UI is German" width="80%"></p>

The picture shows Code mode of a test build with a German interface. The build contains changes that are not merged yet. The window shows:

- a left rail with the work areas, and a list of projects with their sessions;
- a greeting with the name of the user and the active model, folder and mode;
- three suggested first requests;
- an input box with the model and effort (here Sonnet 5.5 at high), the share of the context window used, and the cost so far in EUR (computed list price).

The window is dark first, orange on black, and quieter than the terminal interface.

## What the desktop shares with the command

The core library does the work in both. A change to a provider, a permission, the memory, a cluster or a mod in one shows in the other, because both read `.penelope/` and `~/.penelope/`. The same four work modes (`chat`, `work`, `agents`, `code`) apply, see [`MODES.md`](MODES.md). The same permission question appears as a dialog, see [`PERMISSIONS.md`](PERMISSIONS.md). A mod can add a panel and a stylesheet to the desktop, see [`MODS.md`](MODS.md).

## Measured

On 2026-11-30 one answer took 89.2 s, of which 81 s went to the tool `tree`. The process had kept the home folder as its working folder, so `tree` listed all of it. After the fix the same kind of question took 5.4 s at effort high and 3.3 s at effort medium. One question per setting, Sonnet through the `claude` command, no repeat series. See [`RESEARCH.md`](RESEARCH.md).

## Not done

- No packaged release, no installer, no update server.
- The design was reviewed by AI reviewers (scores 6.0 to 8.1 over several rounds), not by users.
