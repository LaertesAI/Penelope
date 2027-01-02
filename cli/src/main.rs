//! penelope: the Laertes harness on the command line.

mod design_cmd;
mod input;
mod login_anim;
mod thalamos_cmd;
mod triangle_cmd;
mod tui;
mod update;

use penelope_core::*;

/// Ctrl+C, a closed terminal and `kill` end a running turn the way Esc does in the terminal UI: what it did is stored,
/// its cost is booked, and the claude command it started ends with it. A second signal ends the program at once.
mod stop_signal {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, OnceLock};

    static CANCEL: OnceLock<Arc<AtomicBool>> = OnceLock::new();
    static CAME: AtomicBool = AtomicBool::new(false);

    #[cfg(unix)]
    extern "C" {
        fn signal(signum: i32, handler: usize) -> usize;
        fn raise(signum: i32) -> i32;
        fn write(fd: i32, buf: *const u8, count: usize) -> isize;
    }

    #[cfg(unix)]
    extern "C" fn on_signal(n: i32) {
        if CAME.swap(true, Ordering::SeqCst) {
            unsafe { signal(n, 0); raise(n); }
            return;
        }
        if let Some(cancel) = CANCEL.get() { cancel.store(true, Ordering::SeqCst); }
        let text = b"\nstopping, once more ends at once\n";
        unsafe { write(2, text.as_ptr(), text.len()); }
    }

    pub fn install(cancel: &Arc<AtomicBool>) {
        let _ = CANCEL.set(cancel.clone());
        #[cfg(unix)]
        for n in [1, 2, 15] {
            // A signal that was ignored at the start stays ignored: `nohup` and a background job of a script ask for that.
            unsafe { if signal(n, on_signal as extern "C" fn(i32) as usize) == 1 { signal(n, 1); } }
        }
    }

    /// The start of a turn clears the stop flag. A signal that came before it is passed on with the first event.
    pub fn pass_on() {
        if CAME.load(Ordering::SeqCst) {
            if let Some(cancel) = CANCEL.get() { cancel.store(true, Ordering::SeqCst); }
        }
    }
}

use std::io::{BufRead, IsTerminal, Write};

/// `penelope tool call` must observe the same gates as a tool call made by an agent. Calling `route::dispatch`
/// directly skipped `gates::observe`, so a level-0 board read left the session untainted.
fn cli_tool_call(ctx: &config::Ctx, name: &str, args: &serde_json::Value) -> (String, bool) {
    tools::dispatch_retry_plain(ctx, &route::current_role(), name, args)
}

const CLI_MODES: &[&str] = &["code", "agents"];

fn cli_mode_allowed(name: &str) -> bool {
    CLI_MODES.contains(&name)
}

const HELP: &str = "Start & Environments (run 'penelope help <command>' or 'penelope <command> --help' for one topic)
penelope                      start the Code environment in the full screen interface
penelope agents               start the Agents environment (or: list | new NAME | archive NAME | unarchive NAME | import)
penelope chat --plain         line-by-line Code REPL, without the full screen interface
penelope chat --resume N      go on with session N of the list
penelope ask \"TEXT\"           one question, one answer (piped stdin is added as a fenced block)
penelope ask --json \"TEXT\"    the same turn as newline-delimited JSON events
penelope ask -q|--quiet \"TEXT\"  print only the answer on stdout, silence status lines on stderr
penelope ask --mode NAME \"TEXT\"  one question in a CLI environment: code (default) or agents (chat & work live in Desktop)
penelope ask --continue \"TEXT\"   go on with the last session; --resume ID goes on with another
penelope chat --mode NAME     start in a CLI environment: code or agents (shift+tab and /agents switch it)

Setup, Providers & Auth
penelope init                 create a .penelope folder in this directory
penelope setup [--here]       answer seven questions: models, who searches, privacy, policies, web search
penelope providers            list the provider table and say per entry whether its key is set
penelope workers [test [--strong] [--repair] [--only NAME] [--body JSON]]   the models that do the work, cheapest fitting first; test measures them with one small task each
penelope login laertes [--device]  sign in with the Laertes account; Penelope needs it (docs/CLOUD.md)
penelope login [NAME]         sign in to Claude, or store the API key of a provider
penelope logout NAME          remove the stored key of a provider
penelope auth                 the login status of Claude and the providers
penelope auth verify [ROLE|--all]   one real request per model setting, --all also lists search/reader keys
penelope temp [ssd|ram]       where temporary files go: on the disk (default) or in memory; counts from the next start
penelope update [--check]     check the update server, or install a newer signed build
penelope audit                look for keys and plain-http leaks in the settings folder
penelope error \"TEXT\"         report a bug of Penelope to the Blob argos, which fixes it in its own worktrees and opens a PR
penelope error list|show ID   the reports, their state and pull request (also /error in the app and the terminal UI)
penelope reports on|off|status|show
                              error reports to Laertes: on or off (off deletes the queue), the state, the queued reports;
                              PENELOPE_REPORTS=0 always switches them off; never used for training
penelope eval TASKS.jsonl --setup large|large-subagents|cluster|cluster-cascade|cluster-split|agent-subagents|orchestrator|all [--hide-check] [--runs PATH]
                              run the eval tasks, measure checks, tokens, euro and wall time; writes docs/RUNS.md
penelope calibrate MODEL [--provider P] [--tasks FILE] [--n N] [--validate] [--out DIR] [--variants A,B] [--no-sandbox] [--no-save]
                              run the tasks in each variant (tool format, tool list, effort, prompt, round cap) and store
                              the best as .penelope/models/PROVIDER__MODEL.json; --validate compares it with the default, paired
penelope replay ID --model MODEL
                              re-run the stored prompts of an eval run read-only; no file changed, no command or check run
