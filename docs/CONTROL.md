# Steuerung und Anzeigen

Stand 29.11.2026. Was Penelope steuerbar macht, was im Chat angezeigt wird und was noch fehlt. Vorbilder: Claude Code, Codex CLI, OpenCode, Hermes Agent. Jede Zeile nennt den Ort in CLI und Desktop.

## Steuerung, umgesetzt in diesem Stand

| Feld | Werte | CLI | Desktop | Datei |
|---|---|---|---|---|
| Rechte je Werkzeuggruppe | allow, ask, deny für web, subagents, shell, write, computer, create, mcp, memory | `/permissions`, `penelope permissions` | Einstellungen, Rechte und Werkzeuge | `config.json` `permissions` |
| Rechte je Werkzeug | `tools.NAME` | `/permissions tools.fetch deny` | Einzelwerkzeuge in derselben Seite | `permissions.tools` |
| Rechte je Factory | Gruppen wie oben, `ask` verweigert im Timer | `/factory permissions NAME web=allow` | Factory-Karte | Profil `permissions` |
| Rückfragen | often, normal, rare | `config.json` `ask.clarify` | Rechte und Werkzeuge | `ask.clarify` |
| Mod-UI | hide, labels, order, density, tokens, css, panels | `/mod components`, `/mod on` | Mods | `.penelope/mods/NAME` |
| Seitenpanel | open, side, width, sections, collapsed, order | `/panel` | Einstellungen, Darstellung | `config.json` `panel` |

## Anzeigen im Chat

| Anzeige | Inhalt | Status |
|---|---|---|
| Änderungszeile je Werkzeugkarte | `pfad +A −R`, aufklappbar zum Diff | in Arbeit (CLI und Desktop) |
| Turn-Zusammenfassung | `N Dateien geändert +A −R` am Ende eines Turns | in Arbeit |
| Rechte-Frage | Gruppe, Werkzeug, Argument, vier Antworten | umgesetzt (gemeinsamer Dialog) |
| Rückfrage mit Empfehlung | erste Option mit (Recommended), Desktop zeigt "Empfohlen" | umgesetzt im Core, Desktop in Arbeit |
| MCP-Installation | Server, argv oder Repository, drei Antworten | umgesetzt |
| Workflow-Karte | Skript-Vorschau, Agentenzahl, Budget, Start im Hintergrund | umgesetzt (Dialog); Laufkarte im Core umgesetzt (`api::run_cards`), Oberfläche folgt |
| Subagenten | laufende scout, agent, hand_off mit Modell und Zustand | Core umgesetzt (Ereignis `run` je Aufruf), Oberfläche in Arbeit (Seitenpanel) |
| Cluster | Zustand, Teile fertig von gesamt, Kosten | Core umgesetzt (`api::run_cards`, `penelope runs`), Oberfläche in Arbeit (Seitenpanel) |
| Kontext | Balken und Prozent des Kontextfensters | in Arbeit (Seitenpanel), automatische Verdichtung im Core in Arbeit |
| Tokens und Kosten | ein/aus, Cache, Sitzung, letzter Turn | in Arbeit (Seitenpanel) |
| Budget-Stopp | Meldung mit Grenze und Befehl zum Anheben | in Arbeit (Core) |

## Was noch zu steuern ist

Vorschläge, nach Nutzen sortiert. Jeder Punkt nennt die Lücke und den Ort.