penelope replay sessions      list the recordings of the flight recorder (config `recorder`: \"on\"): session, steps, failures
penelope replay show SESSION [--until STEP]
                              print the recorded steps up to STEP with their stored results; no network, no tool runs
penelope replay checkpoints [--session S] [--out FILE] [--owner]
                              write one checkpoint per failed step as JSONL for offline analysis; source is \"local\",
                              or \"owner\" with --owner
penelope replay verify --checkpoint FILE --call JSON [--index N]
                              check an alternative call offline: exit 0 known tool, schema met, not the failed call;
                              exit 1 refused; exit 3 the failure was a test, only a test run can settle it
penelope input [install|enable|status]
                              a native Wayland pointer for ScreenCodec, without ydotool

Clusters, Factories, Tasks & Workflows
penelope cluster run GOAL [--profile NAME] [--shadow PROFILE] [--dry] [--sequential]
                              ask the orchestrator for clusters and run them; a shadow profile runs beside the first
                              cluster on the same task, in its own worktree, and its files are never merged; --dry
                              prints parts, model and an estimate, starts nothing
penelope cluster list        the cluster tree
penelope cluster status ID   one cluster with its parts, report and memory
penelope cluster profiles    the parts of every profile (built-in, .json or .cluster)
penelope cluster kill ID     stop a running cluster at once
penelope cluster dump ID     the state dump with the cause of a stuck cluster
penelope cluster respawn ID [EXTRA]
                              kill ID and start it again with the cause from its dump (at most 2)
penelope cluster advise [NAME] [--apply]
                              one suggestion per part and task type the validator rejected often, worst first;
                              --apply writes the suggested model into the profile for the next run and refuses a running cluster
penelope cluster profile NAME [JSON]
                              create or change a profile under .penelope/clusters/profiles
penelope cluster steer ID PART TEXT | resume ID PART [TEXT] | tail ID PART [LINES] | handoffs ID | handoff ID FILE | events ID [N]
                              steer, resume, inspect logs/events/handoffs of a cluster
penelope cluster cards | send TO TEXT | veto ID | switch [N]
                              inspect cluster board cards, message a part, veto a card or switch cluster focus
penelope factory new NAME --profile P (--every 3h | --at HH:MM | --cron \"MIN HOUR DOM MON DOW\") [--goal TEXT] [--dry] [--yes]
                              copy a cluster profile into a factory and show its operating-system timer; a cron schedule
                              takes numbers, lists 1,3, ranges 1-5, steps */15 and the names mon-fri and jan-dec
penelope factory templates   the built-in templates and signed starter factories
penelope factory list        the factories, schedules, runs and armed state
penelope factory canary NAME [--runs N]
                              verify SHA-256 signature and run Shadow-Canary + Clopper-Pearson gate
penelope factory install NAME [--dry] [--yes]
                              show the unit files; --yes writes them and enables the timer
penelope factory run NAME    run one factory now, through `cluster run`, without the interface
penelope factory stop NAME   stop the timer and remove its unit files; the profile stays
penelope factory remove NAME  stop it and delete the factory and its profile
penelope factory suggest    the requests you made three times or more; Penelope offers a factory on the third time, never creates one
penelope factory approve [NAME] yes|no
                              answer the runs that wait for a yes (the spec asks for approval of each run) without the interface
penelope factory permissions NAME [GROUP=allow|ask|deny ...] [--clear]
                              what the runs of a factory may do; ask refuses in a timer run
penelope factory new NAME --cloud (--every 3h | --at HH:MM | --cron \"MIN HOUR DOM MON DOW\") --goal TEXT [--profile P]
                              create a hosted factory at the Laertes account backend instead of a local timer
penelope cloud login|logout|status|plans|factories
                              the Laertes account: the key is read from stdin, never from the command line
                              all cloud commands, factory new --cloud and provider use laertes answer \"Laertes servers are not active yet\" until laertes_server.enabled is true
penelope cloud factory stop|start|rm NAME
                              stop, start or delete a hosted factory
penelope cloud agent [--once]
                              on a hosted server: poll the backend and run its factories (needs LAERTES_AGENT_TOKEN)
penelope coop status|opt-in|opt-out|wash-preview TEXT|pool|vote CAUSE
                              opt-in Data Co-op (P-Points), local Utis 27B wash preview & 15% community voting
penelope triangle [status|set SLOT VALUE|bench|run TEXT|build TEXT|simulate TEXT|journal] [--json]
                              inspect, benchmark & run the LTP v2 Laertes Triangle pipeline (Utis + Orchestrator + Telemach + Nostos)
penelope thalamos [init|snapshot|checkout|lease|unlock|gc|status] [--store DIR] [--json]
                              central content-addressed object store & workspace versioning (dedup, delta, leases, GC)

Permissions, Git, Apps & Sessions
penelope permissions [GROUP allow|ask|deny | tools.NAME LEVEL | reset | json]
                              switch tool groups: web, subagents, shell, write, computer, create, mcp, memory
penelope git hosts | branch [NAME] [--json]        GitHub (gh) and GitLab (glab) sign-in, the state of a branch
penelope pr view REF [--json] | merge REF [--squash|--rebase] --yes
penelope access [full|dangerous|every] [--json]   full access, ask before dangerous commands, ask before every command
penelope app list            installed apps with version, view and rights
penelope app install LINK|DIR|ZIP [--yes]
                              copy, clone or unpack an app, check the scripts, show the rights, install after a yes; --yes needs apps.allow_install
penelope app update NAME [--yes]
                              pull a git app in a staging copy, check it, replace the installed folder after a yes
penelope app on NAME         the app the launcher marks as chosen
penelope app off             no app is the chosen one; the folders stay
penelope app remove NAME     delete an installed app and its folder
penelope app show NAME       the TUI view of a built-in app, or the path of its HTML entry
penelope app open NAME       open an HTML app in the browser after refreshing its data snapshot (manifest data)
penelope workflow run NAME|FILE [--yes] [--resume ID] [--args JSON] [--budget EUR]
                              run a workflow script; `workflow list` names them, `workflow runs` lists the runs,
                              `workflow status ID` shows one run, `workflow stop ID` ends it
penelope models [PROVIDER]   the chat models the provider reports, with its effort levels
penelope provider use NAME|auto [--role main|weak|scout] [--model MODEL] [--workspace ID] [--base-url URL]
                              write one model setting from the table to config.json (NAME laertes needs laertes_server.enabled)
penelope sessions [--all]     list the stored sessions, newest first, subsessions indented; --all adds the archived ones
penelope sessions rename ID TITLE | archive ID | unarchive ID | pin ID | unpin ID | fork ID | delete ID --yes
                              manage a session; ID is a full id, an id prefix that only one session has, or #N for
                              line N of the list; fork copies the transcript and the history of a session (a claude
                              session goes on from its transcript), fork ID --at N keeps it up to request N;
                              cut ID N --yes drops request N and everything after it; delete also removes its checkpoints
penelope inbox [list|unread|read ID|read-all|clear|json]
                              the events of factories, clusters, workflows, the memory and other sessions (.penelope/inbox.jsonl)
penelope task add TITLE [--body TEXT] [--after t1,t2] [--cluster PROFILE]
penelope task list|show ID|run ID|tick|block ID [WHY]|retry ID|done ID|graph [--json]
                              the durable task board in .penelope/tasks; `task timer --yes` installs the timer that runs `task tick`
penelope task resume [--list] continue the cards and clusters that were running when the process ended
penelope sessions export FILE.zip [ID ...] [--folder DIR ...]
                              the chats with their messages, plans and pictures as one file, for another computer or account;
                              secrets are masked, logins and keys are never in it
penelope sessions import FILE.zip [--project NAME] [--folder DIR]
                              reads them in; a chat that is here already is brought up to date and never set back
penelope sessions search WORDS  ranked search over the stored conversations (the index is rebuilt after each turn)
penelope agents chat NAME \"TEXT\"
                              one turn in the open conversation of a stored agent; it needs no goal and keeps its history and memory
penelope agents add FILE|DIR [--desktop] [--mcp] [--vault]
                              store an agent from a JSON file (a folder reads agent.json); --desktop asks for its virtual desktop, --mcp lets it name MCP servers, --vault lets it name logins of the vault
penelope agents new NAME [--role ROLE] [--thinking LEVEL] [--model MODEL] [--folder DIR] [--goal TEXT]
                              create and store a new agent (roles: orchestrator, lead, worker, judge; thinking: max, high, medium, low);
                              it works in DIR, without --folder in a folder of its own below .penelope/blobs
penelope agents chat NAME --inbox
                              one turn on the messages that sessions left for the agent (agent_send); started in the background
penelope agents persist NAME [on|off] [--daily-eur 1]  keep the Blob running as its own process
penelope agents guard-team [REPO]  a team of Blobs checks every update for breaking changes (guard-team help)
penelope teams new NAME --members a,b
                              a team of stored agents with one chat: .penelope/teams/NAME/chat.krk (compact) and chat.md (readable)
penelope teams list | show NAME | rm NAME | add NAME AGENT | remove NAME AGENT
                              look at and change teams; members must be stored agents
penelope teams log NAME       the readable chat.md of a team
penelope teams send NAME [--to AGENT] [--kind ask|ans|info|done|block] [--no-wake] TEXT
                              write one line to the team chat as this terminal and wake the members (settings: agents.wake false stops every wake)
penelope teams run NAME TEXT [--rounds N]
                              give the team a task, wake its members round by round until all have answered; prints tokens and cost
penelope teams pump NAME [--rounds N]
                              wake the members for N rounds (default 6) on the open chat lines, without a new task
penelope teams translate NAME [--yes]
                              opt-in: the weaker model reads the chat lines the local decoder could not (without --yes it only says the cost)
penelope teams persist NAME [on|off] [--daily-eur 1]   keep the team running as its own process
penelope teams measure [--real]
                              tokens of a 10-message exchange in the compact chat form and in plain prose; --real counts them on the weaker model
penelope agents import --list | --from claude,codex,gemini
                              agent files of other harnesses (.claude/agents, .codex/agents, .gemini/agents) as cluster profiles
penelope message TO TEXT      leave a message for another session; TO is a session id, a session title or all
penelope runs [--json]        the clusters, workflows and factories that run now, with their phase, parts and cost
penelope crew                 the eight model families and what does each job today
penelope check [TEST [--run CMD] [--module CMD]] | check best TEST [N] [--files a,b] -- ISSUE | check gate|report|off
                              run a reproduction test on the original code and on the change; best-of-N tries your change first, then the smallest passing model fix
penelope design spec \"GOAL\" [--mode auto|app-ui|scroll-editorial|3d-web-stage|remotion-motion] [--project ID] [--json]
                              compile a compact < 220-token WDS/2 design specification
penelope design check PATH [--strict] [--min-score 85] [--allow-cdn] [--json]
                              run the 6-axis deterministic design gate (APCA, typography, layout, motion, anti-slop, CSP/a11y)
penelope design taste show|like|avoid|compare|rank|reset [--project ID] [--json]
                              manage project taste-memory & Bradley-Terry archetype rankings
penelope design critique PATH [--url URL] [--allow-cdn] [--json]
                              build a 1440x900 + 390x844 ScreenCodec visual critique & patch plan

Memory, Whiteboard & Search
penelope memory map           show the memory map
penelope memory go QUERY      follow the map to a waypoint and print the notes on the way
penelope memory note [--path a/b] TEXT
                              store a rule or fact at a waypoint (without --path: filed by language or topic)
penelope memory unravel [N]   take back the last note, or the last N notes
penelope memory find QUERY    pointers to the nodes that hold an answer: id, title, one line, path (the memory_find tool)
penelope memory lookup [--budget N] QUERY
                              a ranked hit list within N tokens (the memory_lookup tool); open HANDLE... prints the whole text
penelope memory import-obsidian VAULT [--dry-run] [--json]
                              copy the notes of an Obsidian vault into the shared memory folder (obsidian/NAME/), keep [[links]] and
                              front-matter tags, report new, changed, unchanged, skipped; the vault is only read
penelope memory reindex       rebuild the index of the memory map
penelope memory block [--old] QUERY
                              the memory text one prompt gets, for measuring
penelope memory export --format json|obsidian [--include-person] PATH
                              the knowledge graph as JSON or as an Obsidian vault; level 3 (person) nodes only with the flag
penelope board               the whiteboard index: entries of this project that every part reads, pinned first, then the newest
penelope board show ID       one entry in full, with its readers
penelope board consolidate [--dry-run]
                              move pinned entries, twice-read decisions and facts and open questions into the memory, archive the board
penelope board wipe [--yes]  delete every entry of the board without moving anything (asks first)
penelope search [--engine E] [--fresh] [--topic web|science|code|news] [--recency day|week|month|year] WORDS
                              our own engine (laertes): several sources, merged, ranked, up to 8 results
penelope search engine        ask every part of the own engine once: ms and hits per source
penelope search fanout on|off  ask every configured engine at once and merge the results
penelope search health [--probe]
                              the last call of each engine (`search probe` probes engines, `search instances` lists SearXNG URLs, `search instances add URL` adds one)
penelope research QUESTION    search, read the best pages and print a cited report
penelope research --deep [--max-rounds N] [--budget EUR] QUESTION
                              deep research: plan, parallel researchers, gap loop, cited report, re-check, assumptions
penelope scout TASK           let the weaker model look something up with its own tool calls
penelope run [--ask QUESTION] COMMAND
                              run a command, long output condensed by the weaker model
penelope undo                 take back the last change that the tools write or edit made to a file
penelope allow [list|clear]   confirmed shell commands for this project (values are masked)
penelope jobs                 list the background jobs of this folder
penelope jobs read N          read the output of background job N
penelope jobs stop N          end background job N

Tools, Plugins, MCP & Diagnostics
penelope plugin add DIR       register a plugin folder after a local check of its scripts (skills and MCP servers)
penelope plugin new NAME [--skill] [--mcp]
                              write a plugin skeleton (manifest and one example file) into .penelope/plugins/NAME and check it
penelope mod new NAME         write a mod skeleton into .penelope/mods/NAME and check it
penelope mod list             the mods of this project
penelope mod components       the interface components a mod can hide, rename or order
penelope mod show             the ui block of the active mod
penelope app new NAME         write an app skeleton into .penelope/apps/NAME and check it
penelope plugin list          show the registered plugins and whether the tools of their MCP servers are allowed
penelope plugin allow NAME|--all
                              put the tools of a plugin's MCP servers on the allow list of the main model
penelope plugin deny NAME     take them off the allow list (the state of a new plugin)
penelope plugin update NAME   pull a git plugin, or re-read a local or ZIP plugin
penelope plugin remove NAME [--delete]   take a plugin out of the registry; --delete also removes the folder
penelope plugin commands [NAME]
                              the slash commands of the plugins
penelope plugin command NAME [ARGS]
                              print the expanded prompt of one plugin command
penelope stats                how much tool output the weaker model kept away from the main model
penelope cost                 tokens and euro per role and model
penelope hooks                list the hooks of config.json
penelope diff                 what changed since the last commit
penelope price MODEL IN OUT   set a price in dollars per million tokens
penelope tools                every tool with its arguments and the roles that may call it
penelope screen tools         the tools ScreenCodec really offers
penelope screen demo URL      open a page and read it as text in one process
penelope screen hosts [add|remove HOST]
                              the websites the browser may open (* for every public one); a new one is asked for
penelope screen ACTION JSON   one ScreenCodec action, for example snapshot
penelope screen desktop-click TEXT
                              capture the real screen, click the element whose text matches TEXT, capture again
penelope cursor X Y [--click] move Penelope's own cursor, or click there
penelope bot setup telegram|slack   store the token, open a pairing code (10 min, 5 tries)
penelope bot status|run|install|stop|test
                              a two-way Telegram or Slack bot, see docs/BOTS.md
penelope cursor selftest      move the real pointer 1 px and back, report the backend and the coordinates
penelope cursor backend       which pointer interface this system uses
penelope mcp list [--probe]   the MCP servers of the plugins, optionally with their tools
penelope mcp login|logout|status [NAME]
                              OAuth sign-in, sign-out and token status for remote HTTP MCP servers
penelope tool list            the tools Penelope wrote for this project
penelope tool call NAME JSON  call one tool through the same gate a model uses
penelope route                the roles, their tools and their models
penelope mode [NAME]          auto, manual, safe, review, privacy or power
penelope privacy factory --out DIR [--seed N] [--count N]
                              write synthetic German business documents with known personal data
penelope privacy bench [--seed N] [--count N] [--file MARKED.txt] [--view raw|read|grep|crlf] [--model [--cloud]] [--misses N] [--json]
                              recall and precision of the privacy filter per kind of personal data
penelope privacy scan FILE... masks the privacy filter would set in any file, per 1,000 lines
penelope privacy policy show | check FILE | test TEXT
                              the local privacy policy: block, redact or replace terms, regexes, networks, markers and paths
penelope agents               the agents written with $name(...)
penelope skills [list|show NAME|why NAME|pin NAME|unpin NAME|lock NAME|archive NAME|restore NAME|care [--dry-run]]
                              inspect and manage the skills Penelope wrote for this project
penelope run-agent NAME --goal TEXT
                              run one stored agent
penelope orchestrate TEXT      run an agent from a $name(...) call or from a plain goal
penelope brain [--write]       the memory map as a graph; --write makes an Obsidian vault
penelope consolidate          take the lasting rules of the last session into the shared memory
penelope sleep [run|status] [--panto-task NAME] [--dry-run]
                              run verification-gated nightly sleep consolidation or inspect sleep status
penelope plugin install LINK|NAME  clone a plugin from git, or take NAME / NAME@MARKETPLACE / owner/repo from the marketplaces of Claude Code; check it and register it
penelope plugin import [--list] [--from claude-code,claude-desktop,opencode,codex,cursor,skills]
                              take over the plugins, skills and MCP servers of Claude Code and other harnesses on this PC
penelope plugin status [--probe]
                              what Claude Code has, what is imported, and per MCP server: tools found, callable, reason
penelope acp                  serve the Agent Client Protocol to Zed or Neovim on stdin and stdout
penelope mcp [--root DIR]     serve Penelope's tools as an MCP server on stdin and stdout
penelope mcp serve kerkis [--allow-person]   serve the Kerkis memory (memory_search, memory_find, memory_get, memory_add, memory_conflicts, memory_status)
penelope mcp serve vet [--scan-root DIR]     serve the skill and plugin scanner (vet_scan_path, vet_scan_text)
penelope mcp add NAME COMMAND [ARGS...] [--env KEY=VALUE] [--cwd DIR] [--allow]
                              register a standalone MCP server
penelope mcp add NAME --url URL [--header KEY=VALUE] [--allow]
                              register a remote MCP server (https, or http on localhost)
penelope mcp connect NAME     approve on the website, then confirm here: only then does a server start
penelope mcp remove NAME      remove a standalone MCP server
penelope mcp allow|deny NAME  put its tools on or off the allow list; allow reads and scans its tool list
penelope mcp scan NAME        scan the tool names, descriptions and schemas of a server for hidden orders
penelope mcp trust NAME       accept this exact tool list despite a finding or after a change
penelope mcp secrets          list secret values in MCP server configs by length, never the value
penelope mcp allow-tool SERVER TOOL
                              allow one tool of a server while the server keeps its default
penelope mcp deny-tool SERVER TOOL
                              deny one tool of an allowed server
penelope mcp call SERVER TOOL JSON
                              call one tool of an MCP server
penelope mitos bridge [--shared NAME] [--pool N] [--jobs DIR] [--trust 0|1] -- COMMAND [ARGS...]
                              put Mitos (index, describe, attachments, jobs) in front of any MCP server
penelope mitos status NAME    queue, revision and clients of a shared bridge
penelope mitos connect NAME   copy stdin and stdout to a shared bridge, for a client that starts commands
penelope serve [--bind HOST:PORT] [--allow-remote] [--print-config]
                              the local HTTP API: search, read, embed, rerank, redact
penelope work new NAME        make a git worktree for one task under .penelope/worktrees
penelope work list            the worktrees and how many files changed
penelope work diff NAME       the patch the worker made, without touching the live tree
penelope work apply NAME      apply that patch to the live tree
penelope work remove NAME     remove the worktree (--force discards changes)
penelope status               model, active agents, open sessions and doctor summary
penelope doctor               check the programs and models Penelope needs";

/// The settings of `penelope cluster run`.
#[derive(Debug, PartialEq)]
struct ClusterRun {
    profile: Option<String>,
    shadow: Option<String>,
    parallel: bool,
    dry: bool,
    goal: String,
}

/// Reads the arguments after `cluster run`. A bare `--` ends the options: everything after it is the goal, so a goal
/// that starts with `--` (for example `--dry`) is a goal and not a flag. Factory timers write the goal after `--`.
fn parse_cluster_run(args: &[String]) -> ClusterRun {
    let mut run = ClusterRun { profile: None, shadow: None, parallel: true, dry: false, goal: String::new() };
    let mut words: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--" => { words.extend(args[i + 1..].iter().cloned()); break; }
            "--profile" => { run.profile = args.get(i + 1).cloned(); i += 2; }
            "--shadow" => { run.shadow = args.get(i + 1).cloned(); i += 2; }
            "--sequential" => { run.parallel = false; i += 1; }
            "--dry" => { run.dry = true; i += 1; }
            other => { words.push(other.to_string()); i += 1; }
        }
    }
    run.goal = words.join(" ");
    run
}

fn main() {
    let _vault = penelope_core::policy::ExitGuard;          // the placeholder table of the privacy policy goes with the program
    penelope_core::scratch::install();                     // before any thread: it sets TMPDIR for this program and its children
    timing::start();
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut root_arg = None;
    // A `--root` after `--` belongs to the server that `penelope mitos bridge` starts.
    let own_flags = args.iter().position(|a| a == "--").unwrap_or(args.len());
    if let Some(i) = args[..own_flags].iter().position(|a| a == "--root") {
        if i + 1 < args.len() {
            root_arg = Some(args[i + 1].clone());
            args.drain(i..i + 2);
        }
    }
    // A leading slash is allowed at the top level too: `penelope /orchestrate ...`, `/cost`, `/login`.
    if let Some(first) = args.first_mut() {
        if let Some(rest) = first.strip_prefix('/') {
            if !rest.is_empty() {
                *first = rest.to_string();
            }
        }
    }
    let cmd = args.first().map(String::as_str).unwrap_or("chat");
    if cmd == "-h" || cmd == "--help" || cmd == "help" {
        if let Some(topic) = args.get(1).filter(|a| !a.starts_with('-')) {
            print_subcommand_help(topic);
        } else {
            println!("{}", HELP);
        }
        return;
    }
    if args.iter().skip(1).take_while(|a| *a != "--").any(|a| a == "-h" || a == "--help") && cmd != "ask" {
        print_subcommand_help(cmd);
        return;
    }
    if cmd == "--version" || cmd == "-V" || cmd == "version" {
        println!("penelope {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if needs_account(cmd) {
        let interactive = cmd == "chat" || (cmd == "agents" && args.len() == 1);
        if let Err(e) = login_anim::require_account(interactive) {
            loom::warn(&e);
            std::process::exit(1);
        }
        if interactive {
            penelope_core::release::refresh_in_background();
        }
    }
    if cmd == "init" {
        let cwd = match std::env::current_dir() {
            Ok(d) => d,
            Err(e) => { loom::warn(&format!("cannot read current directory: {}", e)); std::process::exit(1); }
        };
        let root = cwd.join(".penelope");
        let seeded = config::seed_from_home(&root);
        let ctx = config::load(&root);
        if seeded {
            loom::say("settings copied from ~/.penelope/config.json");
        }
        memory::Memory::open(&ctx.root);
        runtime_ignore::ensure(&ctx.root);
        loom::say(&format!("ready: {}", root.display()));
        loom::say("next: run 'penelope setup' to pick a model, or 'penelope' to start");
        return;
    }
    if cmd == "setup" {
        // The settings go to the folder penelope would use here. `--here` makes a .penelope folder in this directory first.
        let root = if args.iter().any(|a| a == "--here") {
            match std::env::current_dir() {
                Ok(d) => d.join(".penelope"),
                Err(e) => { loom::warn(&format!("cannot read current directory: {}", e)); std::process::exit(1); }
            }
        } else {
            config::find_root(root_arg.as_deref())
        };
        config::seed_from_home(&root);
        let mut ctx = config::load(&root);
        ctx.cfg = setup::wizard(&mut std::io::stdin().lock(), &mut std::io::stdout(), ctx.cfg.clone());
        match config::save_persistent(&ctx) {
            Ok(()) => loom::say(&format!("saved: {}", root.join("config.json").display())),
            Err(e) => { loom::warn(&e); std::process::exit(1); }
        }
        if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
            let m = &ctx.cfg["main"];
            let needs_login = if llm::kind_of(m) == "claude-cli" {
                config::which("claude").is_some() && !auth::claude_status().starts_with("claude: signed in")
            } else {
                providers::of(m).map(|p| providers::state_of(p) == "no key").unwrap_or(false)
            };
            if needs_login {
                let pname = providers::of(m).map(|p| p.name).unwrap_or("claude-cli");
                print!("Log in / enter API key for {} now? [Y/n] ", pname);
                let _ = std::io::stdout().flush();
                let mut ans = String::new();
                if std::io::stdin().read_line(&mut ans).is_ok()
                    && !matches!(ans.trim().to_ascii_lowercase().as_str(), "n" | "no")
                {
                    let target = if pname == "claude-cli" { "claude" } else { pname };
                    match auth::login(target) {
                        Ok(msg) => loom::say(&msg),
                        Err(e) => loom::warn(&e),
                    }
                }
            }
        }
        return;
    }
    let mut ctx = {
        let _t = timing::span("config load");
        config::load(&config::find_root(root_arg.as_deref()))
    };
    claudecli::configure(&ctx.cfg);
    // servers allowed before the approval record existed are taken over once, before anything can add one
    penelope_core::mcpapproval::adopt(&ctx);
    reports::install_panic_hook();
    ask_for_reports(&mut ctx, cmd);
    // The sender does not start for `reports` (a switch-off must run before anything leaves) or for help and version.
    if !matches!(cmd, "reports" | "help" | "--help" | "-h" | "version" | "--version" | "-V") {
        reports::flush_async();
    }
    // A board older than board.ttl_hours is consolidated before the command runs. Stdout stays free: a protocol server
    // and a JSON stream read it.
    if !matches!(cmd, "board" | "mcp" | "acp" | "mitos") {
        if let Some(report) = board::consolidate_if_due(&ctx) {
            eprintln!("penelope: the whiteboard was consolidated. {}", report.text().lines().next().unwrap_or(""));
        }
    }
    match cmd {
        "tools" => print!("{}", tools_table(&ctx)),
        "tool" => match args.get(1).map(String::as_str) {
            Some("list") | None => print!("{}", forge::list(&ctx)),
            Some("call") if args.len() >= 3 => {
                let payload: serde_json::Value = args.get(3).and_then(|j| serde_json::from_str(j).ok()).unwrap_or_else(|| serde_json::json!({}));
                let (text, ok) = cli_tool_call(&ctx, &args[2], &payload);
                if ok {
                    println!("{}", text);
                } else {
                    loom::warn(&text);
                    std::process::exit(1);
                }
            }
            _ => print!("{}", forge::list(&ctx)),
        },
        // `penelope error TEXT`: the person reports a bug of the harness; the Blob argos fixes it in the background.
        "error" => match args.get(1).map(String::as_str) {
            None | Some("list") => print!("{}", penelope_core::bugs::list_text(30)),
            Some("show") => match args.get(2).and_then(|id| penelope_core::bugs::get(id)) {
                Some(r) => println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default()),
                None => {
                    loom::warn("error show: no report with this id. penelope error list shows them.");
                    std::process::exit(2);
                }
            },
            Some(_) => {
                let text = args[1..].join(" ");
                let context = serde_json::json!({"from": "penelope error", "cwd": std::env::current_dir().map(|d| d.display().to_string()).unwrap_or_default(), "version": env!("CARGO_PKG_VERSION")});
                match penelope_core::bugs::report(&text, "person", &context) {
                    Ok(r) => println!("{}", penelope_core::bugs::receipt(&r)),
                    Err(e) => {
                        loom::warn(&e);
                        std::process::exit(2);
                    }
                }
            }
        },
        "workflow" => match args.get(1).map(String::as_str) {
            Some("run") if args.len() >= 3 => {
                let name = args[2].clone();
                let yes = args.iter().any(|a| a == "--yes");
                let resume = args.iter().position(|a| a == "--resume")
                    .and_then(|i| args.get(i + 1)).cloned();
                let ask = if yes { None } else {
                    Some(Box::new(|questions: &[serde_json::Value]| {
                        for q in questions {
                            println!("{}", q["question"].as_str().unwrap_or("start?"));
                        }
                        let mut line = String::new();
                        std::io::stdin().read_line(&mut line).map_err(|e| e.to_string())?;
                        Ok(vec![serde_json::json!(line.trim().eq_ignore_ascii_case("y") || line.trim().eq_ignore_ascii_case("yes"))])
                    }) as Box<dyn FnMut(&[serde_json::Value]) -> Result<Vec<serde_json::Value>, String>>)
                };
                let arg_json = match args.iter().position(|a| a == "--args") {
                    Some(i) => {
                        let raw = args.get(i + 1).cloned().unwrap_or_default();
                        match serde_json::from_str::<serde_json::Value>(&raw) {
                            Ok(v) if v.is_object() => v,
                            Ok(_) => { loom::warn("--args needs a JSON object"); std::process::exit(2); }
                            Err(e) => { loom::warn(&format!("--args is not JSON: {}", e)); std::process::exit(2); }
                        }
                    }
                    None => serde_json::json!({}),
                };
                let budget_eur = match args.iter().position(|a| a == "--budget") {
                    Some(i) => match args.get(i + 1).and_then(|b| b.replace(',', ".").parse::<f64>().ok()).filter(|b| b.is_finite() && *b >= 0.0) {
                        Some(b) => b,
                        None => { loom::warn("--budget needs a euro amount, 0 or more"); std::process::exit(2); }
                    },
                    None => 0.0,
                };
                let options = workflows::RunOptions { confirm: !yes, ask, args: arg_json, resume_id: resume, budget_eur, ..Default::default() };
                let path = std::path::Path::new(&name);
                let out = if path.is_file() { workflows::run(&ctx, path, options) } else { workflows::run_named(&ctx, &name, options) };
                match out {
                    Ok(r) => println!("workflow {} done: {:.4} EUR, {} tokens, journal {}", r.id, r.eur, r.tokens, r.journal.display()),
                    Err(e) => { loom::warn(&e); std::process::exit(2); }
                }
            }
            Some("list") | None => {
                println!("{}", workflows::list_text(&ctx));
            }
            Some("runs") => {
                for (id, state) in workflows::runs(&ctx) { println!("{}  {}", id, state); }
            }
            Some("status") if args.len() >= 3 => match workflows::status(&ctx, &args[2]) {
                Ok(t) => print!("{}", t),
                Err(e) => { loom::warn(&e); std::process::exit(2); }
            },
            Some("stop") if args.len() >= 3 => match workflows::stop(&ctx, &args[2]) {
                Ok(t) => println!("{}", t),
                Err(e) => { loom::warn(&e); std::process::exit(2); }
            },
            // An unknown verb (new, delete, validate) or a missing ID is an error: exit 2, so a script sees that nothing ran.
            Some(other) => {
                loom::warn(&format!("workflow {}: unknown command or missing name or ID. usage: penelope workflow run NAME|FILE [--yes] [--resume ID] [--args JSON] [--budget EUR] | list | runs | status ID | stop ID. A new workflow comes from the chat tool workflow_new.", other));
                std::process::exit(2);
            }
        },
        "route" if args.get(1).map(String::as_str) == Some("explain") => print!("{}", penelope_core::delegate::explain(&ctx, &args[2..].join(" "))),
        "route" => print!("{}", route_text(&ctx)),
        "mode" => {
            match args.get(1) {
                Some(name) => match mode::apply(&mut ctx, name) {
                    Ok(text) => println!("{}", text),
                    Err(e) => { loom::warn(&e); std::process::exit(2); }
                },
                None => print!("{}", mode::report(&ctx)),
            }
        }
        "screen" => {
            let action = args.get(1).cloned().unwrap_or_else(|| "tools".to_string());
            if action == "grant" {
                // The release is a decision of the person and lives in the memory of the process the person talks to:
                // the desktop app, or /screen grant in the terminal interface. A command of this process could not hand
                // it to another process, and a model could run any command here.
                loom::warn("NOT released. The person releases the cursor in the desktop app or with /screen grant in the terminal interface (penelope).");
                std::process::exit(2);
            } else if action == "revoke" {
                loom::warn("The release lives in the app or the terminal interface. Take it back there: /screen revoke.");
                std::process::exit(2);
            } else if action == "status" {
                println!("{}", cursor::status_text());
            } else if action == "hosts" {
                let entry = args.get(3).cloned().unwrap_or_default();
                let done = match args.get(2).map(String::as_str) {
                    None | Some("list") => Ok(webhosts::entries(&ctx).join(",")),
                    Some("add") => webhosts::add(&ctx, &entry),
                    Some("remove") => webhosts::remove(&ctx, &entry),
                    Some(_) => Err("usage: penelope screen hosts [list | add HOST | remove HOST]   (HOST: example.org, *.example.org, or * for every public website)".to_string()),
                };
                match done {
                    Ok(list) if list.is_empty() => println!("no websites yet; the browser asks for each new one"),
                    Ok(list) => println!("{}", list.replace(',', "\n")),
                    Err(e) => { loom::warn(&e); std::process::exit(2); }
                }
            } else if action == "launch" {
                let program = args[2..].join(" ");
                match screen::tool(&ctx, &serde_json::json!({"action": "launch", "program": program})) {
                    Ok(text) => println!("{}", text),
                    Err(e) => { loom::warn(&e); std::process::exit(2); }
                }
            } else if action == "desktop-click" {
                let find = args[2..].join(" ");
                if find.trim().is_empty() {
                    loom::warn("usage: penelope screen desktop-click TEXT (screencodec.desktop must be on)");
                    std::process::exit(2);
                }
                match screen::desktop_click_text(&ctx, &find) {
                    Ok(text) => println!("{}", text),
                    Err(e) => { loom::warn(&e); std::process::exit(2); }
                }
            } else if action == "demo" {
                let url = args.get(2).cloned().unwrap_or_default();
                let task = args.iter().position(|a| a == "--task").and_then(|i| args.get(i + 1)).cloned().unwrap_or_else(|| "read this page".to_string());
                let open = screen::tool(&ctx, &serde_json::json!({"action": "open", "url": url, "task": task, "level": "lean"}));
                match open {
                    Ok(text) => println!("{}", text),
                    Err(e) => { loom::warn(&e); std::process::exit(2); }
                }
                match screen::tool(&ctx, &serde_json::json!({"action": "snapshot", "level": "lean"})) {
                    Ok(text) => println!("\n--- the same process, snapshot ---\n{}", text),
                    Err(e) => loom::warn(&e),
                }
            } else if action == "video" {
                let payload = match parse_screen_video_args(args.get(2..).unwrap_or(&[])) {
                    Ok(p) => p,
                    Err(e) => { loom::warn(&e); std::process::exit(2); }
                };
                match screen::tool(&ctx, &payload) {
                    Ok(text) => println!("{}", text),
                    Err(e) => { loom::warn(&e); std::process::exit(2); }
                }
            } else {
                let mut payload: serde_json::Value = args.get(2).and_then(|j| serde_json::from_str(j).ok()).unwrap_or_else(|| serde_json::json!({}));
                payload["action"] = serde_json::json!(action);
                match screen::tool(&ctx, &payload) {
                    Ok(text) => println!("{}", text),
                    Err(e) => { loom::warn(&e); std::process::exit(2); }
                }
            }
        }
        "bot" => match penelope_core::bots::cli(&mut ctx, &args[1..]) {
            Ok(text) => println!("{}", text),
            Err(e) => { loom::warn(&e); std::process::exit(2); }
        },
        "cursor" if args.get(1).map(String::as_str) == Some("selftest") => {
            // Moves the real pointer 1 px and back. Only a person types this.
            match cursor::selftest(&ctx) {
                Ok(text) => println!("{}", text),
                Err(e) => { loom::warn(&e); std::process::exit(2); }
            }
        }
        "cursor" if args.get(1).map(String::as_str) == Some("backend") => println!("{}", cursor::backend(&ctx).0),
        "cursor" => {
            let number = |i: usize| -> Result<i64, String> {
                match args.get(i) {
                    None => Ok(0),
                    Some(n) if n.starts_with("--") => Ok(0),
                    Some(n) => n.parse().map_err(|_| format!("usage: penelope cursor X Y [--click] (X and Y are whole numbers, got {})", n)),
                }
            };
            let (x, y) = match (number(1), number(2)) {
                (Ok(x), Ok(y)) => (x, y),
                (Err(e), _) | (_, Err(e)) => { loom::warn(&e); std::process::exit(2); }
            };
            let click = args.iter().any(|a| a == "--click");
            match cursor::tool(&ctx, &serde_json::json!({"x": x, "y": y, "click": click})) {
                Ok(text) => println!("{}", text),
                Err(e) => { loom::warn(&e); std::process::exit(2); }
            }
        }
        "cluster" => {
            let verb = args.get(1).map(String::as_str).unwrap_or("");
            match verb {
                "list" | "" => print!("{}", clusters::status_text(&ctx, None)),
                "status" => match clusters::status_checked(&ctx, args.get(2).map(String::as_str)) {
                    Ok(text) => print!("{}", text),
                    Err(e) => { loom::warn(&e); std::process::exit(2); }
                },
                "dump" => {
                    let id = args.get(2).cloned().unwrap_or_default();
                    if id.is_empty() { loom::warn("usage: penelope cluster dump ID"); std::process::exit(2); }
                    print!("{}", clusters::dump(&ctx, &id));
                }
                "profiles" => print!("{}", clusters::profiles_text(&ctx)),
                "steer" => {
                    let (id, part) = (args.get(2).cloned().unwrap_or_default(), args.get(3).cloned().unwrap_or_default());
                    let text = args.iter().skip(4).cloned().collect::<Vec<_>>().join(" ");
                    if id.is_empty() || part.is_empty() || text.trim().is_empty() { loom::warn("usage: penelope cluster steer ID PART TEXT"); std::process::exit(2); }
                    match clusters::steer(&ctx, &id, &part, &text) {
                        Ok(text) => println!("{}", text),
                        Err(e) => { loom::warn(&e); std::process::exit(2); }
                    }
                }
                "resume" => {
                    let (id, part) = (args.get(2).cloned().unwrap_or_default(), args.get(3).cloned().unwrap_or_default());
                    if id.is_empty() || part.is_empty() { loom::warn("usage: penelope cluster resume ID PART [TEXT]"); std::process::exit(2); }
                    match clusters::resume(&ctx, &id, &part, &args.iter().skip(4).cloned().collect::<Vec<_>>().join(" ")) {
                        Ok(text) => println!("{}", text),
                        Err(e) => { loom::warn(&e); std::process::exit(2); }
                    }
                }
                "tail" => {
                    let (id, part) = (args.get(2).cloned().unwrap_or_default(), args.get(3).cloned().unwrap_or_default());
                    if id.is_empty() || part.is_empty() { loom::warn("usage: penelope cluster tail ID PART [LINES]"); std::process::exit(2); }
                    let lines = args.get(4).and_then(|n| n.parse().ok()).unwrap_or(20);
                    match clusters::part_tail(&ctx, &id, &part, lines) {
                        Ok(text) => println!("{}", text),
                        Err(e) => { loom::warn(&e); std::process::exit(2); }
                    }
                }
                "handoffs" => print!("{}", penelope_core::modes::cards_text(&ctx)),
                "handoff" => {
                    let fork = args.iter().any(|a| a == "--fork");
                    let nowait = args.iter().any(|a| a == "--no-wait");
                    let words: Vec<&String> = args.iter().skip(2).filter(|a| !a.starts_with("--")).collect();
                    let (to, task) = (words.first().map(|s| s.to_string()).unwrap_or_default(), words.iter().skip(1).map(|s| s.as_str()).collect::<Vec<_>>().join(" "));
                    if to.is_empty() || task.trim().is_empty() { loom::warn("usage: penelope cluster handoff MODE TASK [--fork] [--no-wait]"); std::process::exit(2); }
                    match penelope_core::modes::hand_off(&ctx, &serde_json::json!({"to_mode": to, "task": task, "fork": fork, "wait": !nowait})) {
                        Ok(text) => {
                            println!("{}", text);
                            // A process that ends takes its background thread with it: wait for the card.
                            if nowait {
                                if let Some(id) = text.split_whitespace().find(|w| w.starts_with("hc-")) {
                                    if let Some(card) = penelope_core::modes::wait_card(&ctx, id.trim_end_matches(['.', ',']), 600) {
                                        println!("{} {}: {}", card["id"].as_str().unwrap_or(""), card["state"].as_str().unwrap_or(""), card["summary"].as_str().unwrap_or(""));
                                    }
                                }
                            }
                        }
                        Err(e) => { loom::warn(&e); std::process::exit(2); }
                    }
                }
                "events" => {
                    let id = args.get(2).cloned().unwrap_or_default();
                    if id.is_empty() { loom::warn("usage: penelope cluster events ID"); std::process::exit(2); }
                    match clusters::events_text(&ctx, &id) {
                        Ok(text) => print!("{}", text),
                        Err(e) => { loom::warn(&e); std::process::exit(2); }
                    }
                }
                "cards" => print!("{}", penelope_core::board::cards_text(&ctx)),
                "send" => {
                    let (id, part) = (args.get(2).cloned().unwrap_or_default(), args.get(3).cloned().unwrap_or_default());
                    let text = args.iter().skip(4).cloned().collect::<Vec<_>>().join(" ");
                    if id.is_empty() || part.is_empty() || text.trim().is_empty() { loom::warn("usage: penelope cluster send ID PART TEXT"); std::process::exit(2); }
                    match clusters::send_card(&ctx, &id, &part, &text, &[]) {
                        Ok(text) => println!("{}", text),
                        Err(e) => { loom::warn(&e); std::process::exit(2); }
                    }
                }
                "veto" => {
                    let card = args.get(2).cloned().unwrap_or_default();
                    if card.is_empty() { loom::warn("usage: penelope cluster veto CARD"); std::process::exit(2); }
                    match clusters::veto_card(&ctx, &card) {
                        Ok(text) => println!("{}", text),
                        Err(e) => { loom::warn(&e); std::process::exit(2); }
                    }
                }
                "kill" => {
                    let id = args.get(2).cloned().unwrap_or_default();
                    if id.is_empty() { loom::warn("usage: penelope cluster kill ID"); std::process::exit(2); }
                    println!("{}", clusters::kill(&ctx, &id));
                }
                "respawn" => {
                    let id = args.get(2).cloned().unwrap_or_default();
                    if id.is_empty() { loom::warn("usage: penelope cluster respawn ID [EXTRA]"); std::process::exit(2); }
                    println!("{}", clusters::respawn(&ctx, &id, &args.iter().skip(3).cloned().collect::<Vec<_>>().join(" ")));
                }
                "switch" => {
                    let sequential = args.iter().any(|a| a == "--sequential");
                    let kv = args.iter().position(|a| a == "--kv").and_then(|i| args.get(i + 1)).and_then(|v| v.parse().ok())
                        .unwrap_or(clusters::SWITCH_KV_TOKENS_DESKTOP);
                    let tokens = args.iter().position(|a| a == "--tokens").and_then(|i| args.get(i + 1)).and_then(|v| v.parse().ok());
                    let text = args.iter().skip(2).filter(|a| !a.starts_with("--") && a.parse::<usize>().is_err())
                        .cloned().collect::<Vec<_>>().join(" ");
                    print!("{}", clusters::switch_text(tokens, &text, sequential, kv));
                }
                "advise" => {
                    let apply = args.iter().skip(2).any(|a| a == "--apply");
                    let name = args.iter().skip(2).map(String::as_str)
                        .find(|a| !a.starts_with("--") && !a.trim().is_empty());
                    if apply {
                        match clusters::advise_apply(&ctx, name) {
                            Ok(text) => print!("{}", text),
                            Err(e) => { loom::warn(&e); std::process::exit(2); }
                        }
                    } else {
                        match clusters::advise_text(&ctx, name) {
                            Ok(text) => print!("{}", text),
                            Err(e) => { loom::warn(&e); std::process::exit(2); }
                        }
                    }
                }
                "profile" => {
                    let name = args.get(2).cloned().unwrap_or_default();
                    if name.is_empty() { loom::warn("usage: penelope cluster profile NAME [JSON]"); std::process::exit(2); }
                    let fields = match args.get(3) {
                        Some(text) => match serde_json::from_str::<serde_json::Value>(text) {
                            Ok(value) => value,
                            Err(e) => { loom::warn(&format!("the profile fields are not JSON: {}", e)); std::process::exit(2); }
                        },
                        None => serde_json::json!({}),
                    };
                    match clusters::profile_upsert(&ctx, &name, &fields) {
                        Ok(text) => println!("{}", text),
                        Err(e) => { loom::warn(&e); std::process::exit(2); }
                    }
                }
                "run" => {
                    let ClusterRun { profile, shadow, parallel, dry, goal } = parse_cluster_run(&args[2..]);
                    if dry {
                        if let Some(name) = shadow.as_deref().filter(|s| !s.trim().is_empty()) {
                            if let Err(e) = clusters::profile(&ctx, name) {
                                loom::warn(&format!("--shadow {}: {}", name, e));
                                std::process::exit(2);
                            }
                        }
                        match clusters::dry_run(&ctx, &goal, profile.as_deref()) {
                            Ok(text) => {
                                print!("{}", text);
                                if let Some(name) = shadow.as_deref().filter(|s| !s.trim().is_empty()) {
                                    println!("  shadow: {} would run beside the first cluster on the same task; its files are never merged.", name);
                                }
                            }
                            Err(e) => { loom::warn(&e); std::process::exit(2); }
                        }
                    } else {
                        if goal.trim().is_empty() { loom::warn("usage: penelope cluster run GOAL [--profile NAME] [--shadow PROFILE] [--dry] [--sequential]"); std::process::exit(2); }
                        match clusters::orchestrate_with(&ctx, &goal, profile.as_deref(), parallel, shadow.as_deref()) {
                            Ok(text) => println!("{}", text),
                            Err(e) => { loom::warn(&e); std::process::exit(2); }
                        }
                    }
                }
                other => {
                    // A bare word after cluster is the goal, not a verb.
                    let goal = args[1..].join(" ");
                    if other.starts_with('-') || goal.trim().is_empty() {
                        loom::warn("usage: penelope cluster run GOAL [--profile NAME] [--shadow PROFILE] [--dry] | list | status [ID] | dump ID | respawn ID [EXTRA] | cards | send ID PART TEXT | veto CARD | steer ID PART TEXT | resume ID PART [TEXT] | tail ID PART [LINES] | events ID | handoff MODE TASK [--fork] [--no-wait] | handoffs | advise [NAME] [--apply] | profile NAME [JSON] | profiles | kill ID");
                        std::process::exit(2);
                    }
                    match clusters::orchestrate(&ctx, &goal, None, true) {
                        Ok(text) => println!("{}", text),
                        Err(e) => { loom::warn(&e); std::process::exit(2); }
                    }
                }
            }
        }
        "privacy" if args.get(1).map(String::as_str) == Some("policy") => match penelope_core::policy::cli(&ctx, &args[2..]) {
            Ok(text) => print!("{}", text),
            Err(e) => { loom::warn(&e); std::process::exit(2); }
        },
        "privacy" => match privacy_bench::cli(&ctx, &args[1..]) {
            Ok(text) => print!("{}", text),
            Err(e) => { loom::warn(&e); std::process::exit(2); }
        },
        "git" => match penelope_core::git::cli(&ctx, &args[1..]) {
            Ok(text) => print!("{}", text),
            Err(e) => { loom::warn(&e); std::process::exit(2); }
        },
        "pr" => match penelope_core::git::pr_cli(&ctx, &args[1..]) {
            Ok(text) => print!("{}", text),
            Err(e) => { loom::warn(&e); std::process::exit(2); }
        },
        "access" => match penelope_core::access::cli(&mut ctx, &args[1..]) {
            Ok(text) => print!("{}", if text.ends_with('\n') { text } else { format!("{}\n", text) }),
            Err(e) => { loom::warn(&e); std::process::exit(2); }
        },
        "permissions" => match penelope_core::permissions::cli(&ctx, &args[1..]) {
            Ok(text) => print!("{}", if text.ends_with('\n') { text } else { format!("{}\n", text) }),
            Err(e) => { loom::warn(&e); std::process::exit(2); }
        },
        "factory" => match factories::cli(&ctx, &args[1..]) {
            Ok(text) => print!("{}", if text.is_empty() || text.ends_with('\n') { text } else { format!("{}\n", text) }),
            Err(e) => { loom::warn(&e); std::process::exit(2); }
        },
        "cloud" => match penelope_core::cloud::cli(&ctx, &args[1..]) {
            Ok(text) => print!("{}", if text.is_empty() || text.ends_with('\n') { text } else { format!("{}\n", text) }),
            Err(e) => { loom::warn(&e); std::process::exit(2); }
        },
        "coop" => match penelope_core::coop::cli(&ctx, &args[1..]) {
            Ok(text) => print!("{}", if text.is_empty() || text.ends_with('\n') { text } else { format!("{}\n", text) }),
            Err(e) => { loom::warn(&e); std::process::exit(2); }
        },
        "triangle" => match triangle_cmd::run(&ctx, &args[1..]) {
            Ok(text) => print!("{}", if text.is_empty() || text.ends_with('\n') { text } else { format!("{}\n", text) }),
            Err(e) => { loom::warn(&e); std::process::exit(2); }
        },
        "thalamos" => match thalamos_cmd::run(&ctx, &args[1..]) {
            Ok(text) => print!("{}", if text.is_empty() || text.ends_with('\n') { text } else { format!("{}\n", text) }),
            Err(e) => { loom::warn(&e); std::process::exit(2); }
        },
        "design" => match design_cmd::run(&ctx, &args[1..]) {
            Ok(design_cmd::DesignExit::Ok(text)) => {
                print!("{}", if text.is_empty() || text.ends_with('\n') { text } else { format!("{}\n", text) });
            }
            Ok(design_cmd::DesignExit::GateFailed(text)) => {
                print!("{}", if text.is_empty() || text.ends_with('\n') { text } else { format!("{}\n", text) });
                std::process::exit(1);
            }
            Err(e) => { loom::warn(&e); std::process::exit(2); }
        },
        "mod" => match mod_cli(&ctx, &args[1..]) {
            Ok(text) => print!("{}", if text.ends_with('\n') { text } else { format!("{}\n", text) }),
            Err(e) => { loom::warn(&e); std::process::exit(2); }
        },
        "app" => match apps::cli(&ctx, &args[1..]) {
            Ok(text) => print!("{}", if text.is_empty() || text.ends_with('\n') { text } else { format!("{}\n", text) }),
            Err(e) => { loom::warn(&e); std::process::exit(2); }
        },
        "task" | "tasks" => match penelope_core::tasks::cli(&ctx, &args[1..]) {
            Ok(text) => print!("{}", if text.is_empty() || text.ends_with('\n') { text } else { format!("{}\n", text) }),
            Err(e) => { loom::warn(&e); std::process::exit(2); }
        },
        "agents" | "teams" | "team" if matches!(args.get(1).map(String::as_str), Some("persist" | "serve")) => {
            match penelope_core::blobservice::command(&ctx, cmd, &args[1..]) {
                Ok(text) => if !text.is_empty() { println!("{}", text) },
                Err(e) => { loom::warn(&e); std::process::exit(2); }
            }
        }
        "agents" if args.get(1).map(String::as_str) == Some("chat") => {
            let name = args.get(2).map(String::as_str).unwrap_or("").trim_start_matches('$').to_string();
            if name.is_empty() {
                loom::warn("usage: penelope agents chat NAME \"TEXT\"  |  penelope agents chat NAME --inbox");
                std::process::exit(2);
            }
            if args.iter().any(|a| a == "--inbox") {
                match penelope_core::agentchat::drain_inbox(&ctx, &name) {
                    Ok(text) => println!("{}", text),
                    Err(e) => { loom::warn(&e); std::process::exit(2); }
                }
            } else {
                let quiet = args[3..].iter().any(|a| a == "-q" || a == "--quiet");
                let text = args[3..].iter().filter(|a| *a != "-q" && *a != "--quiet").cloned().collect::<Vec<_>>().join(" ");
                if text.trim().is_empty() {
                    loom::warn("usage: penelope agents chat NAME [-q|--quiet] \"TEXT\"");
                    std::process::exit(2);
                }
                let mut last = String::new();
                let out = penelope_core::agentchat::send_message_report(&ctx, &name, &text, None, &mut |e| match e {
                    backend::Event::ToolStart { name, detail, .. } if !quiet => eprintln!("  · {} {}", name, detail),
                    backend::Event::Text(t) => last = t,
                    _ => {}
                });
                match out {
                    Ok(r) => {
                        println!("{}", if last.is_empty() { r.text } else { last });
                        if !quiet { eprintln!("{} tokens in, {} out, {:.4} EUR", r.tokens_in, r.tokens_out, r.eur); }
                    }
                    Err(e) => { loom::warn(&e); std::process::exit(2); }
                }
            }
        }
        "teams" | "team" => teams_command(&ctx, &args[1..]),
        "agents" if args.get(1).map(String::as_str) == Some("guard-team") => match penelope_core::guardteam::cli(&ctx, &args[2..]) {
            Ok(text) => println!("{}", text),
            Err(e) => { loom::warn(&e); std::process::exit(2); }
        },
        "agents" if args.get(1).map(String::as_str) == Some("import") => match penelope_core::agentfiles::cli(&ctx, &args[2..]) {
            Ok(text) => print!("{}", if text.is_empty() || text.ends_with('\n') { text } else { format!("{}\n", text) }),
            Err(e) => { loom::warn(&e); std::process::exit(2); }
        },
        "agents" if args.get(1).map(String::as_str) == Some("list") => print!("{}", format_agents_table(&ctx)),
        "agents" if args.get(1).map(String::as_str) == Some("archive") => {
            let name = args.get(2).map(String::as_str).unwrap_or("");
            if name.is_empty() { loom::warn("usage: penelope agents archive NAME"); std::process::exit(2); }
            match agents::set_archived(&ctx, name, true) {
                Ok(()) => println!("archived ${}", name),
                Err(e) => { loom::warn(&e); std::process::exit(2); }
            }
        }
        "agents" if args.get(1).map(String::as_str) == Some("unarchive") => {
            let name = args.get(2).map(String::as_str).unwrap_or("");
            if name.is_empty() { loom::warn("usage: penelope agents unarchive NAME"); std::process::exit(2); }
            match agents::set_archived(&ctx, name, false) {
                Ok(()) => println!("restored ${}", name),
                Err(e) => { loom::warn(&e); std::process::exit(2); }
            }
        }
        "agents" if args.get(1).map(String::as_str) == Some("resume") => {
            let name = args.get(2).map(String::as_str).unwrap_or("").trim_start_matches('$');
            if name.is_empty() { loom::warn("usage: penelope agents resume NAME [\"TEXT\"]"); std::process::exit(2); }
            if let Err(e) = penelope_core::agentchat::resume_after_human(&ctx, name) {
                loom::warn(&e);
                if args.get(3).is_none() { std::process::exit(2); }
            }
            let msg = args.get(3).map(String::as_str).unwrap_or(penelope_core::agentchat::RESUME_TEXT);
            match penelope_core::agentchat::send_message_report(&ctx, name, msg, None, &mut |_| {}) {
                Ok(r) => println!("{}", r.text),
                Err(e) => { loom::warn(&e); std::process::exit(2); }
            }
        }
        "agents" if args.get(1).map(String::as_str) == Some("new") => match agents_new_cli(&ctx, &args[2..]) {
            Ok(text) => println!("{}", text),
            Err(e) => { loom::warn(&e); std::process::exit(2); }
        },
        "agents" if args.get(1).map(String::as_str) == Some("add") => {
            let Some(file) = args.get(2).filter(|a| !a.starts_with("--")) else {
                loom::warn("usage: penelope agents add FILE|DIR [--desktop] [--mcp] [--vault]");
                std::process::exit(2);
            };
            match agents::add_file(&ctx, std::path::Path::new(file), args.iter().any(|a| a == "--desktop"), args.iter().any(|a| a == "--mcp"), args.iter().any(|a| a == "--vault")) {
                Ok(text) => println!("{}", text),
                Err(e) => { loom::warn(&e); std::process::exit(2); }
            }
        }
        "agents" if args.get(1).map(String::as_str) == Some("capacity") => {
            let cap = agents::probe_desktop_capacity(&ctx);
            println!("{}", cap["reason"].as_str().unwrap_or(""));
            println!("tier: {} · max_virtual_desktops: {} · active: {}",
                cap["tier"].as_str().unwrap_or("?"),
                cap["max_virtual_desktops"].as_u64().unwrap_or(0),
                cap["active_virtual_desktops"].as_u64().unwrap_or(0));
        }
        "agents" if args.get(1).map(String::as_str) == Some("desktop") => {
            let name = args.get(2).map(String::as_str).unwrap_or("");
            let on = args.get(3).map(String::as_str).unwrap_or("");
            if name.is_empty() || !matches!(on, "on" | "off") {
                loom::warn("usage: penelope agents desktop NAME on|off");
                std::process::exit(2);
            }
            match agents::set_virtual_desktop(&ctx, name, on == "on") {
                Ok(res) => println!("${} virtual_desktop={}\n{}", name, on, res["capacity"]["reason"].as_str().unwrap_or("")),
                Err(e) => { loom::warn(&e); std::process::exit(2); }
            }
        }
        "agents" if args.get(1).map(String::as_str) == Some("user-desktop") => {
            let name = args.get(2).map(String::as_str).unwrap_or("");
            let on = args.get(3).map(String::as_str).unwrap_or("");
            if name.is_empty() || !matches!(on, "on" | "off") {
                loom::warn("usage: penelope agents user-desktop NAME on|off");
                std::process::exit(2);
            }
            // The toggle lets an agent use the person's own desktop without a fresh release. It is a decision of the
            // person, so it is set in the terminal interface (/agents user-desktop NAME on|off) or the desktop app, in
            // process. A command of the plain CLI could be run by a model in a shell, with or without a terminal.
            loom::warn("NOT changed. Switch user-desktop in the terminal interface with /agents user-desktop NAME on|off, or in the desktop app.");
            std::process::exit(2);
        }
        "agents" if args.get(1).map(String::as_str) == Some("remove") => {
            let name = args.get(2).map(String::as_str).unwrap_or("");
            if name.is_empty() { loom::warn("usage: penelope agents remove NAME"); std::process::exit(2); }
            match agents::remove(&ctx, name) {
                Ok(()) => println!("removed ${}", name),
                Err(e) => { loom::warn(&e); std::process::exit(2); }
            }
        }
        "agents" => {
            if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() && !args.iter().any(|a| a == "--list") {
                ctx.cfg["_start_mode"] = serde_json::json!("agents");
                if let Err(e) = tui::run(ctx, None) {
                    loom::warn(&e);
                    std::process::exit(1);
                }
            } else {
                print!("{}", format_agents_table(&ctx));
            }
        }
        "skills" if args.len() > 1 => match penelope_core::skillcare::cli(&ctx, &args[1..]) {
            Ok(text) => print!("{}", if text.is_empty() || text.ends_with('\n') { text } else { format!("{}\n", text) }),
            Err(e) => { loom::warn(&e); std::process::exit(2); }
        },
        "skills" => print!("{}", skills_list(&ctx)),
        "run-agent" => {
            let name = args.get(1).cloned().unwrap_or_default();
            let goal = args.iter().position(|a| a == "--goal").and_then(|i| args.get(i + 1)).cloned().unwrap_or_default();
            if name.is_empty() || goal.is_empty() {
                loom::warn("usage: penelope run-agent NAME --goal TEXT");
                std::process::exit(2);
            }
            let Some(mut spec) = agents::load(&ctx, &name) else {
                loom::warn(&format!("no stored agent {} (penelope agents lists them; an orchestrate call with $name(goal=\"...\") stores one)", name));
                std::process::exit(2);
            };
            spec.goal = goal;
            match agents::run(&ctx, &spec) {
                Ok(text) => println!("{}", text),
                Err(e) => { loom::warn(&e); std::process::exit(2); }
            }
        }
        "orchestrate" => {
            let text = args[1..].join(" ");
            if text.trim().is_empty() {
                loom::warn("usage: penelope orchestrate \"$name(goal=\\\"...\\\")\" or a plain goal");
                std::process::exit(2);
            }
            let spec = match agents::parse(text.trim()) {
                Ok(spec) => spec,
                Err(_) => agents::Spec { name: "orchestrator".into(), role: "orchestrator".into(), thinking: "high".into(), goal: text.trim().to_string(),
                                         max_sub_agents: 3, max_parallel: 2, max_steps: 12, budget_eur: 0.0, model: String::new(), verify: ctx.cfg["agent_verify"].as_bool().unwrap_or(true), language: "en".into(), mcp: Vec::new(), ..agents::Spec::default() },
            };
            if let Err(e) = agents::save(&ctx, &spec) {
                loom::warn(&e);
            }
            match agents::run(&ctx, &spec) {
                Ok(text) => println!("{}", text),
                Err(e) => { loom::warn(&e); std::process::exit(2); }
            }
        }
        "brain" => {
            if args.iter().any(|a| a == "--write") {
                match brain::write_vault(&ctx) {
                    Ok((path, files)) => println!("{} files in {}. Open the folder as a vault in Obsidian.", files, brain::show(&path)),
                    Err(e) => { loom::warn(&e); std::process::exit(2); }
                }
            } else {
                print!("{}", brain::ascii(&ctx));
            }
        }
        "vault" => {
            let sub = args.get(1).map(String::as_str).unwrap_or("list");
            let vroot = penelope_core::vault::vault_root();
            let sdir = penelope_core::vault::secret_store_dir();
            match sub {
                "list" => match penelope_core::vault::list_sites_in(&vroot) {
                    Ok(sites) if sites.is_empty() => println!("no sites in vault ({}). Add one with: penelope vault add <slug>", vroot.display()),
                    Ok(sites) => {
                        for s in sites {
                            println!(
                                "{:<20} {:<26} mode={:<8} profile={:<18} hosts={}",
                                s.site,
                                s.base_url,
                                s.browser_mode,
                                s.browser_profile,
                                s.allowed_hosts.join(",")
                            );
                        }
                    }
                    Err(e) => { loom::warn(&e); std::process::exit(2); }
                },
                "show" => {
                    let slug = args.get(2).map(String::as_str).unwrap_or("");
                    if slug.is_empty() {
                        loom::warn("usage: penelope vault show <slug>");
                        std::process::exit(2);
                    }
                    match penelope_core::vault::read_site_in(&vroot, slug).and_then(|d| penelope_core::vault::render_site_markdown(&d)) {
                        Ok(md) => print!("{}", md),
                        Err(e) => { loom::warn(&e); std::process::exit(2); }
                    }
                }
                "add" => {
                    let slug = args.get(2).map(String::as_str).unwrap_or("");
                    if slug.is_empty() || slug.starts_with('-') {
                        loom::warn("usage: penelope vault add <slug> [--url URL] [--username USER] [--field password|totp|...] [--profile NAME] [--mode embedded|attach]");
                        std::process::exit(2);
                    }
                    let mut base_url: Option<String> = None;
                    let mut username: Option<String> = None;
                    let mut field = "password".to_string();
                    let mut profile: Option<String> = None;
                    let mut mode: Option<String> = None;
                    let mut i = 3usize;
                    while i < args.len() {
                        match args[i].as_str() {
                            "--url" if i + 1 < args.len() => { base_url = Some(args[i + 1].clone()); i += 2; }
                            "--username" if i + 1 < args.len() => { username = Some(args[i + 1].clone()); i += 2; }
                            "--field" if i + 1 < args.len() => { field = args[i + 1].clone(); i += 2; }
                            "--profile" if i + 1 < args.len() => { profile = Some(args[i + 1].clone()); i += 2; }
                            "--mode" if i + 1 < args.len() => { mode = Some(args[i + 1].clone()); i += 2; }
                            other => { loom::warn(&format!("vault add: unknown flag '{}'", other)); std::process::exit(2); }
                        }
                    }
                    let tty = std::io::stdin().is_terminal();
                    if tty {
                        eprint!("Enter secret for vault:{}.{} (hidden): ", slug, field);
                        let _ = std::io::stderr().flush();
                        #[cfg(unix)]
                        let _ = std::process::Command::new("stty").arg("-echo").status();
                    }
                    let mut secret = String::new();
                    let read_res = std::io::stdin().read_line(&mut secret);
                    if tty {
                        #[cfg(unix)]
                        let _ = std::process::Command::new("stty").arg("echo").status();
                        eprintln!();
                    }
                    if let Err(e) = read_res {
                        loom::warn(&format!("failed reading secret: {}", e));
                        std::process::exit(2);
                    }
                    let secret_trimmed = secret.trim_end_matches(&['\r', '\n'][..]);
                    match penelope_core::vault::cli_add_in(
                        &vroot,
                        &sdir,
                        slug,
                        base_url.as_deref(),
                        &field,
                        secret_trimmed,
                        mode.as_deref(),
                        profile.as_deref(),
                        username.as_deref(),
                    ) {
                        Ok((md_path, sref)) => {
                            println!("stored encrypted secret as {} (0600 credentials.enc)", sref);
                            println!("site playbook updated: {}", md_path.display());
                        }
                        Err(e) => { loom::warn(&e); std::process::exit(2); }
                    }
                }
                other => {
                    loom::warn(&format!("vault: unknown subcommand '{}'. Use: list, show <slug>, add <slug>", other));
                    std::process::exit(2);
                }
            }
        }
        "cost" => match args.iter().position(|a| a == "--session") {
            Some(at) => print!("{}", cost::session_report(&ctx, args.get(at + 1).map(String::as_str).unwrap_or(""))),
            None => print!("{}", cost::report(&ctx)),
        },
        "hooks" => print!("{}", penelope_core::hooks::report(&ctx)),
        "diff" => println!("{}", files::git_diff(&ctx)),
        "price" => {
            let parts: Vec<&str> = args[1..].iter().map(String::as_str).collect();
            let price_ok = |t: &str| t.parse::<f64>().map(|v| v.is_finite() && v >= 0.0).unwrap_or(false);
            if parts.len() != 3 || parts[0].trim().is_empty() || !price_ok(parts[1]) || !price_ok(parts[2]) {
                loom::warn("usage: penelope price MODEL INPUT OUTPUT (dollars per million tokens)");
                std::process::exit(2);
            }
            ctx.cfg["prices"][parts[0]] = serde_json::json!([parts[1].parse::<f64>().unwrap(), parts[2].parse::<f64>().unwrap()]);
            let _ = config::save_paths(&ctx, &[&["prices", parts[0]]]);
            println!("price for {}: {} / {} dollars per million tokens", parts[0], parts[1], parts[2]);
        }
        "consolidate" => {
            let users = last_session_users(&ctx);
            let ids = tools::consolidate(&ctx, &users);
            if ids.is_empty() { println!("no lasting rule found in the last session"); }
            for id in ids { println!("kept for every project: {}", id); }
        }
        "sleep" => {
            let verb = args.get(1).map(String::as_str).unwrap_or("run");
            if verb == "status" {
                match penelope_core::sleep::status(&ctx) {
                    Ok(st) => println!("{}", st.summary()),
                    Err(e) => { loom::warn(&e); std::process::exit(2); }
                }
            } else if verb == "run" || verb.starts_with('-') || args.len() == 1 {
                let start = if verb == "run" { 2 } else { 1 };
                let rest = &args[start..];
                let dry_run = rest.iter().any(|a| a == "--dry-run");
                let mut panto_task: Option<String> = None;
                let mut i = 0;
                while i < rest.len() {
                    if rest[i] == "--panto-task" {
                        let Some(val) = rest.get(i + 1).map(|s| s.trim()).filter(|s| !s.is_empty()) else {
                            loom::warn("usage: penelope sleep [run|status] [--panto-task <name>] [--dry-run]");
                            std::process::exit(2);
                        };
                        panto_task = Some(val.to_string());
                        i += 2;
                    } else if rest[i] == "--dry-run" {
                        i += 1;
                    } else {
                        loom::warn(&format!("sleep: unknown flag '{}'. usage: penelope sleep [run|status] [--panto-task <name>] [--dry-run]", rest[i]));
                        std::process::exit(2);
                    }
                }
                let opts = penelope_core::sleep::SleepOptions { dry_run, panto_task, tag: None };
                match penelope_core::sleep::run_consolidation(&ctx, opts) {
                    Ok(rep) => println!("{}", rep.summary()),
                    Err(e) => { loom::warn(&e); std::process::exit(2); }
                }
            } else {
                loom::warn(&format!("sleep: unknown command '{}'. usage: penelope sleep [run|status] [--panto-task <name>] [--dry-run]", verb));
                std::process::exit(2);
            }
        }
        "providers" => print!("{}", providers::list(&ctx)),
        "workers" => {
            // `test` sends one small invented task to every worker and keeps seconds and success for the choice.
            if args.get(1).map(String::as_str) == Some("test") {
                let value = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned().unwrap_or_default();
                let body = serde_json::from_str(&value("--body")).unwrap_or(serde_json::Value::Null);
                workers::test_all(&ctx, args.iter().any(|a| a == "--strong"), &value("--only"), &body, args.iter().any(|a| a == "--repair"), &mut |line| println!("{}", line));
            }
            print!("{}", workers::table(&ctx));
        }
        "login" => {
            let target = args.get(1).map(String::as_str).unwrap_or("");
            let tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
            let res = if login_wants_laertes(&ctx, &args, tty) {
                login_anim::login_laertes_cli(&mut ctx, &args[1..])
            } else {
                auth::login(target)
            };
            match res {
                Ok(text) => println!("{}", text),
                Err(e) => { loom::warn(&e); std::process::exit(2); }
            }
        }
        "logout" => {
            let name = args.get(1).cloned().unwrap_or_default();
            if name.is_empty() {
                loom::warn("usage: penelope logout NAME");
                std::process::exit(2);
            }
            if name == "laertes" {
                match cloud::logout_account(&mut ctx) {
                    Ok(text) => print!("{}", text),
                    Err(e) => { loom::warn(&e); std::process::exit(2); }
                }
            } else if name == "claude" || name == "claude-cli" {
                let status = std::process::Command::new("claude").arg("auth").arg("logout").status();
                auth::invalidate_claude_status();
                println!("claude logout: {}", status.map(|s| s.to_string()).unwrap_or_else(|e| e.to_string()));
            } else {
                println!("{}", auth::remove(&name));
            }
        }
        "auth" => match args.get(1).map(String::as_str) {
            Some("verify") => print!("{}", auth::verify(&ctx, args.get(2).map(String::as_str))),
            _ => print!("{}", auth::status(&ctx)),
        },
        "audit" => print!("{}", audit::run(&ctx)),
        "reports" => match reports::cli(&mut ctx, &args[1..]) {
            Ok(text) => println!("{}", text),
            Err(e) => { loom::warn(&e); std::process::exit(2); }
        },
        "check" => match args.get(1).map(String::as_str) {
            Some(word @ ("gate" | "report" | "off" | "on")) => {
                let mut ctx = ctx.clone();
                ctx.cfg["check"]["mode"] = serde_json::json!(if word == "on" { "gate" } else { word });
                let _ = config::save_paths(&ctx, &[&["check", "mode"]]);
                print!("{}", checker::status(&ctx));
            }
            _ => {
                let line: Vec<String> = args[1..].iter().map(|a| if a.contains(char::is_whitespace) { format!("\"{}\"", a) } else { a.clone() }).collect();
                println!("{}", checker::command(&ctx, &line.join(" ")).trim_end());
            }
        },
        "eval" => {
            let mut file = None;
            let mut setup = None;
            let mut runs = None;
            let mut hide_check = false;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--setup" => { setup = args.get(i + 1).cloned(); i += 2; }
                    "--hide-check" => { hide_check = true; i += 1; }
                    "--runs" => { runs = args.get(i + 1).cloned().or(runs); i += 2; }
                    other => { file = Some(other.to_string()); i += 1; }
                }
            }
            let (Some(file), Some(setup)) = (file, setup) else {
                loom::warn("usage: penelope eval TASKS.jsonl --setup large|large-subagents|cluster|cluster-cascade|cluster-split|agent-subagents|orchestrator|all [--hide-check] [--runs PATH]");
                std::process::exit(2);
            };
            // The project around .penelope keeps its runs in docs/RUNS.md even when the command is called from a subfolder.
            let runs = runs.unwrap_or_else(|| {
                let parent = ctx.root.parent().unwrap_or(std::path::Path::new("."));
                if parent.join("docs").is_dir() {
                    parent.join("docs").join("RUNS.md").to_string_lossy().to_string()
                } else {
                    "docs/RUNS.md".to_string()
                }
            });
            match eval::eval_with(&ctx, &file, &setup, Some(std::path::Path::new(&runs)), eval::Options { hide_check }) {
                Ok(text) => println!("{}", text),
                Err(e) => { loom::warn(&e); std::process::exit(2); }
            }
        }
        "calibrate" => match calibrate::parse_args(&args[1..]).and_then(|o| calibrate::command(&ctx, &o)) {
            Ok(text) => print!("{}", text),
            Err(e) => { loom::warn(&e); std::process::exit(2); }
        },
        "calibrate-one" => {
            if let Err(e) = calibrate::one(&ctx) { loom::warn(&e); std::process::exit(2); }
        }
        "replay" if matches!(args.get(1).map(String::as_str), Some("sessions" | "show" | "checkpoints" | "verify")) => {
            let flag = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
            let usage = |text: &str| -> ! { loom::warn(&format!("usage: {}", text)); std::process::exit(2) };
            match args[1].as_str() {
                "sessions" => print!("{}", recorder::sessions(&ctx)),
                "show" => {
                    let Some(session) = args.get(2).filter(|a| !a.starts_with('-')) else { usage("penelope replay show SESSION [--until STEP]") };
                    let until = flag("--until").map(|n| n.parse::<u64>().unwrap_or_else(|_| usage("penelope replay show SESSION [--until STEP]")));
                    match recorder::show(&ctx, session, until) {
                        Ok(text) => print!("{}", text),
                        Err(e) => { loom::warn(&e); std::process::exit(2); }
                    }
                }
                "checkpoints" => {
                    let text = match recorder::checkpoints(&ctx, flag("--session").as_deref(), args.iter().any(|a| a == "--owner")) {
                        Ok(t) => t,
                        Err(e) => { loom::warn(&e); std::process::exit(2); }
                    };
                    match flag("--out") {
                        Some(file) => {
                            if let Err(e) = recorder::write_private(std::path::Path::new(&file), &text) { loom::warn(&e); std::process::exit(2); }
                            println!("{} checkpoint{} written to {}", text.lines().count(), if text.lines().count() == 1 { "" } else { "s" }, file);
                        }
                        None => print!("{}", text),
                    }
                }
                _ => {
                    let (Some(file), Some(call)) = (flag("--checkpoint"), flag("--call")) else { usage("penelope replay verify --checkpoint FILE --call JSON [--index N]") };
                    let index = flag("--index").map(|n| n.parse::<usize>().unwrap_or_else(|_| usage("penelope replay verify --checkpoint FILE --call JSON [--index N]"))).unwrap_or(0);
                    match recorder::verify_cli(&ctx, &file, &call, index) {
                        Ok((code, line)) => { println!("{}", line); std::process::exit(code); }
                        Err(e) => { loom::warn(&e); std::process::exit(2); }
                    }
                }
            }
        }
        "replay" => {
            let id = args.get(1).cloned().unwrap_or_default();
            let model = args.iter().position(|a| a == "--model").and_then(|i| args.get(i + 1)).cloned().unwrap_or_default();
            if id.is_empty() || id.starts_with('-') || model.is_empty() {
                loom::warn("usage: penelope replay ID --model MODEL");
                std::process::exit(2);
            }
            match eval::replay(&ctx, &id, &model) {
                Ok(text) => println!("{}", text),
                Err(e) => { loom::warn(&e); std::process::exit(2); }
            }
        }
        "input" => match args.get(1).map(String::as_str) {
            Some("install") => match input::install() {
                Ok(text) => println!("{}", text),
                Err(e) => { loom::warn(&e); std::process::exit(2); }
            },
            Some("enable") => match input::enable(&mut ctx) {
                Ok(text) => println!("{}", text),
                Err(e) => { loom::warn(&e); std::process::exit(2); }
            },
            None | Some("status") => print!("{}", input::status(&ctx)),
            Some(_) => { loom::warn("usage: penelope input [install|enable|status]"); std::process::exit(2); }
        },
        "update" => {
            let result = if args.iter().any(|a| a == "--check") { update::check(&ctx) } else { update::install(&ctx) };
            match result {
                Ok(text) => println!("{}", text),
                Err(e) => { loom::warn(&e); std::process::exit(2); }
            }
        }
        "models" if args.get(1).map(String::as_str) == Some("refresh") => print!("{}", models::refresh_text(&ctx)),
        "models" => {
            let current = providers::of(&ctx.cfg["main"]).map(|p| p.name.to_string());
            let provider = args.get(1).cloned().or(current).unwrap_or_else(|| "claude-cli".to_string());
            let model = if providers::of(&ctx.cfg["main"]).map(|p| p.name) == Some(provider.as_str()) {
                ctx.cfg["main"].clone()
            } else if let Some(p) = providers::get(&provider) {
                serde_json::json!({"kind": p.kind, "base_url": p.base, "model": p.model, "api_key_env": p.key_env})
            } else {
                loom::warn(&format!("no provider named {} (penelope providers)", provider));
                std::process::exit(2);
            };
            match providers::fetch_models(&ctx, &provider, &model) {
                Ok(list) => {
                    println!("{}: {} chat models", provider, list.len());
                    for m in list {
                        println!("{:<44} {:<32} {}", m.id, m.label.chars().take(32).collect::<String>(),
                                 if m.efforts.is_empty() { "no effort".to_string() } else { m.efforts.join(" ") });
                    }
                }
                Err(e) => {
                    loom::warn(&e);
                    let static_list = providers::static_models(&provider);
                    if static_list.is_empty() { std::process::exit(2); }
                    println!("built-in names for {}:", provider);
                    for m in static_list { println!("{:<44} {}", m.id, if m.efforts.is_empty() { "no effort".to_string() } else { m.efforts.join(" ") }); }
                }
            }
        }
        "provider" => match args.get(1).map(String::as_str) {
            Some("use") => {
                let report = providers::use_provider(&mut ctx, &args[2..]);
                println!("{}", report);
                if report.starts_with("NOT") || report == penelope_core::cloud::NOT_ACTIVE {
                    std::process::exit(2);
                }
            }
            _ => print!("{}", providers::list(&ctx)),
        },
        "undo" => println!("{}", files::undo(&ctx)),
        "allow" => match args.get(1).map(String::as_str) {
            Some("clear") => println!("{}", tools::clear_allowed(&ctx)),
            _ => print!("{}", tools::allowed_commands(&ctx)),
        },
        "limits" => print!("{}", penelope_core::governor::report(&ctx)),
        "temp" => match penelope_core::scratch::cli(args.get(1).map(String::as_str)) {
            Ok(said) => println!("{}", said),
            Err(e) => { loom::warn(&e); std::process::exit(2); }
        },
        "jobs" => match (args.get(1).map(String::as_str), args.get(2).and_then(|n| n.parse::<u64>().ok())) {
            (Some("stop"), Some(id)) => print_checked(jobs::stop(&ctx, id)),
            (Some("read"), Some(id)) => print_checked(jobs::read(&ctx, id)),
            (None, _) | (Some("list"), _) => print!("{}", jobs::list(&ctx)),
            _ => {
                loom::warn("usage: penelope jobs | jobs stop N | jobs read N (N is the job number from the list)");
                std::process::exit(2);
            }
        },
        "mcp" if args.get(1).map(String::as_str) == Some("add") && args.len() >= 4 => {
            match run_mcp_add(&ctx, &args) {
                Ok(out) => println!("{}", out),
                Err(msg) => {
                    println!("{}", msg);
                    std::process::exit(2);
                }
            }
        }
        "mcp" if args.get(1).map(String::as_str) == Some("connect") && args.len() >= 3 => {
            match mcp_connect(&ctx, &args[2]) {
                Ok(said) => println!("{}", said),
                Err(e) => { loom::warn(&e); std::process::exit(2); }
            }
        }
        "mcp" if args.get(1).map(String::as_str) == Some("remove") && args.len() >= 3 => {
            let said = plugins::mcp_remove(&ctx, &args[2]);
            if said.ends_with("removed") { toolscan::forget(&ctx, &args[2]); }
            print_checked(said);
        }
        "mcp" if args.get(1).map(String::as_str) == Some("allow") && args.get(2).map(String::as_str) == Some("--callable") => {
            print!("{}", plugins::allow_callable(&ctx));
        }
        "mcp" if args.get(1).map(String::as_str) == Some("allow") && args.len() >= 3 => {
            print_checked(toolscan::after_allow(&ctx, &args[2], &plugins::mcp_set_allow(&ctx, &args[2], true)));
        }
        "mcp" if args.get(1).map(String::as_str) == Some("scan") && args.len() >= 3 => {
            print!("{}", toolscan::report(&ctx, &args[2]));
        }
        "mcp" if args.get(1).map(String::as_str) == Some("trust") && args.len() >= 3 => {
            println!("{}", toolscan::trust(&ctx, &args[2]));
        }
        "mcp" if args.get(1).map(String::as_str) == Some("secrets") => {
            println!("{}", toolscan::secrets_report(&ctx));
        }
        "mcp" if args.get(1).map(String::as_str) == Some("deny") && args.len() >= 3 => {
            print_checked(plugins::mcp_set_allow(&ctx, &args[2], false));
        }
        "mcp" if args.get(1).map(String::as_str) == Some("allow-tool") && args.len() >= 4 => {
            print_checked(plugins::mcp_set_tool_allow(&ctx, &args[2], &args[3], true));
        }
        "mcp" if args.get(1).map(String::as_str) == Some("deny-tool") && args.len() >= 4 => {
            print_checked(plugins::mcp_set_tool_allow(&ctx, &args[2], &args[3], false));
        }
        "mcp" if args.get(1).map(String::as_str) == Some("call") && args.len() >= 4 => {
            let payload: serde_json::Value = args.get(4).and_then(|j| serde_json::from_str(j).ok()).unwrap_or_else(|| serde_json::json!({}));
            match mcpclient::call(&ctx, &args[2], &args[3], &payload) {
                Ok(text) => println!("{}", text),
                Err(e) => { println!("{}", e); std::process::exit(2); }
            }
        }
        "mcp" if args.get(1).map(String::as_str) == Some("login") => {
            // The login opens a browser, so it needs the person at a terminal. A model that runs this command through a
            // shell tool has no terminal and stops here.
            let list_only = args.len() == 2 || args.iter().any(|a| a == "--list");
            if !list_only && !(std::io::stdin().is_terminal() && std::io::stderr().is_terminal()) {
                loom::warn("NOT signed in. A login opens a browser and needs you at a terminal. Run penelope mcp login NAME yourself.");
                std::process::exit(2);
            }
            match mcpauth::login_command(&ctx, &args[2..], &|line| eprintln!("{}", line), &mcpauth::ask_on_terminal, None) {
                Ok(text) => print!("{}", if text.ends_with('\n') { text } else { format!("{}\n", text) }),
                Err(e) => { loom::warn(&e); std::process::exit(2); }
            }
        }
        "mcp" if args.get(1).map(String::as_str) == Some("logout") && args.len() >= 3 => {
            println!("{}", mcpauth::logout(&args[2]));
        }
        "mcp" if args.get(1).map(String::as_str) == Some("status") => {
            print!("{}", plugins::status(&ctx, args.iter().any(|a| a == "--probe")));
        }
        "mcp" if args.get(1).map(String::as_str) == Some("list") => {
            print!("{}", mcpclient::list(&ctx, args.iter().any(|a| a == "--probe")));
        }
        "mcp" if args.get(1).map(String::as_str) == Some("serve") => {
            if let Err(e) = mcpserv::serve_named(&ctx, &args[2..]) {
                eprintln!("{}", e);
                std::process::exit(2);
            }
        }
        "mcp" if args.len() > 1 => {
            // A mistyped or incomplete `mcp` verb must not start the stdio server, which would wait on stdin.
            loom::warn(&format!("usage: penelope mcp [--root DIR] | list [--probe] | login NAME [--client-id ID] [--scope S] | login --list | logout NAME | serve kerkis|vet | add NAME COMMAND [ARGS...] [--allow] | connect NAME | remove NAME | allow|deny NAME | allow-tool|deny-tool SERVER TOOL | call SERVER TOOL JSON (got: mcp {})", args[1..].join(" ")));
            std::process::exit(2);
        }
        "mcp" => {
            mcp::set_root_given(root_arg.is_some());
            // A turn in a work mode starts this server with PENELOPE_MODE: the tool list and the checks follow it.
            let ctx = modes::from_env(&ctx);
            mcp::serve(&ctx)
        }
        "mitos" => {
            // Stdout belongs to the protocol, so a refusal goes to stderr.
            if let Err(e) = mitosbridge::cli(&ctx, &args[1..]) {
                eprintln!("{}", e);
                std::process::exit(2);
            }
        }
        "acp" => {
            if let Err(e) = acp::run(&ctx) {
                loom::warn(&e);
                std::process::exit(1);
            }
        }
        "memory" => memory_cmd(&ctx, &args[1..]),
        "board" => board_cmd(&ctx, &args[1..]),
        "run" => {
            let mut rest: Vec<String> = args[1..].to_vec();
            let mut question = String::new();
            if rest.first().map(String::as_str) == Some("--ask") && rest.len() >= 2 {
                question = rest[1].clone();
                rest.drain(0..2);
            }
            println!("{}", tools::run(&ctx, &rest.join(" "), &question, ""));
        }
        "ask" => {
            let (mut json, mut cont, mut quiet, mut after_dash, mut mode_set, mut isolated) = (false, false, false, false, false, false);
            let mut words = Vec::new();
            let (mut work_mode, mut resume_key) = (String::new(), None::<String>);
            let mut rest = args[1..].iter();
            while let Some(arg) = rest.next() {
                if !after_dash && (arg == "-h" || arg == "--help") {
                    println!("usage: penelope ask [--json] [-q|--quiet] [--continue | --resume ID] [--isolated] [--mode {}] \"TEXT\"", CLI_MODES.join("|"));
                    println!("--isolated runs writes in a turn worktree; one judge verdict plus one apply question replace every per-edit prompt.");
                    println!("Piped stdin is added to TEXT as a fenced block. Use -- before a prompt starting with '-'.");
                    return;
                } else if !after_dash && arg == "--" { after_dash = true; }
                else if !after_dash && arg == "--json" { json = true; }
                else if !after_dash && (arg == "-q" || arg == "--quiet") { quiet = true; }
                else if !after_dash && arg == "--continue" { cont = true; }
                else if !after_dash && arg == "--isolated" { isolated = true; }
                else if !after_dash && arg == "--resume" { resume_key = Some(rest.next().cloned().unwrap_or_default()); }
                else if !after_dash && arg == "--mode" { mode_set = true; work_mode = rest.next().cloned().unwrap_or_default(); }
                else if !after_dash && arg.starts_with('-') {
                    loom::warn(&format!("unknown option for ask: {}. Run 'penelope ask --help' (or pass '--' before text starting with '-').", arg));
                    std::process::exit(2);
                }
                else { words.push(arg.clone()); }
            }
            let piped = read_piped_stdin();
            let text = ask_prompt(&words.join(" "), piped.as_deref());
            // A plugin command typed as the text, `/PLUGIN:COMMAND ARGS`, runs as its prompt.
            let text = plugins::expand_slash(&ctx, &text).unwrap_or(text);
            if let Some(ref k) = resume_key {
                if k.is_empty() || k.starts_with("--") {
                    loom::warn("--resume requires a session ID (run 'penelope sessions' to list IDs).");
                    std::process::exit(2);
                }
                if cont {
                    loom::warn("use either --continue or --resume ID, not both.");
                    std::process::exit(2);
                }
            }
            if mode_set {
                if matches!(work_mode.as_str(), "chat" | "work") {
                    loom::warn(&format!("mode '{}' belongs to Penelope Desktop; the CLI supports: {} (or run 'penelope agents').", work_mode, CLI_MODES.join(", ")));
                    std::process::exit(2);
                }
                if !cli_mode_allowed(&work_mode) {
                    loom::warn(&format!("unknown mode '{}'; expected one of: {}", work_mode, CLI_MODES.join(", ")));
                    std::process::exit(2);
                }
            } else {
                work_mode = "code".to_string();
            }
            if text.trim().is_empty() {
                loom::warn(&format!("usage: penelope ask [--json] [-q|--quiet] [--continue | --resume ID] [--mode {}] \"TEXT\"  (piped stdin is added to TEXT as a fenced block)", CLI_MODES.join("|")));
                std::process::exit(2);
            }
            let key = if cont { Some("1".to_string()) } else { resume_key };
            if key.is_none() {
                ctx.cfg["_one_shot"] = serde_json::json!(true);          // one question from a script: a cache for minutes is enough
            }
            if !person_at_terminal() { ctx.cfg[sessions::BY_SCRIPT] = serde_json::json!(true); }
            ask::mark_terminal();   // a plugin install asks y/N here; the tools run in a child that has no terminal of its own
            let mut chat = match key {
                Some(key) => match sessions::pick(&ctx, &key) {
                    Some(entry) => backend::Chat::resume(&ctx, &entry),
                    None => {
                        loom::warn(&if cont { "no session to continue (penelope sessions)".to_string() } else { format!("no session {} in the list (penelope sessions)", key) });
                        std::process::exit(2);
                    }
                },
                None => backend::Chat::new(),
            };
            chat.mode = work_mode;
            if isolated {
                ctx.cfg["edit_policy"] = serde_json::json!("worktree");
            }
            stop_signal::install(&chat.cancel);
            let ok = if json { answer_json(&ctx, &mut chat, &text) } else { answer_opts(&ctx, &mut chat, &text, quiet) };
            if !ok { std::process::exit(1); }
        }
        // Hidden: what `ask` leaves for later (`learn_later`).
        "learn-turn" if args.len() == 2 => learn_turn(&ctx, &args[1]),
        // Hidden: N turns in one chat the way the TUI runs them, one line with the wall time of each. For timing runs.
        "bench-turns" if args.len() >= 3 => {
            ctx.cfg[sessions::BY_SCRIPT] = serde_json::json!(true);
            let mut chat = backend::Chat::new();
            for _ in 0..args[1].parse::<usize>().unwrap_or(1) {
                let started = std::time::Instant::now();
                let (notes, _, _) = tools::recall_all(&ctx, &args[2], 1600);
                let out = chat.turn_with(&ctx, &args[2], &notes, &mut |_| {});
                println!("turn {} ms: {}", started.elapsed().as_millis(), out.unwrap_or_else(|e| format!("ERROR {}", e)).chars().take(60).collect::<String>());
            }
        }
        "search" if args.get(1).map(String::as_str) == Some("fanout") => match args.get(2).map(String::as_str) {
            Some("on") => println!("{}", search::set_fanout(&ctx, true)),
            Some("off") => println!("{}", search::set_fanout(&ctx, false)),
            None => println!("{}", search::health(&ctx, false)),
            Some(_) => { loom::warn("usage: penelope search fanout on|off"); std::process::exit(2); }
        },
        "search" if args.get(1).map(String::as_str) == Some("health") => {
            print!("{}", search::health(&ctx, args.iter().any(|a| a == "--probe")));
        }
        "search" if args.get(1).map(String::as_str) == Some("probe") => {
            print!("{}", search::probe(&ctx, args.iter().any(|a| a == "--daily")));
        }
        "search" if args.get(1).map(String::as_str) == Some("instances") => match args.get(2).map(String::as_str) {
            Some("add") if args.len() >= 4 => println!("{}", search::instances_add(&ctx, &args[3])),
            _ => print!("{}", search::instances(&ctx)),
        },
        "search" if args.get(1).map(String::as_str) == Some("engine") => print!("{}", penelope_core::laertes::status(&ctx)),
        "search" => {
            let mut engine = None;
            let mut fresh = false;
            let (mut topic, mut recency) = (String::new(), String::new());
            let mut words = Vec::new();
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--engine" => { engine = args.get(i + 1).cloned(); i += 2; }
                    "--fresh" => { fresh = true; i += 1; }
                    "--topic" => { topic = args.get(i + 1).cloned().unwrap_or_default(); i += 2; }
                    "--recency" => { recency = args.get(i + 1).cloned().unwrap_or_default(); i += 2; }
                    other => { words.push(other.to_string()); i += 1; }
                }
            }
            let opts = search::Options { engine, fresh, topic, recency, ..Default::default() };
            let q = words.join(" ");
            match search::search_hits(&ctx, &q, &opts) {
                Ok((mut hits, engines)) => {
                    penelope_core::laertes::add_passages(&ctx, &mut hits, &q);
                    println!("{}", search::format_hits(&hits, &q, &engines))
                }
                Err(e) => { loom::warn(&e); std::process::exit(2); }
            }
        }
        "research" if args.iter().any(|a| a == "--deep") => {
            match deepresearch::parse_args(&args[1..]) {
                Ok(p) => {
                    deepresearch::install_ctrl_c();
                    println!("{}", deepresearch::run(&ctx, &deepresearch::Params { verbose: true, ..p }));
                }
                Err(e) => { loom::warn(&e); std::process::exit(2); }
            }
        }
        "research" => {
            let mut depth = "standard".to_string();
            let mut pages = 4usize;
            let mut recency = String::new();
            let mut words = Vec::new();
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--depth" => { depth = args.get(i + 1).cloned().unwrap_or(depth); i += 2; }
                    "--pages" => { pages = args.get(i + 1).and_then(|n| n.parse().ok()).unwrap_or(pages); i += 2; }
                    "--recency" => { recency = args.get(i + 1).cloned().unwrap_or_default(); i += 2; }
                    other => { words.push(other.to_string()); i += 1; }
                }
            }
            println!("{}", research::run(&ctx, &words.join(" "), &depth, pages, &recency));
        }
        "scout" => println!("{}", scout::run(&ctx, &args[1..].join(" "), "")),
        "work" => {
            let verb = args.get(1).map(String::as_str).unwrap_or("");
            let name = args.get(2).map(String::as_str).unwrap_or("");
            let cwd = std::env::current_dir().map(|p| p.to_string_lossy().to_string()).unwrap_or_default();
            match verb {
                "new" if !name.is_empty() => print_checked(work::new(&ctx, &cwd, name)),
                "list" | "" => print!("{}", work::list(&ctx, &cwd)),
                "diff" if !name.is_empty() => print_checked(work::diff(&ctx, &cwd, name, args.iter().any(|a| a == "--stat"))),
                "apply" if !name.is_empty() => print_checked(work::apply(&ctx, &cwd, name)),
                "remove" if !name.is_empty() => print_checked(work::remove(&ctx, &cwd, name, args.iter().any(|a| a == "--force"))),
                _ => { loom::warn("usage: penelope work new NAME | list | diff NAME | apply NAME | remove NAME [--force]"); std::process::exit(2); }
            }
        }
        "doctor" => doctor(&ctx),
        "status" => status_cmd(&ctx),
        "serve" => {
            if let Err(e) = server::run(&ctx, &args[1..]) {
                loom::warn(&e);
                std::process::exit(if e.starts_with("--") { 2 } else { 1 });
            }
        }
        "crew" => print!("{}", tools::crew(&ctx)),
        "sessions" => match sessions::cli(&ctx, &args[1..]) {
            Ok(text) => print!("{}", text),
            Err(e) => { loom::warn(&e); std::process::exit(2); }
        },
        "inbox" => match inbox::cli(&ctx, &args[1..]) {
            Ok(text) => print!("{}", text),
            Err(e) => { loom::warn(&e); std::process::exit(2); }
        },
        "message" => {
            let (to, text) = (args.get(1).cloned().unwrap_or_default(), args[args.len().min(2)..].join(" "));
            if to.is_empty() || text.trim().is_empty() {
                loom::warn("usage: penelope message TO TEXT (TO is a session id, a session title or all)");
                std::process::exit(2);
            }
            match inbox::send_message(&ctx, &to, &text, "user") {
                Ok(text) => println!("{}", text),
                Err(e) => { loom::warn(&e); std::process::exit(2); }
            }
        }
        "runs" => {
            if args.iter().any(|a| a == "--json") {
                println!("{}", api::run_cards(&ctx));
            } else {
                print!("{}", api::runs_text(&ctx));
            }
        }
        "stats" => print!("{}", tools::stats(&ctx)),
        "plugin" | "plugins" => {
            // A killed install leaves its staging folder; the ones older than an hour go now.
            for name in marketplace::clean_stale(&ctx) { eprintln!("removed the stale staging folder {}", name); }
            match args.get(1).map(String::as_str) {
            Some("new") => match penelope_core::create::new_cli(&ctx, penelope_core::create::Kind::Plugin, &args[2..]) {
                Ok(text) => print!("{}", text),
                Err(e) => { loom::warn(&e); std::process::exit(2); }
            },
            Some(verb @ ("add" | "install" | "allow" | "deny" | "update" | "remove" | "command")) if args.len() < 3 => {
                let what = if verb == "add" { "DIR" } else if verb == "install" { "LINK" } else { "NAME" };
                loom::warn(&format!("usage: penelope plugin {} {}", verb, what));
                std::process::exit(2);
            }
            Some("add") => print_checked(plugins::add(&ctx, &args[2])),
            Some("install") => print_checked(plugins::install(&ctx, &args[2])),
            Some("import") if args.iter().any(|a| a == "--list") => {
                println!("{}", serde_json::to_string_pretty(&plugins::sources_json(&ctx)).unwrap_or_default());
            }
            Some("import") if args.iter().any(|a| a.starts_with("--from")) => {
                let from = args.iter().position(|a| a == "--from").and_then(|i| args.get(i + 1)).cloned()
                    .or_else(|| args.iter().find_map(|a| a.strip_prefix("--from=").map(String::from))).unwrap_or_default();
                let wanted: Vec<String> = from.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
                let lines = plugins::import_from(&ctx, &wanted);
                if lines.is_empty() { println!("nothing to import from {}", from); }
                for line in lines { println!("{}", line); }
            }
            Some("import") => {
                let lines = plugins::import_all(&ctx);
                if lines.is_empty() { println!("no new plugin found in the folders of other harnesses"); }
                for line in lines { println!("{}", line); }
            }
            Some("allow") if args.get(2).map(String::as_str) == Some("--all") => {
                let yes = args.iter().any(|a| a == "--yes");
                let said = plugins::allow_all_with(&ctx, &|listing| {
                    println!("{}", listing);
                    if yes { return true; }
                    if !std::io::stdin().is_terminal() {
                        loom::warn("a pipe cannot answer yes. Add --yes to allow them.");
                        return false;
                    }
                    print!("Allow all of them? [y/N] ");
                    let _ = std::io::stdout().flush();
                    let mut line = String::new();
                    std::io::stdin().read_line(&mut line).ok();
                    matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
                });
                print_checked(said);
            }
            Some(verb @ ("allow" | "deny")) => print_checked(plugins::set_allow(&ctx, &args[2], verb == "allow")),
            Some("update") => print_checked(plugins::update(&ctx, &args[2])),
            Some("remove") => print_checked(plugins::remove_full(&ctx, &args[2], args.iter().any(|a| a == "--delete"))),
            Some("status") => print!("{}", plugins::status(&ctx, args.iter().any(|a| a == "--probe"))),
            Some("commands") => print!("{}", plugins::command_index(&ctx, args.get(2).map(String::as_str))),
            Some("command") => match plugins::expand_command(&ctx, &args[2], &args[3..].join(" ")) {
                Some(text) => println!("{}", text),
                None => {
                    loom::warn(&format!("no plugin command {} (penelope plugin commands)", args[2]));
                    std::process::exit(2);
                }
            },
            _ => print!("{}", plugins::list(&ctx)),
            }
        }
        "chat" => {
            // The default agents of a new project, once. A failure never stops the start.
            penelope_core::agents::seed_defaults(&ctx);
            let mut resume = None;
            if let Some(i) = args.iter().position(|a| a == "--resume") {
                let key = args.get(i + 1).cloned().unwrap_or_default();
                if key.is_empty() || key.starts_with("--") {
                    loom::warn("usage: penelope chat --resume N (N is the number in penelope sessions)");
                    std::process::exit(2);
                }
                match sessions::pick(&ctx, &key) {
                    Some(entry) => resume = Some(entry),
                    None => {
                        loom::warn(&format!("no session {} in the list (penelope sessions)", key));
                        std::process::exit(2);
                    }
                }
            }
            if let Some(i) = args.iter().position(|a| a == "--mode") {
                let name = args.get(i + 1).cloned().unwrap_or_default().to_lowercase();
                if matches!(name.as_str(), "chat" | "work") {
                    loom::warn(&format!("mode '{}' belongs to Penelope Desktop; the CLI supports: {} (or run 'penelope agents').", name, CLI_MODES.join(", ")));
                    std::process::exit(2);
                }
                if !cli_mode_allowed(&name) {
                    loom::warn(&format!("usage: penelope chat --mode {}", CLI_MODES.join("|")));
                    std::process::exit(2);
                }
                ctx.cfg["_start_mode"] = serde_json::json!(name);
            }
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--plain" | "--no-animation" => i += 1,
                    "--resume" | "--mode" => i += 2,
                    other if other.starts_with('-') => {
                        loom::warn(&format!("unknown option for chat: {}. Usage: penelope chat [--plain] [--resume N] [--mode {}]", other, CLI_MODES.join("|")));
                        std::process::exit(2);
                    }
                    _ => i += 1,
                }
            }
            if args.iter().any(|a| a == "--no-animation") {
                ctx.cfg["tui"]["reduced_motion"] = serde_json::json!(true);
            }
            let plain = args.iter().any(|a| a == "--plain") || !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal();
            if plain {
                ask::mark_terminal();
                let resumed = resume.map(|entry| backend::Chat::resume(&ctx, &entry));
                repl(ctx, resumed);
            } else if let Err(e) = { let _ = models::refresh_if_due(&ctx); tui::run(ctx, resume) } {
                loom::warn(&e);
                std::process::exit(1);
            }
        }
        other => {
            if let Some(best) = suggest_command(other) {
                loom::warn(&format!("unknown command: '{}'. Did you mean '{}'?\nRun 'penelope --help' for all commands.", other, best));
            } else {
                loom::warn(&format!("unknown command: '{}'. Run 'penelope --help' for all commands.", other));
            }
            std::process::exit(2);
        }
    }
    // A server that lives between calls gets a clean stop when Penelope leaves.
    mcpclient::shutdown();
}

/// Prints a result text. A refusal ("NOT ..." or "no X named ...") exits 2, so a script sees the failure.
fn print_checked(text: String) {
    let text = text.trim_end().to_string();
    println!("{}", text);
    if is_refusal(&text) {
        std::process::exit(2);
    }
}

fn is_refusal(text: &str) -> bool {
    ["NOT ", "no plugin named", "no standalone MCP server named", "no MCP server named", "no worktree named", "no folder ", "no job ", "no plugin command", "git rev-parse"]
        .iter().any(|p| text.starts_with(p))
}

/// `penelope board`: the index, one entry, a consolidation or a wipe of the whiteboard.
fn board_cmd(ctx: &config::Ctx, args: &[String]) {
    match args.first().map(String::as_str) {
        None => println!("{}", board::index_text(ctx, board::settings(ctx).max_entries)),
        Some("show") => match args.get(1) {
            Some(id) => match board::show(ctx, id) {
                Ok(text) => println!("{}", text),
                Err(e) => { loom::warn(&e); std::process::exit(2); }
            },
            None => { loom::warn("usage: penelope board show ID"); std::process::exit(2); }
        },
        Some("consolidate") => {
            let dry = args.iter().any(|a| a == "--dry-run");
            if args[1..].iter().any(|a| a != "--dry-run") {
                loom::warn("usage: penelope board consolidate [--dry-run]");
                std::process::exit(2);
            }
            match board::consolidate(ctx, dry) {
                Ok(report) => println!("{}", report.text()),
                Err(e) => { loom::warn(&e); std::process::exit(1); }
            }
        }
        Some("wipe") => {
            let (open, _) = board::counts(ctx);
            if open == 0 {
                println!("the board is empty");
                return;
            }
            if !args.iter().any(|a| a == "--yes") {
                print!("Delete {} entries of the whiteboard without moving anything to the memory? [y/N] ", open);
                let _ = std::io::Write::flush(&mut std::io::stdout());
                let mut answer = String::new();
                let _ = std::io::stdin().read_line(&mut answer);
                if !matches!(answer.trim().to_lowercase().as_str(), "y" | "yes") {
                    println!("nothing deleted");
                    return;
                }
            }
            match board::wipe(ctx) {
                Ok(n) => println!("deleted {} entries", n),
                Err(e) => { loom::warn(&e); std::process::exit(1); }
            }
        }
        Some(other) => {
            loom::warn(&format!("unknown board command: {}. usage: penelope board [show ID | consolidate [--dry-run] | wipe [--yes]]", other));
            std::process::exit(2);
        }
    }
}