1. Pfadgrenze für Dateiwerkzeuge. `read`, `write`, `edit` erreichen heute jeden Pfad, den der Prozess lesen darf. Feld `permissions.paths`: Liste erlaubter Wurzeln, Standard Projektordner plus `~/.penelope`. Außerhalb gilt `ask`.
2. Netzwerk-Hosts. `web` ist heute ein Schalter. Feld `permissions.hosts`: erlaubte und verbotene Hosts für `fetch` und `http_request`, Muster wie `*.github.com`.
3. Befehlsregeln. `shell` kennt nur die Safe-List und `run_policy`. Felder `permissions.commands.allow` und `.deny` mit Präfixen (`cargo test`, `rm -rf`), wie die Bash-Regeln in Claude Code.
4. Hooks. Befehle vor und nach einem Werkzeug (`hooks.pre_tool`, `hooks.post_tool`, `hooks.turn_end`), mit dem Werkzeugnamen als Filter. Ein Hook mit Exit-Code 2 blockiert den Aufruf und gibt seinen Text an das Modell.
5. Modellwahl je Gruppe. Websuche und Subagenten laufen auf `weak` oder `scout`. Ein Feld je Gruppe (`roles.web`, `roles.subagents`) mit Modell und Aufwand, sichtbar im Seitenpanel.
6. Grenzen je Sitzung. Höchstzahl Werkzeugaufrufe je Turn, Höchstzahl Subagenten gleichzeitig, Zeitlimit je Turn. Heute gibt es nur Budgets in Euro.
7. Benachrichtigung. Ton oder Desktop-Mitteilung, wenn ein Turn endet, eine Frage wartet oder eine Factory fertig ist. Feld `notify`. **Erledigt für Factory, Cluster, Workflow und Nachricht** (29.11.2026): `notify.desktop` und `notify.kinds`, Eingang `.penelope/inbox.jsonl`, siehe [`INBOX.md`](INBOX.md). Offen: Ton, Turn-Ende, wartende Frage (`question_waiting` ist als Art reserviert).
8. Ausgabe-Stil. Kurz, normal, ausführlich; Sprache der Antworten; Markdown oder Klartext. Heute fest in Regel 12 des Systemprompts.
9. Thinking-Anzeige. Denkschritte einblenden, einklappen oder verbergen, je Modell.
10. Auto-Annahme. Ein Modus, der `ask` für eine feste Zeit (30 Minuten) als `allow` behandelt, mit Anzeige im Kopf. Entspricht "auto-accept edits" in Claude Code.

## Anzeigen, die noch fehlen

1. Laufkarte für Workflows und Factories im Chat: Phase, Agenten fertig von gesamt, Kosten bis jetzt, Knopf Stopp. **Core erledigt** (29.11.2026): Ereignis `run` im Turn (`backend::Event::Run`, Start und Ende je Aufruf von scout, scouts, agent, hand_off, cluster_start, cluster_spawn, workflow_run) und `api::run_cards` (`{"runs": [{id, kind, title, phase, done, total, eur, state, started}]}`) für Cluster, Workflows und Factories im Hintergrund; `penelope runs [--json]`. Offen: der Knopf Stopp und die Zeichnung in CLI und Desktop.
2. Warteschlange: Nachrichten, die während eines Turns getippt werden, als graue Karten unter dem Eingabefeld.
3. Checkpoint-Leiste: jeder Turn mit Änderungen bekommt einen Punkt, Klick springt zurück (`/rewind`), mit Vorschau der betroffenen Dateien.
4. Quellen der Websuche: Liste der gelesenen Seiten mit Titel und Host unter der Antwort, aufklappbar.
5. Gedächtnis-Treffer: welche Notizen dieser Turn gelesen oder geschrieben hat, als kleine Zeile.
6. Skill- und Lektionen-Hinweis: "Skill pdf-notes angelegt" oder "Lektion gelernt" als leise Zeile nach dem Turn, mit Link zum Text.
7. Rechte-Kopfzeile: aktive Einschränkungen (zum Beispiel "web: fragen · shell: aus") neben dem Modus.
8. Fehlerkarte mit Ursache: Abbruch durch Budget, Timeout, Rechte oder Anbieterfehler als eigene Karte mit dem nächsten Schritt.

## Eingang, Sitzungen, Cron und ScreenCodec (Core, 29.11.2026)

| Feld | Inhalt | Datei |
|---|---|---|
| Eingang | Ereignisse von Factories, Clustern, Workflows, Gedächtnis, Skills und Nachrichten anderer Sitzungen; `penelope inbox`, `inbox::json` | [`INBOX.md`](INBOX.md) |
| Nachrichten | Werkzeug `session_message` (Gruppe `subagents`, nur der Lead), `penelope message`; sie stehen am Anfang des nächsten Turns im Kontext | [`INBOX.md`](INBOX.md) |
| Sitzungen verwalten | umbenennen, archivieren, anheften, abzweigen, löschen, letzte Nutzernachricht ändern; `sessions::list_json` | [`SESSIONS.md`](SESSIONS.md) |
| Cron für Factories | `--cron "MIN HOUR DOM MON DOW"` neben `--every` und `--at`; systemd, launchd und Task Scheduler | [`CLUSTERS.md`](CLUSTERS.md), Abschnitt Factories |
| Laufkarten | `backend::Event::Run`, `api::run_cards`, `penelope runs` | oben, Abschnitt Anzeigen, die noch fehlen |
| ScreenCodec | `api::screen_state` und `api::screen_save`: `desktop` (`off`, `ask`, `on`), `desktop_input` (`off`, `on`), Werkzeug für Eingaben (xdotool oder ydotool), Hinweis auf Fehlendes | `config.json` `screencodec` |