fn memory_cmd(ctx: &config::Ctx, args: &[String]) {
    match args.first().map(String::as_str) {
        Some("map") | None => print!("{}", tools::memory_map(ctx)),
        Some("go") => println!("{}", tools::memory_go(ctx, &args[1..].join(" "))),
        Some("note") => {
            let mut rest: Vec<String> = args[1..].to_vec();
            let mut path = String::new();
            if rest.first().map(String::as_str) == Some("--path") && rest.len() >= 2 {
                path = rest[1].clone();
                rest.drain(0..2);
            }
            if rest.join(" ").trim().is_empty() {
                loom::warn("usage: penelope memory note [--path a/b] TEXT");
                std::process::exit(2);
            }
            let report = tools::memory_note(ctx, &path, &rest.join(" "));
            if report.starts_with("NOT ") {
                loom::warn(&report);
                std::process::exit(1);
            }
            println!("{}", report);
        }
        Some("unravel") => println!("{}", tools::unravel(ctx, args.get(1).and_then(|n| n.parse().ok()).unwrap_or(1))),
        Some("lookup") => {
            let mut rest: Vec<String> = args[1..].to_vec();
            let mut budget = None;
            if rest.first().map(String::as_str) == Some("--budget") && rest.len() >= 2 {
                budget = rest[1].parse().ok();
                rest.drain(0..2);
            }
            println!("{}", tools::memory_lookup(ctx, &rest.join(" "), budget, &serde_json::Value::Null));
        }
        Some("open") => println!("{}", tools::memory_lookup(ctx, "", None, &serde_json::json!(args[1..]))),
        Some("import-obsidian") => {
            let dry = args[1..].iter().any(|a| a == "--dry-run");
            let json = args[1..].iter().any(|a| a == "--json");
            let paths: Vec<&String> = args[1..].iter().filter(|a| !a.starts_with("--")).collect();
            if paths.len() != 1 || args[1..].iter().any(|a| a.starts_with("--") && a != "--dry-run" && a != "--json") {
                loom::warn("usage: penelope memory import-obsidian VAULT-PATH [--dry-run] [--json]");
                std::process::exit(2);
            }
            match penelope_core::sharedmem::import_obsidian(ctx, std::path::Path::new(paths[0]), dry) {
                // --json: one line with the report, for the desktop app to parse
                Ok(report) if json => println!("{}", report.to_json()),
                Ok(report) => println!("{}", report.summary()),
                Err(e) => { loom::warn(&e); std::process::exit(1); }
            }
        }
        Some("reindex") => match penelope_core::mapdb::reindex(ctx) {
            Ok(rows) => println!("map rebuilt: {} rows", rows),
            Err(e) => { loom::warn(&format!("NOT rebuilt. {}", e)); std::process::exit(1); }
        },
        // The memory text of one prompt, for measuring: the lean block by default, the walk and the full lists with --old.
        Some("block") => {
            let old = args.get(1).map(String::as_str) == Some("--old");
            let query = args[1 + old as usize..].join(" ");
            if old {
                let lessons = penelope_core::memory::Memory::open(&ctx.root).branch("tools", 900);
                let index = context::memory_index(ctx, 14);
                let (notes, _, _) = tools::recall_all(ctx, &query, 1600);
                if !lessons.is_empty() { println!("Lessons from earlier tool use, learned in this folder:\n{}\n", lessons); }
                if !index.is_empty() { println!("Memory map, names only. Read a way with memory_go when the request needs it:\n{}", index); }
                if !notes.is_empty() { println!("Notes from the memory map for this request:\n{}", notes); }
            } else {
                let (notes, _, _) = tools::recall_prompt(ctx, &query, 200);
                print!("{}", context::memory_digest(ctx));
                if !notes.is_empty() { println!("\nNotes from the memory map for this request:\n{}", notes); }
            }
        }
        Some("find") => println!("{}", graph::find_text(ctx, &args[1..].join(" "), 8)),
        Some("export") => match graph::export_cmd(ctx, &args[1..]) {
            Ok(report) => println!("{}", report),
            Err(e) => { loom::warn(&e); std::process::exit(1); }
        },
        Some(other) => { loom::warn(&format!("unknown memory command: {}", other)); std::process::exit(2); }
    }
}

/// What was piped into the process, or `None` for a terminal or an empty pipe. At most 1 MB; the rest is dropped.
fn read_piped_stdin() -> Option<String> {
    use std::io::Read;
    if std::io::stdin().is_terminal() {
        return None;
    }
    let mut bytes = Vec::new();
    let _ = std::io::stdin().lock().take(1 << 20).read_to_end(&mut bytes);
    let text = String::from_utf8_lossy(&bytes).trim_end().to_string();
    (!text.trim().is_empty()).then_some(text)
}

/// False when a program runs this command: no stream is a terminal, or another agent set its mark in the environment.
fn person_at_terminal() -> bool {
    let agent = ["CLAUDECODE", "GEMINI_CLI", "CODEX_SANDBOX", "CURSOR_AGENT"].iter().any(|k| std::env::var_os(k).is_some_and(|v| !v.is_empty()));
    !agent && (std::io::stdin().is_terminal() || std::io::stdout().is_terminal() || std::io::stderr().is_terminal())
}

/// The prompt of `penelope ask`: the words, then the piped text in a fenced block. The fence is longer than any run of
/// backticks in the text, so the text cannot close it.
fn ask_prompt(words: &str, piped: Option<&str>) -> String {
    let Some(piped) = piped else { return words.to_string() };
    let longest = piped.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat((longest + 1).max(3));
    format!("{}{}{}\n{}\n{}", words.trim_end(), if words.trim().is_empty() { "" } else { "\n\n" }, fence, piped, fence)
}

/// One turn as newline-delimited JSON events, for CI and editors. Only JSON goes to stdout.
fn answer_json(ctx: &config::Ctx, chat: &mut backend::Chat, text: &str) -> bool {
    let spent_before = cost::total_eur(ctx);
    let expanded = context::expand(ctx, text);
    let (notes, trail, _) = tools::recall_prompt(ctx, &expanded.text, 200);
    let emit = |value: serde_json::Value| {
        println!("{}", serde_json::to_string(&value).unwrap());
    };
    emit(serde_json::json!({"event": "start", "model": ctx.cfg["main"]["model"], "kind": ctx.cfg["main"]["kind"], "memory": trail}));
    if expanded.masked > 0 {
        emit(serde_json::json!({"event": "masked_context", "items": expanded.masked, "summary": expanded.masked_summary}));
    }
    let mut masked_request = expanded.masked;
    let mut masked_answer = 0usize;
    let result = chat.turn_with(ctx, &expanded.text, &notes, &mut |e| { stop_signal::pass_on(); match e {
        backend::Event::Delta(s) => emit(serde_json::json!({"event": "delta", "text": s})),
        backend::Event::Thinking(s) => emit(serde_json::json!({"event": "thinking", "text": s})),
        backend::Event::Text(s) => emit(serde_json::json!({"event": "text", "text": s})),
        backend::Event::ToolStart { id, name, detail } => emit(serde_json::json!({"event": "tool_start", "id": id, "name": name, "detail": detail})),
        backend::Event::ToolEnd { id, ok, summary, path, added, removed, diff } => {
            let mut line = serde_json::json!({"event": "tool_end", "id": id, "ok": ok, "summary": summary});
            if let Some(path) = path { line["path"] = serde_json::json!(path); line["added"] = serde_json::json!(added); line["removed"] = serde_json::json!(removed); line["diff"] = serde_json::json!(diff); }
            emit(line)
        }
        backend::Event::Run { id, kind, title, phase, done, total, eur, state, targets, .. } =>
            emit(serde_json::json!({"event": "run", "id": id, "kind": kind, "title": title, "phase": phase, "done": done, "total": total, "eur": eur, "state": state, "targets": targets})),
        backend::Event::ToolOutput { id, text } => emit(serde_json::json!({"event": "tool_output", "id": id, "text": text})),
        backend::Event::Tools { state, failed } => emit(serde_json::json!({"event": "tools", "state": state, "failed": failed})),
        backend::Event::Masked(n) => { masked_request += n; emit(serde_json::json!({"event": "masked_request", "items": n})); }
        backend::Event::MaskedAnswer(n) => { masked_answer += n; emit(serde_json::json!({"event": "masked_answer", "items": n})); }
        backend::Event::Compact { note, path, before, after } =>
            emit(serde_json::json!({"event": "compact", "note": note, "path": path, "tokens_before": before, "tokens_after": after})),
        backend::Event::Notice(text) => emit(serde_json::json!({"event": "notice", "text": text})),
        backend::Event::Plan(items) => emit(serde_json::json!({"event": "plan", "items": items})),
        backend::Event::Bind { .. } => {}
        backend::Event::Steered(text) => emit(serde_json::json!({"event": "steered", "text": text})),
        backend::Event::Usage { context, output, session, .. } => emit(serde_json::json!({"event": "usage", "context": context, "out": output, "session": session})),
    }});
    modes::bind_caller(ctx, chat.route_id(), chat.session.as_deref().unwrap_or(""));
    match result {
        Ok(answer) => {
            emit(serde_json::json!({"event": "result", "text": answer, "tokens_in": chat.input_tokens + chat.cached().unwrap_or(0), "tokens_cached": chat.cached(), "tokens_out": chat.output_tokens,
                                    "tool_calls": chat.trace.len(), "masked": masked_request + masked_answer,
                                    "masked_request": masked_request, "masked_answer": masked_answer,
                                    "masked_summary": expanded.masked_summary, "session": chat.session,
                                    "cost_eur": (cost::total_eur(ctx) - spent_before).max(0.0),
                                    "priced": cost::euro_for(ctx, ctx.cfg["main"]["model"].as_str().unwrap_or(""), 1, 1).is_some()}));
            if let Some(hint) = chat.take_hint() {
                emit(serde_json::json!({"event": "factory_suggestion", "text": hint}));
            }
            true
        }
        Err(e) => {
            emit(serde_json::json!({"event": "error", "error": e}));
            false
        }
    }
}

/// What the plain chat has written to the terminal during one turn. The pieces of an answer go out as they arrive.
/// Every block (the text before a tool, the text of a reminder round, the answer) ends its line when it is finished,
/// and the answer at the end adds only what is not on the screen yet.
struct PlainStream {
    /// The pieces of the block that is being written.
    drawn: String,
    /// The block that was finished last with no tool after it: what the screen shows as the end of the turn.
    closed: Option<(String, String)>,
    first: bool,
    quiet: bool,
    began: std::time::Instant,
}

impl PlainStream {
    #[cfg(test)]
    fn new() -> PlainStream {
        Self::new_with_quiet(false)
    }

    fn new_with_quiet(quiet: bool) -> PlainStream {
        PlainStream { drawn: String::new(), closed: None, first: true, quiet, began: std::time::Instant::now() }
    }

    fn event(&mut self, e: backend::Event, out: &mut dyn Write) {
        match e {
            backend::Event::Delta(piece) => {
                if self.first {
                    timing::mark("ask: first piece of the answer", &format!("{} ms", self.began.elapsed().as_millis()));
                    self.first = false;
                }
                let _ = write!(out, "{}", piece);
                let _ = out.flush();
                self.drawn.push_str(&piece);
            }
            backend::Event::Text(text) => {
                if !self.drawn.is_empty() {
                    let _ = writeln!(out);
                    self.closed = Some((std::mem::take(&mut self.drawn), text));
                }
            }
            backend::Event::ToolStart { name, detail, .. } => {
                if !self.drawn.is_empty() {
                    let _ = writeln!(out);
                    self.drawn.clear();
                }
                self.closed = None;
                if !self.quiet {
                    if detail.is_empty() {
                        eprintln!("penelope: > {}", name);
                    } else {
                        let short: String = detail.chars().take(72).collect();
                        eprintln!("penelope: > {} ({})", name, short);
                    }
                }
            }
            backend::Event::ToolEnd { ok, summary, .. } => {
                if !self.quiet && !ok {
                    let short: String = summary.chars().take(80).collect();
                    eprintln!("penelope: ! {}", short);
                }
            }
            backend::Event::Compact { .. } => {
                if !self.quiet {
                    eprintln!("penelope: compacting conversation history...");
                }
            }
            backend::Event::Masked(n) => {
                if !self.quiet && n > 0 {
                    eprintln!("penelope: privacy: {} items masked in the request", n);
                }
            }
            backend::Event::Notice(text) => {
                if !self.quiet {
                    for line in text.lines() { eprintln!("penelope: {}", line); }
                }
            }
            _ => {}
        }
    }

    /// The turn failed: the open line ends.
    fn abort(&mut self, out: &mut dyn Write) {
        if !self.drawn.is_empty() {
            let _ = writeln!(out);
            self.drawn.clear();
        }
    }

    /// The turn ended with `answer`. Prints what the screen does not show of it.
    fn finish(&mut self, answer: &str, out: &mut dyn Write) {
        if !self.drawn.is_empty() {
            let _ = writeln!(out);
            self.closed = Some((std::mem::take(&mut self.drawn).clone(), String::new()));
        }
        let norm = |t: &str| t.split_whitespace().collect::<Vec<_>>().join(" ");
        match &self.closed {
            Some((raw, finished)) => {
                let shown = if finished.is_empty() { raw.as_str() } else { finished.as_str() };
                if let Some(extra) = answer.trim_start().strip_prefix(shown.trim()) {
                    // the note of the checker, or nothing
                    if !extra.trim().is_empty() {
                        let _ = writeln!(out, "{}", extra.trim());
                    }
                } else if {
                    let n_ans = norm(answer);
                    let n_raw = norm(raw);
                    !n_ans.is_empty() && (n_raw == n_ans || (n_ans.len() >= 16 && n_raw.contains(&n_ans)))
                } {
                    // the answer is the written text without markup the program cut out of it: it is on the screen
                } else {
                    let _ = writeln!(out, "{}", answer);
                }
            }
            None => {
                let _ = writeln!(out, "{}", answer);
            }
        }
    }
}

/// One turn in plain text. False when the model failed: `penelope ask` then exits 1.
fn answer(ctx: &config::Ctx, chat: &mut backend::Chat, text: &str) -> bool {
    answer_opts(ctx, chat, text, false)
}

fn answer_opts(ctx: &config::Ctx, chat: &mut backend::Chat, text: &str, quiet: bool) -> bool {
    let note = |msg: &str| {
        if !quiet {
            eprintln!("penelope: {}", msg);
        }
    };
    let expanded = context::expand(ctx, text);
    for w in &expanded.notes {
        loom::warn(w);
    }
    if !expanded.refs.is_empty() {
        note(&format!("context: {}", expanded.refs.iter().map(|r| format!("{} ({} bytes)", r.token, r.bytes)).collect::<Vec<_>>().join(", ")));
    }
    let (notes, trail, cached) = { let _t = timing::span("memory recall"); tools::recall_prompt(ctx, &expanded.text, 200) };
    if !trail.is_empty() {
        note(&format!("memory: start / {}{}", trail.last().unwrap().replace('/', " / "), if cached { " (stored walk)" } else { "" }));
    }
    let mut masked = 0;
    // Pieces of the answer go to stdout while the model writes; `PlainStream` keeps track of what is there.
    let mut screen = PlainStream::new_with_quiet(quiet);
    timing::mark("ask: request prepared", "");
    let result = chat.turn_with(ctx, &expanded.text, &notes, &mut |e| {
        stop_signal::pass_on();
        if let backend::Event::MaskedAnswer(n) = &e {
            masked += n;
        }
        screen.event(e, &mut std::io::stdout());
    });
    timing::mark("ask: turn done", "");
    modes::bind_caller(ctx, chat.route_id(), chat.session.as_deref().unwrap_or(""));
    match result {
        Ok(a) => {
            if !trail.is_empty() {
                memory::Memory::open(&ctx.root).mark_used(&trail);
            }
            screen.finish(&a, &mut std::io::stdout());
            if let Some(hint) = chat.take_hint() {
                note(&hint);
            }
            if masked > 0 {
                note(&format!("privacy: {} items masked in the answer", masked));
            }
            note(&format!("tokens so far: {} new in, {} from the cache, {} out", chat.input_tokens, chat.cached().unwrap_or(0), chat.output_tokens));
            if let Some(id) = &chat.session {
                note(&format!("session: {} (penelope ask --resume {} goes on with it)", id, id));
            }
            if !chat.trace.is_empty() {
                note(&format!("tool calls of this turn: {}, {} of them failed or refused", chat.trace.len(), chat.trace.iter().filter(|c| tools::in_trouble(c)).count()));
            }
            if ctx.cfg["auto_learn"].as_bool().unwrap_or(true) && !(ctx.cfg["_one_shot"].as_bool() == Some(true) && learn_later(ctx, text, &a, &chat.trace)) {
                let _t = timing::span("post-turn: learn (weak model)");
                for id in tools::learn(ctx, text, &a) {
                    note(&format!("learned: {}", id));
                }
                let _t2 = timing::span("post-turn: learn_tools");
                for id in tools::learn_tools(ctx, text, &chat.trace) {
                    note(&format!("lesson from the tool calls: {}", id));
                }
                for id in tools::consolidate(ctx, &[text.to_string()]) {
                    note(&format!("kept for every project: {}", id));
                }
            }
            true
        }
        Err(e) => {
            screen.abort(&mut std::io::stdout());
            loom::warn(&e);
            if let Some(id) = chat.session.as_ref().filter(|id| sessions::all(ctx).iter().any(|s| s["id"].as_str() == Some(id.as_str()))) {
                note(&format!("session: {} (penelope ask --resume {} goes on with it)", id, id));
            }
            false
        }
    }
}

/// `penelope ask` hands what is to be learned to a process of its own: the answer is out, and the weaker model took 3.8
/// seconds (median) after it. False when no model is needed or nothing was started, then the caller learns itself.
fn learn_later(ctx: &config::Ctx, request: &str, answer: &str, trace: &[tools::Call]) -> bool {
    if !tools::learns_with_a_model(request, trace) {
        return false;
    }
    let Ok(exe) = platform::self_exe() else { return false };
    let file = ctx.root.join(format!("learn-{}.json", std::process::id()));
    if std::fs::write(&file, serde_json::json!({"request": request, "answer": answer, "trace": trace}).to_string()).is_err() {
        return false;
    }
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("learn-turn").arg(&file).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    if cmd.spawn().is_err() {
        let _ = std::fs::remove_file(&file);
        return false;
    }
    true
}

/// The other end of `learn_later`: reads the file, removes it and learns. The notes land in the memory of the project.
fn learn_turn(ctx: &config::Ctx, file: &str) {
    let path = std::path::Path::new(file);
    let ours = path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("learn-") && n.ends_with(".json"));
    let Ok(text) = std::fs::read_to_string(path) else { return };
    if !ours { return; }
    let _ = std::fs::remove_file(path);
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else { return };
    let request = v["request"].as_str().unwrap_or("");
    let trace: Vec<tools::Call> = serde_json::from_value(v["trace"].clone()).unwrap_or_default();
    tools::learn(ctx, request, v["answer"].as_str().unwrap_or(""));
    tools::learn_tools(ctx, request, &trace);
    tools::consolidate(ctx, &[request.to_string()]);
}

fn repl(mut ctx: config::Ctx, resume: Option<backend::Chat>) {
    for line in plugins::import_known(&ctx) {
        eprintln!("penelope: plugin taken over: {}", line);
    }
    loom::banner(&format!("main model: {} ({})   weaker model: {} ({})",
        ctx.cfg["main"]["model"].as_str().unwrap_or("?"), ctx.cfg["main"]["kind"].as_str().unwrap_or("?"),
        ctx.cfg["weak"]["model"].as_str().unwrap_or("?"), ctx.cfg["weak"]["kind"].as_str().unwrap_or("?")));
    println!("Type a request. /help lists plain-chat commands, /quit ends.");
    let mut chat = resume.unwrap_or_else(backend::Chat::new);
    chat.mode = ctx.cfg["_start_mode"].as_str().filter(|m| cli_mode_allowed(m)).map(String::from).unwrap_or_else(|| "code".to_string());
    let stdin = std::io::stdin();
    let mut suggest_seen = (String::new(), 0u64);
    loop {
        if let Some(id) = chat.session.clone() {
            if suggest_seen.0 != id {
                suggest_seen = (id.clone(), 0);
            }
            if let Some((text, newest)) = penelope_core::suggest::listing(&ctx, &id, suggest_seen.1) {
                suggest_seen.1 = newest;
                println!("{}", text);
            }
        }
        print!("you> ");
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        if stdin.lock().read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut leave = false;
        for action in context::parse(line) {
            match action {
                context::Action::Command(command) => {
                    if !repl_command(&mut ctx, &mut chat, &command) {
                        leave = true;
                        break;
                    }
                }
                context::Action::Turn(text) => { answer(&ctx, &mut chat, &text); }
                context::Action::Agent(call) => match agents::parse(&call) {
                    Ok(spec) => {
                        let _ = agents::save(&ctx, &spec);
                        match agents::run(&ctx, &spec) {
                            Ok(text) => println!("{}", text),
                            Err(e) => loom::warn(&e),
                        }
                    }
                    Err(e) => loom::warn(&e),
                },
            }
        }
        if leave {
            break;
        }
    }
    loom::say("bye");
}

/// One slash command of the plain chat. False ends the session.
fn repl_command(ctx: &mut config::Ctx, chat: &mut backend::Chat, line: &str) -> bool {
    let (name, rest) = line.split_once(char::is_whitespace).map(|(a, b)| (a, b.trim())).unwrap_or((line, ""));
    match name {
        "quit" | "q" | "exit" => return false,
        "new" | "clear" => {
            let mode = chat.mode.clone();
            *chat = backend::Chat::new();
            chat.mode = mode;
            loom::say("new session started");
        }
        "compact" => {
            if chat.history().is_empty() {
                loom::warn("nothing to compact in this chat");
            } else {
                match compact::compact(ctx, chat.history()) {
                    Ok((shorter, _)) => {
                        let (was, now) = (chat.history().len(), shorter.len());
                        chat.set_history(ctx, shorter);
                        loom::say(&format!("compacted: {} -> {} messages", was, now));
                    }
                    Err(e) => loom::warn(&e),
                }
            }
        }
        "undo" => println!("{}", files::undo(ctx)),
        "diff" => println!("{}", files::git_diff(ctx)),
        "mode" if !rest.is_empty() && modes::valid(&rest.to_lowercase()) => {
            let m = rest.to_lowercase();
            if !cli_mode_allowed(&m) {
                loom::warn(&format!("mode '{}' belongs to Penelope Desktop; CLI modes: {}", m, CLI_MODES.join(", ")));
            } else {
                chat.mode = m;
                loom::say(&format!("mode: {}", chat.mode));
            }
        }
        "mode" if !rest.is_empty() => {
            match mode::apply(ctx, rest) {
                Ok(msg) => loom::say(&msg),
                Err(e) => loom::warn(&e),
            }
        }
        "mode" => println!("work mode: {} (chat, work, agents, code) · policy: {}", chat.mode, mode::current(ctx)),
        "plan" => {
            let target = match rest {
                "off" => "auto",
                "" | "on" => "plan",
                other => other,
            };
            match mode::apply(ctx, target) {
                Ok(msg) => loom::say(&msg),
                Err(e) => loom::warn(&e),
            }
        }
        "auth" => println!("{}", auth::status(ctx)),
        "providers" => print!("{}", providers::list(ctx)),
        "model" => println!("main: {} ({}) · weak: {} ({})\nUse 'penelope provider use NAME [--model M]' to change.",
                            ctx.cfg["main"]["model"].as_str().unwrap_or("?"), ctx.cfg["main"]["kind"].as_str().unwrap_or("?"),
                            ctx.cfg["weak"]["model"].as_str().unwrap_or("?"), ctx.cfg["weak"]["kind"].as_str().unwrap_or("?")),
        "login" => {
            let mut login_args = vec!["login".to_string()];
            login_args.extend(rest.split_whitespace().map(str::to_string));
            let tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
            let res = if login_wants_laertes(ctx, &login_args, tty) {
                login_anim::login_laertes_cli(ctx, &login_args[1..])
            } else {
                let target = if rest.is_empty() { "claude" } else { rest };
                auth::login(target)
            };
            match res {
                Ok(msg) => loom::say(&msg),
                Err(e) => loom::warn(&e),
            }
        }
        "suggest" => repl_suggest(ctx, chat, rest, std::io::stdin().is_terminal()),
        "sessions" => {
            let args: Vec<String> = rest.split_whitespace().map(str::to_string).collect();
            match sessions::cli(ctx, &args) {
                Ok(text) => print!("{}", text),
                Err(e) => loom::warn(&e),
            }
        }
        "inbox" => {
            let args: Vec<String> = rest.split_whitespace().map(str::to_string).collect();
            match inbox::cli(ctx, &args) {
                Ok(text) => print!("{}", text),
                Err(e) => loom::warn(&e),
            }
        }
        "tasks" | "task" => {
            let args: Vec<String> = rest.split_whitespace().map(str::to_string).collect();
            match tasks::cli(ctx, &args) {
                Ok(text) => print!("{}", text),
                Err(e) => loom::warn(&e),
            }
        }
        "board" => {
            if let Some(id) = rest.strip_prefix("show ").map(str::trim).filter(|s| !s.is_empty()) {
                match board::show(ctx, id) {
                    Ok(text) => println!("{}", text),
                    Err(e) => loom::warn(&e),
                }
            } else {
                println!("{}", board::index_text(ctx, board::settings(ctx).max_entries));
            }
        }
        "doctor" => doctor(ctx),
        "map" => print!("{}", tools::memory_map(ctx)),
        "brain" => {
            if rest == "write" {
                match brain::write_vault(ctx) {
                    Ok((p, n)) => println!("{} files in {}", n, brain::show(&p)),
                    Err(e) => loom::warn(&e),
                }
            } else {
                print!("{}", brain::ascii(ctx));
            }
        }
        "cost" => print!("{}", cost::report(ctx)),
        "tools" => print!("{}", tools_table(ctx)),
        "route" if rest.trim_start().starts_with("explain") => print!("{}", penelope_core::delegate::explain(ctx, rest.trim_start().trim_start_matches("explain"))),
        "route" => print!("{}", route_text(ctx)),
        "agents" => print!("{}", agents::list(ctx)),
        "plugins" => print!("{}", plugins::list(ctx)),
        "coop" => {
            let args: Vec<String> = if rest.is_empty() { vec!["status".to_string()] } else { rest.split_whitespace().map(str::to_string).collect() };
            match penelope_core::coop::cli(ctx, &args) {
                Ok(text) => print!("{}", text),
                Err(e) => loom::warn(&e),
            }
        }
        "note" | "btw" if !rest.is_empty() => println!("{}", tools::memory_note_scope(ctx, "", rest, "project")),
        "rules" if !rest.is_empty() => println!("{}", tools::memory_note_scope(ctx, "rules", rest, "global")),
        "rules" => println!("{}", tools::memory_go(ctx, "rules")),
        "orchestrate" if !rest.is_empty() => {
            let spec = agents::parse(rest).unwrap_or_else(|_| agents::Spec { name: "orchestrator".into(), role: "orchestrator".into(),
                thinking: "high".into(), goal: rest.to_string(), max_sub_agents: 3, max_parallel: 2, max_steps: 12,
                budget_eur: 0.0, model: String::new(), verify: true, language: "en".into(), mcp: Vec::new(), ..agents::Spec::default() });
            let _ = agents::save(ctx, &spec);
            match agents::run(ctx, &spec) {
                Ok(text) => println!("{}", text),
                Err(e) => loom::warn(&e),
            }
        }
        "help" => println!(
            "Plain-chat commands:\n\
             /new, /clear        start a fresh session\n\
             /compact            summarize older turns\n\
             /mode [NAME]        switch work mode (chat|work|agents|code) or policy preset (safe|plan|...)\n\
             /plan [on|off]      toggle read-only plan mode\n\
             /model, /providers  show active models or provider table (/auth, /login [NAME])\n\
             /undo, /diff        undo last file edit, or show git diff\n\
             /sessions, /inbox   list stored sessions or inbox events\n\
             /suggest [N]        the suggestions of this chat; N starts one, drop N dismisses it\n\
             /tasks, /board      durable task board or shared whiteboard\n\
             /map, /brain, /note memory map, graph, or store a project note\n\
             /rules, /cost       shared rules or token/euro cost report\n\
             /tools, /route      tool table or role routing\n\
             /agents, /plugins   registered agents or plugins\n\
             /coop [opt-in|...]  Laertes Data Co-op (P-Points) status, wash preview, voting\n\
             /doctor, /quit      diagnostics or exit (run 'penelope --help' for CLI commands)"
        ),
        other => loom::warn(&format!("no command /{} in the plain chat (use the full screen interface)", other)),
    }
    true
}

/// `/suggest` in the plain chat. A suggestion starts only for a person at a terminal: input from a pipe is refused,
/// so a command a model runs cannot start one.
fn repl_suggest(ctx: &config::Ctx, chat: &mut backend::Chat, rest: &str, terminal: bool) {
    use penelope_core::suggest::{self, Typed};
    let dismisses_or_lists = rest.is_empty() || rest.starts_with("drop");
    if !terminal && !dismisses_or_lists {
        loom::warn("NOT started. A suggestion starts only from a terminal.");
        return;
    }
    match suggest::typed(ctx, chat.session.as_deref().unwrap_or(""), rest) {
        Err(e) => loom::warn(&e),
        Ok(Typed::Said(text)) => println!("{}", text),
        Ok(Typed::Start(start)) => match start.kind.as_str() {
            // The plain chat has no input line to fill: the text is shown, and sending it is up to the person.
            "next_step" => println!("next step, send it or change it:\n{}", start.prompt),
            "task" => match start.file_task(ctx) {
                Ok(said) => println!("{}", said),
                Err(e) => loom::warn(&e),
            },
            _ => {
                *chat = backend::Chat::new();
                start.prepare(chat);
                println!("subsession: {} (in mode {})", start.title, start.mode);
                answer(ctx, chat, &start.prompt);
            }
        },
    }
}

/// `penelope teams ...`: create, look at and run teams of agents.
fn teams_command(ctx: &config::Ctx, args: &[String]) {
    use penelope_core::{agentchat, teams};
    let fail = |e: &str| -> ! { loom::warn(e); std::process::exit(2) };
    let name = args.get(1).map(String::as_str).unwrap_or("").to_lowercase();
    let flag = |f: &str| args.iter().position(|a| a == f).and_then(|i| args.get(i + 1)).cloned();
    let need = |what: &str| { if name.is_empty() { fail(&format!("usage: penelope teams {} NAME ...", what)) } };
    match args.first().map(String::as_str).unwrap_or("list") {
        "new" | "create" => {
            need("new");
            let members: Vec<String> = flag("--members").unwrap_or_default().split(',').map(|m| m.trim().to_string()).filter(|m| !m.is_empty()).collect();
            match teams::create(ctx, &name, &members, "person") {
                Ok(t) => println!("team {} with {}. Chat: {}", name, t["members"].as_array().map(|m| m.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(", ")).unwrap_or_default(), teams::chat_path(ctx, &name).display()),
                Err(e) => fail(&e),
            }
        }
        "list" => print!("{}", teams::list_text(ctx)),
        "show" => {
            need("show");
            match teams::show_json(ctx, &name) {
                Ok(t) => println!("{}", serde_json::to_string_pretty(&t).unwrap_or_default()),
                Err(e) => fail(&e),
            }
        }
        "rm" | "delete" => {
            need("rm");
            match teams::delete(ctx, &name) {
                Ok(()) => println!("deleted team {}", name),
                Err(e) => fail(&e),
            }
        }
        "add" | "remove" => {
            need(&args[0]);
            let agent = args.get(2).cloned().unwrap_or_default();
            let res = if args[0] == "add" { teams::add_member(ctx, &name, &agent) } else { teams::remove_member(ctx, &name, &agent) };
            match res {
                Ok(t) => println!("team {}: {}", name, t["members"].as_array().map(|m| m.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(", ")).unwrap_or_default()),
                Err(e) => fail(&e),
            }
        }
        "log" => {
            need("log");
            match teams::render_all(ctx, &name) {
                Ok(text) => print!("{}", text),
                Err(e) => fail(&e),
            }
        }
        "send" => {
            need("send");
            let (to, kind) = (flag("--to").unwrap_or_else(|| "*".to_string()), flag("--kind").unwrap_or_else(|| "ask".to_string()));
            let text: Vec<&String> = args[2..].iter().enumerate().filter(|(i, a)| !(a.starts_with("--") || (*i > 0 && matches!(args[2 + i - 1].as_str(), "--to" | "--kind")))).map(|(_, a)| a).collect();
            let text = text.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(" ");
            // `/workflow NAME [input]` starts a saved workflow from the team chat; it wakes nobody.
            if let Some(started) = workflows::team_post_command(ctx, &name, "session-cli", &text) {
                match started {
                    Ok(line) => println!("{}", line),
                    Err(e) => fail(&e),
                }
                return;
            }
            match teams::post_person(ctx, &name, "session-cli", &to, &kind, &text) {
                Ok(id) => {
                    println!("M:{} written", id);
                    if !args.iter().any(|a| a == "--no-wake") { agentchat::wake_team(ctx, &name); }
                }
                Err(e) => fail(&e),
            }
        }
        "run" => {
            need("run");
            let rounds = flag("--rounds").and_then(|r| r.parse().ok()).unwrap_or(8usize);
            let text = args[2..].iter().enumerate().filter(|(i, a)| !(a.starts_with("--") || (*i > 0 && args[2 + i - 1] == "--rounds"))).map(|(_, a)| a.as_str()).collect::<Vec<_>>().join(" ");
            if let Err(e) = teams::post_person(ctx, &name, "session-cli", "*", "ask", &text) { fail(&e); }
            match agentchat::pump_team_wait(ctx, &name, rounds, None, &mut |l| eprintln!("{}", l)) {
                Ok(rep) => {
                    println!("{}", serde_json::to_string_pretty(&rep).unwrap_or_default());
                    for l in teams::read_for(ctx, &name, "session-cli", 30).unwrap_or_default() { println!("{}", teams::view_line(&l)); }
                }
                Err(e) => fail(&e),
            }
        }
        "pump" => {
            need("pump");
            let rounds = flag("--rounds").and_then(|r| r.parse().ok()).unwrap_or(6usize);
            match agentchat::pump_team(ctx, &name, rounds, None, &mut |l| eprintln!("{}", l)) {
                Ok(rep) => println!("{}", rep),
                Err(e) => fail(&e),
            }
        }
        "translate" => {
            need("translate");
            let (n, tokens) = teams::translate_estimate(ctx, &name);
            if n == 0 {
                println!("No chat line is marked as unreadable. Nothing to translate.");
            } else if !args.iter().any(|a| a == "--yes") {
                println!("{} marked line(s), about {} tokens on the weaker model ({}). penelope teams translate {} --yes runs it.", n, tokens, ctx.cfg["weak"]["model"].as_str().unwrap_or("no weaker model set"), name);
            } else {
                match teams::translate(ctx, &name) {
                    Ok(text) => println!("{}", text),
                    Err(e) => fail(&e),
                }
            }
        }
        "measure" => {
            if args.iter().any(|a| a == "--real") {
                match teams::measure_real(ctx) {
                    Ok(r) => println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default()),
                    Err(e) => fail(&e),
                }
                return;
            }
            let m = teams::measure_sample();
            println!("{} messages: compact {} characters (about {} tokens), prose {} characters (about {} tokens), ratio {}x",
                     m["messages"], m["compact_chars"], m["compact_tokens_est"], m["prose_chars"], m["prose_tokens_est"], m["ratio"]);
        }
        other => fail(&format!("usage: penelope teams new|list|show|rm|add|remove|log|send|run|pump|translate|measure ... (got {})", other)),
    }
}

/// Every tool with the roles that may call it.
fn tools_table(ctx: &config::Ctx) -> String {
    format!("{}{}", route::table(ctx), plugins::mcp_tools_report(ctx))
}

fn route_text(ctx: &config::Ctx) -> String {
    route::report(ctx)
}

fn skills_list(ctx: &config::Ctx) -> String {
    let mut out = penelope_core::skillcare::list_text(ctx);
    if out.starts_with("no skill yet") {
        out.clear();
    }
    for p in plugins::load(ctx)["plugins"].as_array().cloned().unwrap_or_default() {
        for s in p["skills"].as_array().cloned().unwrap_or_default() {
            out.push_str(&format!("{} — {} (plugin {})\n", s["name"].as_str().unwrap_or("?"), s["description"].as_str().unwrap_or(""), p["name"].as_str().unwrap_or("?")));
        }
    }
    if out.is_empty() { "no skill yet. Penelope writes one only when it pays off: a new language in the project, a long iteration you accepted, or the same procedure three times. penelope skills list|show|why|pin|unpin|lock|archive|restore|care [--dry-run].".to_string() } else { out }
}

fn last_session_users(ctx: &config::Ctx) -> Vec<String> {
    let Some(entry) = sessions::all(ctx).into_iter()
        .max_by_key(|e| e["last"].as_u64().or_else(|| e["started"].as_u64()).unwrap_or(0)) else { return Vec::new() };
    let Some(id) = entry["id"].as_str() else { return Vec::new() };
    sessions::load_transcript(ctx, id).iter().filter(|i| i["k"].as_str() == Some("user")).filter_map(|i| i["t"].as_str().map(str::to_string)).collect()
}

/// The first-start question about error reports. It is asked once, in a terminal, before the chat. The Desktop
/// (`PENELOPE_DESKTOP=1`) asks itself, so there the CLI only reads the stored answer. An empty line or a closed
/// input counts as "off" and is stored, so the question is asked once. `ask`, `run-agent` and `orchestrate` never ask,
/// so a headless install sends nothing until an answer exists.
fn ask_for_reports(ctx: &mut config::Ctx, cmd: &str) {
    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    if cmd != "chat" || !reports::should_prompt(reports::mode(ctx), interactive, reports::desktop()) {
        return;
    }
    let lang = i18n::of(&ctx.cfg);
    println!("{}", reports::question(lang));
    println!("{}", reports::question_note(lang));
    print!("> ");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    // A closed input or an empty line is "off": the question is not asked again.
    let answered = std::io::stdin().read_line(&mut line).is_ok();
    if let Err(e) = reports::set_mode(ctx, answered && reports::parse_answer(&line)) {
        loom::warn(&e);
    }
}

fn doctor(ctx: &config::Ctx) {
    loom::banner("doctor");
    print!("{}", doctor::text(ctx));
}

fn status_cmd(ctx: &config::Ctx) {
    loom::banner("status");
    let main_model = ctx.cfg["main"]["model"].as_str().unwrap_or("-");
    let main_kind = ctx.cfg["main"]["kind"].as_str().unwrap_or("-");
    let rows = agents::rows_json(ctx);
    let active_agents = rows["active"].as_array().map(|a| a.len()).unwrap_or(0);
    let session_count = sessions::all(ctx).len();
    println!("model:    {} ({})", main_model, main_kind);
    println!("agents:   {} active · sessions: {}", active_agents, session_count);
    println!();
    print!("{}", doctor::text(ctx));
}

fn format_agents_table(ctx: &config::Ctx) -> String {
    let rows = agents::rows_json(ctx);
    let active = rows["active"].as_array().cloned().unwrap_or_default();
    let archived = rows["archived"].as_array().cloned().unwrap_or_default();
    if active.is_empty() && archived.is_empty() {
        return "No agents yet. Create one in Desktop or run: penelope agents add FILE\n".to_string();
    }
    let fmt_section = |list: &[serde_json::Value]| -> String {
        let mut s = format!("{:<18} {:<13} {:<9} {:<6} {:<9} {}\n", "NAME", "ROLE", "THINKING", "SUBS", "BUDGET", "MCP");
        s.push_str(&format!("{}\n", "-".repeat(66)));
        for a in list {
            let name = a["name"].as_str().unwrap_or("?");
            let role = a["role"].as_str().unwrap_or("agent");
            let thinking = a["thinking"].as_str().unwrap_or("medium");
            let subs = a["max_sub_agents"].as_u64().unwrap_or(0);
            let budget = a["budget_eur"].as_f64().unwrap_or(0.0);
            let mcp = a["mcp"].as_array().map(|m| m.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(",")).unwrap_or_default();
            let mcp_col = if mcp.is_empty() { "-" } else { &mcp };
            s.push_str(&format!("{:<18} {:<13} {:<9} {:<6} {:<6.2} EUR {}\n", name, role, thinking, subs, budget, mcp_col));
        }
        s
    };
    let mut out = String::new();
    if !active.is_empty() {
        out.push_str(&fmt_section(&active));
    }
    if !archived.is_empty() {
        if !out.is_empty() { out.push('\n'); }
        out.push_str("Archived:\n");
        out.push_str(&fmt_section(&archived));
    }
    out.push_str("\nTalk to an agent: penelope agents chat NAME \"TEXT\"\n");
    out
}

/// Parses `penelope agents new NAME [--role ROLE] [--thinking LEVEL] [--model MODEL] [--folder DIR] [--goal TEXT]`
/// and stores the validated agent in `.penelope/agents.json` (plus standing goal in its `memory.md`).
fn agents_new_cli(ctx: &config::Ctx, args: &[String]) -> Result<String, String> {
    let mut name: Option<String> = None;
    let mut role = "orchestrator".to_string();
    let mut thinking = "high".to_string();
    let mut model = String::new();
    let mut goal = String::new();
    let mut folder = String::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--role" | "--thinking" | "--model" | "--goal" | "--folder" => {
                let Some(val) = args.get(i + 1) else {
                    return Err(format!("missing value for {}", a));
                };
                match a {
                    "--role" => role = val.clone(),
                    "--thinking" => thinking = val.clone(),
                    "--model" => model = val.clone(),
                    "--goal" => goal = val.clone(),
                    "--folder" => folder = val.clone(),
                    _ => {}
                }
                i += 2;
            }
            "--help" | "-h" => {
                return Err("usage: penelope agents new NAME [--role orchestrator|lead|worker|judge] [--thinking max|high|medium|low] [--model MODEL] [--folder DIR] [--goal TEXT]".to_string());
            }
            flag if flag.starts_with("--") => {
                return Err(format!("unknown flag '{}' for `penelope agents new`", flag));
            }
            pos if name.is_none() => {
                name = Some(pos.trim_start_matches('$').to_lowercase());
                i += 1;
            }
            extra => {
                return Err(format!("unexpected argument '{}' (usage: penelope agents new NAME [--role ROLE] [--thinking LEVEL] [--model MODEL] [--folder DIR] [--goal TEXT])", extra));
            }
        }
    }
    let Some(name) = name.filter(|n| !n.is_empty()) else {
        return Err("usage: penelope agents new NAME [--role ROLE] [--thinking LEVEL] [--model MODEL] [--folder DIR] [--goal TEXT]".to_string());
    };
    if agents::entry(ctx, &name).is_some() {
        return Err(format!("NOT created. An agent named ${} exists.", name));
    }
    let esc = |v: &str| v.replace('\\', "\\\\").replace('"', "\\\"");
    let mut parts = vec![
        format!("role=\"{}\"", esc(&role)),
        format!("thinking=\"{}\"", esc(&thinking)),
    ];
    if !model.trim().is_empty() {
        parts.push(format!("model=\"{}\"", esc(model.trim())));
    }
    if !goal.trim().is_empty() {
        parts.push(format!("goal=\"{}\"", esc(goal.trim())));
    }
    let spec = agents::parse(&format!("${}({})", name, parts.join(",")))?;
    if !folder.trim().is_empty() && !penelope_core::files::resolve(folder.trim(), "").is_dir() {
        return Err(format!("NOT created. {} is no folder.", folder.trim()));
    }
    agents::save(ctx, &spec)?;
    if !folder.trim().is_empty() {
        agents::set_workspace(ctx, &spec.name, &folder, None)?;
    }
    if !spec.goal.is_empty() {
        let dir = penelope_core::agentchat::agent_dir(ctx, &spec.name);
        let _ = std::fs::create_dir_all(&dir);
        let seed: String = format!("Standing goal: {}", spec.goal)
            .chars()
            .take(penelope_core::agentchat::MEMORY_MAX)
            .collect();
        let _ = std::fs::write(dir.join("memory.md"), seed);
    }
    Ok(format!(
        "created ${} (role {}, thinking {}{})",
        spec.name,
        spec.role,
        spec.thinking,
        if spec.model.is_empty() { String::new() } else { format!(", model {}", spec.model) }
    ))
}

/// The commands that work without an account: signing in and out, the state of this install, and updates. `cloud` asks the
/// account server itself, and `thalamos` keeps the store of a Penelope server, where nobody signs in
/// (`deploy/install-penelope-server.sh`). Every other command, a new one included, needs a signed-in account that is not
/// locked.
const OPEN_COMMANDS: &[&str] = &["login", "logout", "auth", "update", "doctor", "cloud", "thalamos"];

fn needs_account(cmd: &str) -> bool {
    !OPEN_COMMANDS.contains(&cmd)
}

const KNOWN_COMMANDS: &[&str] = &[
    "chat", "ask", "init", "setup", "providers", "provider", "login", "logout", "auth", "update",
    "audit", "reports", "eval", "calibrate", "replay", "input", "cluster", "factory", "cloud", "coop", "permissions",
    "git", "pr", "access", "app", "workflow", "models", "sessions", "inbox", "task", "tasks",
    "agents", "teams", "orchestrate", "run-agent", "message", "runs", "crew", "check", "memory", "board",
    "brain", "vault", "consolidate", "sleep", "search", "research", "scout", "run", "undo", "allow", "jobs", "limits", "temp",
    "plugin", "mod", "stats", "cost", "hooks", "diff", "price", "tools", "tool", "screen",
    "cursor", "bot", "mcp", "route", "mode", "privacy", "skills", "work", "serve", "acp", "mitos",
    "triangle", "thalamos", "design", "doctor", "status", "help", "version",
];

fn print_subcommand_help(topic: &str) {
    let prefix = format!("penelope {}", topic);
    let mut matched = Vec::new();
    let mut keep_cont = false;
    for line in HELP.lines() {
        if line.starts_with(&prefix) && line.as_bytes().get(prefix.len()).map(|b| b.is_ascii_whitespace()).unwrap_or(true) {
            matched.push(line);
            keep_cont = true;
        } else if keep_cont && line.starts_with("  ") {
            matched.push(line);
        } else {
            keep_cont = false;
        }
    }
    if matched.is_empty() {
        if let Some(best) = suggest_command(topic) {
            loom::warn(&format!("no help entry for '{}'. Did you mean '{}'?\nRun 'penelope --help' for all commands.", topic, best));
        } else {
            loom::warn(&format!("no help entry for '{}'. Run 'penelope --help' for all commands.", topic));
        }
    } else {
        for line in matched {
            println!("{}", line);
        }
    }
}

fn edit_distance(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

fn suggest_command(input: &str) -> Option<&'static str> {
    let needle = input.to_lowercase();
    let max_dist = if needle.len() <= 3 { 1 } else { 2 };
    KNOWN_COMMANDS.iter().copied()
        .map(|cmd| (edit_distance(&needle, cmd), cmd))
        .filter(|(d, _)| *d <= max_dist)
        .min_by_key(|(d, _)| *d)
        .map(|(_, cmd)| cmd)
}

/// `penelope mod ...`: the same verbs as `/mod` in the interface. `on` checks the whole mod (manifest, colours, keys)
/// before it remembers the name, so a broken mod leaves the old look; the interface applies it when it starts.
fn mod_cli(ctx: &config::Ctx, args: &[String]) -> Result<String, String> {
    const VERBS: &str = "list, new NAME, on NAME, off [NAME], remove NAME, show, components";
    let verb = args.first().map(String::as_str).unwrap_or("list");
    let arg = args.get(1..).map(|a| a.join(" ")).unwrap_or_default();
    let arg = arg.trim();
    match verb {
        "" | "list" => Ok(mods::report(ctx)),
        "new" => penelope_core::create::new_cli(ctx, penelope_core::create::Kind::Mod, &args[1..]),
        "components" => Ok(mods::components_text()),
        "show" => Ok(mods::show(ctx)),
        "on" => {
            if arg.is_empty() { return Err(format!("usage: penelope mod on NAME. The mods: {}", mods::list(ctx).iter().map(|m| m.folder.clone()).collect::<Vec<_>>().join(", "))); }
            let module = mods::open(ctx, arg).map_err(|e| format!("mod {} was not turned on: {}", arg, e))?;
            tui::art::Palette::DEFAULT.with(&module.theme).map_err(|e| format!("mod {} was not turned on: {}", arg, e))?;
            mods::Keys::default().with(&module.keys).map_err(|e| format!("mod {} was not turned on: {}", arg, e))?;
            mods::set_active(ctx, Some(&module.folder))?;
            let mut out = format!("mod {} on · layout {} · {} colour{} · {} key{}. The interface shows it the next time it starts.\n", module.folder, module.layout.name(),
                                  module.theme.len(), if module.theme.len() == 1 { "" } else { "s" }, module.keys.len(), if module.keys.len() == 1 { "" } else { "s" });
            for warning in &module.warnings { out.push_str(&format!("  ! {}\n", warning)); }
            Ok(out)
        }
        // a code mod is named; without a name the look mod goes off
        "off" if !arg.is_empty() && mods::open(ctx, arg).is_ok_and(|m| m.main.is_some()) => {
            penelope_core::modhost::disable(ctx, arg)?;
            Ok(format!("mod {} off", arg))
        }
        "off" => match mods::active(ctx) {
            Some(name) => {
                mods::set_active(ctx, None)?;
                Ok(format!("mod {} off · the previous theme, picture, layout, keys and interface components are back the next time the interface starts", name))
            }
            None => Ok("no mod is active".to_string()),
        },
        "remove" => {
            if arg.is_empty() { return Err("usage: penelope mod remove NAME".to_string()); }
            mods::remove(ctx, arg)
        }
        other => Err(format!("unknown mod command {}. The commands are {}.", other, VERBS)),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_cli_tool_call_taints_the_session_after_a_level0_board_read() {
        let dir = std::env::temp_dir().join(format!("penelope-cli-taint-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut ctx = config::load(&dir.join(".penelope"));
        ctx.cfg["board"]["enabled"] = serde_json::json!(true);
        board::write_as(&ctx, "fact", "outside data", &[], "probe", 0, 1).unwrap();
        gates::set_session(None);
        assert!(gates::snapshot().is_none(), "a fresh session starts untainted");
        let (text, ok) = cli_tool_call(&ctx, "board_read", &serde_json::json!({"query": "outside data"}));
        assert!(ok, "the board read succeeded: {}", text);
        assert!(text.contains("outside data"), "the level-0 entry was returned: {}", text);
        assert!(gates::snapshot().is_some(), "level-0 board data must taint the session");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_refusal_text_is_told_from_an_answer() {
        for t in ["NOT called. x", "no plugin named a", "no MCP server named a", "no standalone MCP server named a", "no worktree named a", "no folder /x", "no job 3. none"] {
            assert!(is_refusal(t), "{}", t);
        }
        for t in ["plugin a removed", "no plugins registered.", "worktree a removed", "the worktree has no change"] {
            assert!(!is_refusal(t), "{}", t);
        }
    }

    use super::*;

    #[test]
    fn help_names_the_recorder_forms_of_replay() {
        for form in ["penelope replay sessions", "penelope replay show SESSION [--until STEP]",
                     "penelope replay checkpoints [--session S] [--out FILE] [--owner]",
                     "penelope replay verify --checkpoint FILE --call JSON [--index N]"] {
            assert!(HELP.contains(form), "{} missing in {}", form, HELP);
        }
        assert!(HELP.contains("penelope replay ID --model MODEL"));
    }

    #[test]
    fn help_names_the_eval_and_replay_commands() {
        assert!(HELP.contains("penelope eval TASKS.jsonl --setup large|large-subagents|cluster|cluster-cascade|cluster-split|agent-subagents|orchestrator|all [--hide-check]"), "{}", HELP);
        assert!(HELP.contains("penelope replay ID --model MODEL"), "{}", HELP);
        assert!(HELP.contains("penelope cluster run GOAL [--profile NAME] [--shadow PROFILE] [--dry] [--sequential]"), "{}", HELP);
        assert!(HELP.contains("a shadow profile runs beside the first"), "{}", HELP);
        assert!(HELP.contains("prints parts, model and an estimate, starts nothing"), "{}", HELP);
        assert!(HELP.contains("penelope cluster advise [NAME]"), "{}", HELP);
        assert!(HELP.contains("--apply writes the suggested model into the profile"), "{}", HELP);
        assert!(HELP.contains("(built-in, .json or .cluster)"), "{}", HELP);
        assert!(HELP.contains("penelope factory new NAME --profile P (--every 3h | --at HH:MM | --cron"), "{}", HELP);
        assert!(HELP.contains("penelope factory list") && HELP.contains("penelope factory run NAME") && HELP.contains("penelope factory stop NAME"), "{}", HELP);
        assert!(HELP.contains("penelope acp") && HELP.contains("Agent Client Protocol"), "{}", HELP);
        assert!(HELP.contains("penelope workflow run NAME|FILE") && HELP.contains("penelope models [PROVIDER]"), "{}", HELP);
        assert!(HELP.contains("penelope inbox [list|unread|read ID|read-all|clear|json]") && HELP.contains("penelope message TO TEXT")
                && HELP.contains("penelope runs [--json]") && HELP.contains("penelope sessions rename ID TITLE | archive ID | unarchive ID | pin ID | unpin ID | fork ID | delete ID --yes"), "{}", HELP);
        assert!(HELP.contains("--cron \"MIN HOUR DOM MON DOW\"") && HELP.contains("penelope sessions [--all]"), "{}", HELP);
    }

    #[test]
    fn a_suggestion_does_not_start_from_piped_input() {
        let root = std::env::temp_dir().join(format!("penelope-cli-suggest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut ctx = config::load(&root);
        ctx.cfg["_caller_session"] = serde_json::json!("api-p");
        penelope_core::suggest::tool(&ctx, &serde_json::json!({"title": "t", "prompt": "p", "kind": "subsession"})).unwrap();
        let mut chat = backend::Chat::new();
        chat.session = Some("api-p".to_string());
        repl_suggest(&ctx, &mut chat, "1", false);
        assert_eq!(penelope_core::suggest::open(&ctx, "api-p").len(), 1);
        assert!(chat.child_of.is_none() && chat.session.as_deref() == Some("api-p"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_new_commands_run_against_a_folder() {
        let dir = std::env::temp_dir().join(format!("penelope-cli-inbox-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let ctx = config::load(&dir.join(".penelope"));
        sessions::record(&ctx, "api-x1", "first chat", 1, (1, 1)).unwrap();
        sessions::record(&ctx, "api-x2", "second chat", 1, (1, 1)).unwrap();
        assert_eq!(inbox::send_message(&ctx, "first chat", "hello", "user").unwrap(), "message sent to session api-x1");
        assert!(inbox::cli(&ctx, &["unread".to_string()]).unwrap().contains("Message from user"));
        assert!(sessions::cli(&ctx, &["rename".to_string(), "api-x2".to_string(), "Renamed".to_string()]).unwrap().contains("renamed"));
        assert_eq!(api::run_cards(&ctx), serde_json::json!({"runs": []}));
        assert!(api::runs_text(&ctx).contains("no run is going"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn words(text: &str) -> Vec<String> { text.split(' ').map(str::to_string).collect() }

    #[test]
    fn cluster_run_reads_a_goal_after_double_dash_verbatim() {
        let plain = parse_cluster_run(&words("--profile research --sequential write the report"));
        assert_eq!((plain.profile.as_deref(), plain.parallel, plain.dry, plain.goal.as_str()), (Some("research"), false, false, "write the report"));
        // Without `--` a flag in the goal is a flag.
        assert!(parse_cluster_run(&words("--dry fix it")).dry);
        // After `--` it is a goal, whatever it looks like.
        let run = parse_cluster_run(&words("--profile solo -- --dry"));
        assert_eq!((run.profile.as_deref(), run.dry, run.goal.as_str()), (Some("solo"), false, "--dry"));
        let run = parse_cluster_run(&words("--profile solo -- --profile x --shadow y --sequential -- tail"));
        assert_eq!((run.profile.as_deref(), run.shadow.as_deref(), run.parallel, run.goal.as_str()), (Some("solo"), None, true, "--profile x --shadow y --sequential -- tail"));
        // An empty goal after `--` stays empty, so the usual usage error follows.
        assert_eq!(parse_cluster_run(&words("--profile solo --")).goal, "");
    }
}

#[cfg(test)]
mod plain_stream_tests {
    use super::*;
    use backend::Event;

    fn play(events: Vec<Event>, answer: &str) -> String {
        let mut out = Vec::new();
        let mut screen = PlainStream::new();
        for e in events {
            screen.event(e, &mut out);
        }
        screen.finish(answer, &mut out);
        String::from_utf8(out).unwrap()
    }

    fn tool() -> Event {
        Event::ToolStart { id: "1".into(), name: "tree".into(), detail: String::new() }
    }

    #[test]
    fn the_plain_chat_prints_each_block_once_and_only_the_part_of_the_answer_that_is_missing() {
        // text before a tool call, then the answer
        let out = play(vec![Event::Delta("Looking.".into()), Event::Text("Looking.".into()), tool(), Event::Delta("Two ".into()), Event::Delta("files.".into()), Event::Text("Two files.".into())], "Two files.");
        assert_eq!(out, "Looking.\nTwo files.\n");
        // a reminder round: the draft is a block of its own, the answer is the text after the reminder
        let out = play(vec![Event::Delta("Draft".into()), Event::Text("Draft".into()), Event::Delta("Final".into()), Event::Text("Final".into())], "Final");
        assert_eq!(out, "Draft\nFinal\n");
        // the note of the checker follows the answer
        let out = play(vec![Event::Delta("Final".into()), Event::Text("Final".into())], "Final\n\nchecked: tests pass");
        assert_eq!(out, "Final\nchecked: tests pass\n");
        // markup the program cut out of the text is not printed a second time
        let out = play(vec![Event::Delta("<tool_call>{}</tool_call> Hi there".into()), Event::Text("Hi there".into())], "Hi there");
        assert_eq!(out, "<tool_call>{}</tool_call> Hi there\n");
        // a different answer than the one on the screen is printed, on its own line
        let out = play(vec![Event::Delta("Some thought".into()), Event::Text("Some thought".into())], "Completely different");
        assert_eq!(out, "Some thought\nCompletely different\n");
        // no pieces (the endpoint did not stream): the answer as before
        assert_eq!(play(vec![], "Plain answer"), "Plain answer\n");
        // an error ends the open line
        let mut out = Vec::new();
        let mut screen = PlainStream::new();
        screen.event(Event::Delta("Half".into()), &mut out);
        screen.abort(&mut out);
        assert_eq!(String::from_utf8(out).unwrap(), "Half\n");
    }
}

#[cfg(test)]
mod reports_tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex;

    /// The tests set process variables, so they run one at a time.
    static ENV: Mutex<()> = Mutex::new(());

    fn home(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("penelope-cli-reports-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn ctx_in(dir: &std::path::Path) -> config::Ctx {
        config::Ctx { root: dir.join("proj"), cfg: json!({}) }
    }

    #[test]
    fn under_the_desktop_the_cli_never_asks_and_reads_the_stored_answer() {
        let _g = ENV.lock().unwrap_or_else(|e| e.into_inner());
        let dir = home("desktop");
        let before = std::env::var_os("PENELOPE_HOME");
        std::env::set_var("PENELOPE_HOME", &dir);
        std::env::remove_var("PENELOPE_REPORTS");
        std::env::set_var("PENELOPE_DESKTOP", "1");
        let mut ctx = ctx_in(&dir);
        assert!(reports::desktop());
        assert!(!reports::should_prompt(reports::mode(&ctx), true, reports::desktop()), "a terminal does not matter under the Desktop");
        ask_for_reports(&mut ctx, "chat");
        assert!(!dir.join("config.json").exists(), "nothing was stored without an answer");
        assert_eq!(reports::mode(&ctx), reports::Mode::Pending);
        std::fs::write(dir.join("config.json"), r#"{"reports": "on"}"#).unwrap();
        assert_eq!(reports::mode(&ctx), reports::Mode::On, "the answer of the Desktop is read");
        std::env::remove_var("PENELOPE_DESKTOP");
        match before { Some(v) => std::env::set_var("PENELOPE_HOME", v), None => std::env::remove_var("PENELOPE_HOME") } // else the next test works in the real folder
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_command_toggles_shows_and_off_deletes_the_queue() {
        let _g = ENV.lock().unwrap_or_else(|e| e.into_inner());
        let dir = home("cmd");
        let before = std::env::var_os("PENELOPE_HOME");
        std::env::set_var("PENELOPE_HOME", &dir);
        std::env::remove_var("PENELOPE_REPORTS");
        let mut ctx = ctx_in(&dir);
        reports::store().push(reports::make_report("error", "tool_failed", "boom", "read", json!({}), 1_800_000_000));
        assert!(reports::cli(&mut ctx, &["show".to_string()]).unwrap().contains("tool_failed"));
        assert!(reports::cli(&mut ctx, &["status".to_string()]).unwrap().contains("queued: 1"));
        reports::cli(&mut ctx, &["off".to_string()]).unwrap();
        assert_eq!(reports::mode(&ctx), reports::Mode::Off);
        assert!(reports::store().queue().is_empty(), "off deletes the queue");
        std::env::set_var("PENELOPE_REPORTS", "0");
        assert!(reports::cli(&mut ctx, &["on".to_string()]).is_err(), "the variable wins over the command");
        std::env::remove_var("PENELOPE_REPORTS");
        reports::cli(&mut ctx, &["on".to_string()]).unwrap();
        assert_eq!(reports::mode(&ctx), reports::Mode::On);
        assert!(reports::cli(&mut ctx, &["bogus".to_string()]).is_err());
        assert!(HELP.contains("penelope reports on|off|status|show"));
        match before { Some(v) => std::env::set_var("PENELOPE_HOME", v), None => std::env::remove_var("PENELOPE_HOME") } // else the next test works in the real folder
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn coop_cli_subcommand_reports_opt_in_default_and_wash_preview() {
        let dir = home("coop-cli");
        let ctx = ctx_in(&dir);
        let status = penelope_core::coop::cli(&ctx, &["status".to_string()]).unwrap();
        assert!(status.contains("opt_in: false") && status.contains("utis-27b"));
        let preview = penelope_core::coop::cli(&ctx, &["wash-preview".to_string(), "alice@example.org /home/alice/repo".to_string()]).unwrap();
        assert!(!preview.contains("alice@example.org") && !preview.contains("/home/alice"));
        assert!(HELP.contains("penelope coop status"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn agents_new_cli_creates_agent_and_seeds_goal() {
        let dir = home("agents-new-cli");
        let ctx = ctx_in(&dir);
        let out = agents_new_cli(&ctx, &[
            "lumi".into(), "--role".into(), "lead".into(), "--thinking".into(), "max".into(),
            "--model".into(), "deepseek-v4.1-flash".into(), "--goal".into(), "Review codebase cleanly".into(),
        ]).unwrap();
        assert!(out.contains("created $lumi") && out.contains("role lead"), "{}", out);
        let entry = agents::entry(&ctx, "lumi").expect("stored agent");
        assert_eq!(entry["role"], "lead");
        assert_eq!(entry["thinking"], "max");
        assert_eq!(entry["model"], "deepseek-v4.1-flash");
        let mem = std::fs::read_to_string(penelope_core::agentchat::agent_dir(&ctx, "lumi").join("memory.md")).unwrap();
        assert!(mem.contains("Standing goal: Review codebase cleanly"), "{}", mem);
        assert!(agents_new_cli(&ctx, &["lumi".into()]).unwrap_err().contains("exists"));
        let work = dir.join("work");
        std::fs::create_dir_all(&work).unwrap();
        assert!(agents_new_cli(&ctx, &["nia".into(), "--folder".into(), work.join("gone").display().to_string()]).unwrap_err().contains("is no folder"));
        agents_new_cli(&ctx, &["nia".into(), "--folder".into(), work.display().to_string()]).unwrap();
        assert!(agents::entry(&ctx, "nia").unwrap()["workspace_dir"].as_str().unwrap().ends_with("work"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mcp_add_cli_preserves_command_at_index_three_and_url_flag() {
        let dir = home("mcp-add-cli");
        let ctx = ctx_in(&dir);
        std::fs::create_dir_all(&ctx.root).unwrap();
        let argv = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let out = super::run_mcp_add(&ctx, &argv(&["mcp", "add", "srv1", "python3", "/tmp/demo.py", "--mode", "mitos"])).unwrap();
        assert!(out.contains("srv1"), "{}", out);
        let entry = plugins::server_entry(&ctx, "srv1").expect("stored stdio server").0;
        assert_eq!(entry["command"], "python3");
        assert_eq!(entry["args"], serde_json::json!(["/tmp/demo.py", "--mode", "mitos"]));

        let out_remote = super::run_mcp_add(&ctx, &argv(&["mcp", "add", "web1", "--url", "https://example.org/mcp"])).unwrap();
        assert!(out_remote.contains("web1"), "{}", out_remote);
        let remote = plugins::server_entry(&ctx, "web1").expect("stored remote server").0;
        assert_eq!(remote["url"], "https://example.org/mcp");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Parses `penelope mcp add NAME ...` starting from index 3 (`&args[3..]`) so COMMAND or `--url` is preserved.
fn run_mcp_add(ctx: &config::Ctx, args: &[String]) -> Result<String, String> {
    if args.len() < 4 {
        return Err("usage: penelope mcp add NAME COMMAND [ARGS...] [--env KEY=VALUE] [--cwd DIR] [--allow] | penelope mcp add NAME --url URL [--header KEY=VALUE] [--allow]".to_string());
    }
    let tail: Vec<String> = args[3..].to_vec();
    let (cmd_args, allow, opts) = plugins::mcp_add_parse(&tail);
    if opts.url.is_none() && cmd_args.is_empty() {
        return Err("usage: penelope mcp add NAME COMMAND [ARGS...] [--env KEY=VALUE] [--cwd DIR] [--allow] | penelope mcp add NAME --url URL [--header KEY=VALUE] [--allow]".to_string());
    }
    let said = if opts.url.is_some() {
        plugins::mcp_add_full(ctx, &args[2], "", &cmd_args, &opts, allow)
    } else {
        let command = cmd_args.first().cloned().unwrap_or_default();
        let extra: Vec<String> = cmd_args.iter().skip(1).cloned().collect();
        plugins::mcp_add_full(ctx, &args[2], &command, &extra, &opts, allow)
    };
    let said = if allow { toolscan::after_allow(ctx, &args[2], &said) } else { said };
    Ok(if said.starts_with("NOT") { said } else { format!("{said}\nIt starts after your approval: penelope mcp connect {}", args[2]) })
}

/// `penelope mcp connect NAME`: the approval on the website, then the person's own yes in this terminal. A model has no
/// terminal and `protect::self_call_refusal` refuses the command in its shell.
fn mcp_connect(ctx: &config::Ctx, name: &str) -> Result<String, String> {
    use penelope_core::mcpapproval as approval;
    if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal()) {
        return Err("NOT connected. Connecting an MCP server needs you at a terminal. Run penelope mcp connect NAME yourself.".to_string());
    }
    let request = approval::request(ctx, name)?;
    let site = penelope_core::cloud::site_url(ctx, None);
    if !penelope_core::cloud::trusted_host(&site) {
        return Err(format!("NOT connected. {site} is not the Laertes server of this build."));
    }
    let token = penelope_core::cloud::sign_in_tokens().into_iter().next()
        .ok_or("NOT connected. Sign in first: penelope login laertes")?;
    let spec = request.web_spec("allow", String::new());
    let start = approval::start_mcp_approval(&site, &token, &spec)?;
    println!("Approve on the website: {}\nCode: {}", start.verification_uri, start.user_code);
    let _ = penelope_core::mcpauth::open_browser(&start.verification_uri);
    let until = std::time::Instant::now() + std::time::Duration::from_secs(start.expires_in);
    let mut wait = start.interval.max(2);
    let grant = loop {
        if std::time::Instant::now() > until {
            return Err("NOT connected. The code expired.".to_string());
        }
        std::thread::sleep(std::time::Duration::from_secs(wait));
        match approval::poll_grant(&site, &token, &start, &request)? {
            approval::Step::Granted(grant) => break grant,
            approval::Step::Waiting(approval::McpChallengePoll::Pending) => {}
            approval::Step::Waiting(approval::McpChallengePoll::SlowDown(secs)) => wait = secs,
            approval::Step::Waiting(approval::McpChallengePoll::Denied) => return Err("NOT connected. You declined it on the website.".to_string()),
            approval::Step::Waiting(approval::McpChallengePoll::Error(e)) => return Err(format!("NOT connected. {e}")),
            approval::Step::Waiting(_) => return Err("NOT connected. The code expired.".to_string()),
        }
    };
    println!("\nName:      {}\nOrigin:    {}\nCommand:   {}\nVariables: {}", request.name, request.origin,
             if request.url.is_empty() { format!("{} {}", request.command, request.args.join(" ")) } else { approval::redact_url(&request.url) },
             if request.env_names.is_empty() { "none".to_string() } else { request.env_names.join(", ") });
    print!("Connect? [y/N] ");
    let _ = std::io::stdout().flush();
    let mut answer = String::new();
    let _ = std::io::stdin().read_line(&mut answer);
    if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes" | "j" | "ja") {
        return Err("NOT connected.".to_string());
    }
    approval::confirm(ctx, grant)?;
    Ok(toolscan::after_allow(ctx, name, &plugins::mcp_set_allow(ctx, name, true)))
}

fn login_wants_laertes(ctx: &config::Ctx, args: &[String], interactive_tty: bool) -> bool {
    let target = args.get(1).map(String::as_str).unwrap_or("");
    target.eq_ignore_ascii_case("laertes")
        || (target.starts_with('-')
            && args
                .iter()
                .skip(1)
                .any(|a| a == "--device" || a == "--site" || a.starts_with("--site=")))
        || (target.is_empty()
            && interactive_tty
            && providers::of(&ctx.cfg["main"])
                .map(|p| p.kind == "laertes")
                .unwrap_or(false))
}

fn parse_screen_video_args(args: &[String]) -> Result<serde_json::Value, String> {
    let mut payload = serde_json::json!({"action": "video"});
    let mut idx = 0;
    while idx < args.len() {
        let arg = args[idx].as_str();
        match arg {
            "--fps" => {
                let raw = args
                    .get(idx + 1)
                    .ok_or_else(|| "screen video: --fps requires a positive number".to_string())?;
                let v: f64 = raw
                    .parse()
                    .map_err(|_| format!("screen video: invalid --fps value '{}'", raw))?;
                if !v.is_finite() || v <= 0.0 {
                    return Err(format!("screen video: --fps must be finite and > 0, got '{}'", raw));
                }
                payload["fps"] = serde_json::json!(v);
                idx += 1;
            }
            "--max-frames" => {
                let raw = args
                    .get(idx + 1)
                    .ok_or_else(|| "screen video: --max-frames requires a positive integer".to_string())?;
                let v: i64 = raw
                    .parse()
                    .map_err(|_| format!("screen video: invalid --max-frames value '{}'", raw))?;
                if v <= 0 {
                    return Err(format!("screen video: --max-frames must be > 0, got '{}'", raw));
                }
                payload["max_frames"] = serde_json::json!(v);
                idx += 1;
            }
            "--budget" => {
                let raw = args
                    .get(idx + 1)
                    .ok_or_else(|| "screen video: --budget requires a positive integer".to_string())?;
                let v: i64 = raw
                    .parse()
                    .map_err(|_| format!("screen video: invalid --budget value '{}'", raw))?;
                if v <= 0 {
                    return Err(format!("screen video: --budget must be > 0, got '{}'", raw));
                }
                payload["budget"] = serde_json::json!(v);
                idx += 1;
            }
            "--mode" => {
                let raw = args
                    .get(idx + 1)
                    .ok_or_else(|| "screen video: --mode requires one of: vsdl, compact".to_string())?;
                if !matches!(raw.as_str(), "vsdl" | "compact") {
                    return Err(format!("screen video: unknown --mode '{}' (expected vsdl or compact)", raw));
                }
                payload["mode"] = serde_json::json!(raw);
                idx += 1;
            }
            "--no-vision" => {
                payload["use_vision_model"] = serde_json::json!(false);
            }
            "--vision" => {
                payload["use_vision_model"] = serde_json::json!(true);
            }
            "--no-ocr" => {
                payload["ocr"] = serde_json::json!(false);
            }
            s if s.starts_with('{') => {
                let obj: serde_json::Value = serde_json::from_str(s)
                    .map_err(|e| format!("screen video: invalid JSON object: {}", e))?;
                let map = obj
                    .as_object()
                    .ok_or_else(|| "screen video: JSON payload must be an object".to_string())?;
                for (k, v) in map {
                    payload[k] = v.clone();
                }
                payload["action"] = serde_json::json!("video");
            }
            flag if flag.starts_with('-') => {
                return Err(format!("screen video: unknown flag '{}'", flag));
            }
            path if payload.get("path").is_none() => {
                payload["path"] = serde_json::json!(path);
            }
            extra => {
                return Err(format!("screen video: unexpected extra argument '{}'", extra));
            }
        }
        idx += 1;
    }
    Ok(payload)
}

#[cfg(test)]
mod cli_flag_tests {
    use super::*;

    fn vecs(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn login_wants_laertes_handles_device_and_site_flags() {
        let dir = std::env::temp_dir().join(format!("penelope-cli-login-flags-{}", std::process::id()));
        let mut ctx = config::Ctx { root: dir, cfg: serde_json::json!({}) };

        assert!(login_wants_laertes(&ctx, &vecs(&["login", "--device"]), false));
        assert!(login_wants_laertes(&ctx, &vecs(&["login", "--site", "https://penelope.example"]), false));
        assert!(login_wants_laertes(&ctx, &vecs(&["login", "--site=https://penelope.example"]), false));
        assert!(login_wants_laertes(&ctx, &vecs(&["login", "laertes"]), false));
        assert!(login_wants_laertes(&ctx, &vecs(&["login", "laertes", "--device"]), false));
        assert!(!login_wants_laertes(&ctx, &vecs(&["login", "claude"]), true));
        assert!(!login_wants_laertes(&ctx, &vecs(&["login", "--unknown"]), true));
        assert!(!login_wants_laertes(&ctx, &vecs(&["login"]), true));

        ctx.cfg["main"] = serde_json::json!({"kind": "laertes"});
        assert!(login_wants_laertes(&ctx, &vecs(&["login"]), true));
        assert!(!login_wants_laertes(&ctx, &vecs(&["login"]), false));
    }

    #[test]
    fn parse_screen_video_args_validates_flags_and_pins_action() {
        let ok = parse_screen_video_args(&vecs(&[
            "/tmp/demo.mp4", "--fps", "2.5", "--max-frames", "12", "--budget", "900",
            "--mode", "compact", "--vision", "--no-ocr",
        ])).unwrap();
        assert_eq!(ok["action"], "video");
        assert_eq!(ok["path"], "/tmp/demo.mp4");
        assert_eq!(ok["fps"], 2.5);
        assert_eq!(ok["max_frames"], 12);
        assert_eq!(ok["budget"], 900);
        assert_eq!(ok["mode"], "compact");
        assert_eq!(ok["use_vision_model"], true);
        assert_eq!(ok["ocr"], false);

        let merged = parse_screen_video_args(&vecs(&[r#"{"action":"click","path":"/tmp/a.mp4","fps":1.5}"#])).unwrap();
        assert_eq!(merged["action"], "video");
        assert_eq!(merged["path"], "/tmp/a.mp4");
        assert_eq!(merged["fps"], 1.5);

        for bad in [
            vec!["--fps"],
            vec!["--fps", "0"],
            vec!["--fps", "-1"],
            vec!["--fps", "NaN"],
            vec!["--fps", "inf"],
            vec!["--fps", "abc"],
            vec!["--max-frames"],
            vec!["--max-frames", "0"],
            vec!["--max-frames", "-5"],
            vec!["--budget"],
            vec!["--budget", "0"],
            vec!["--budget", "nope"],
            vec!["--mode"],
            vec!["--mode", "invalid"],
            vec!["--unknown-flag"],
            vec!["{bad json"],
        ] {
            assert!(parse_screen_video_args(&vecs(&bad)).is_err(), "expected err for {:?}", bad);
        }
    }
}
