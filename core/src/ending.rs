//! Ending programs from a shell command. On 26.12.2026 a run ended every process with `chrom` in its name to get rid of
//! its own test browsers; that also hit the browsers of another job. A shell command of a turn carries the mark
//! `PENELOPE_STARTED_BY`, and its children inherit it. So a model may end what its own chat started, by name or by
//! number. A command that would end anything else is refused with the numbers of its own programs, and a plain
//! `kill NUMBER` of a foreign program asks the person. Best effort: a shell can hide a kill in a script.

use crate::config::Ctx;

pub const MARK: &str = "PENELOPE_STARTED_BY";

/// Whose programs these are: the chat, for an agent the chat it works for, without a chat the state folder.
pub fn owner(ctx: &Ctx) -> String {
    ["_grant_session", "_session"].iter().filter_map(|k| ctx.cfg[*k].as_str()).find(|s| !s.is_empty()).map(str::to_string)
        .unwrap_or_else(|| ctx.root.to_string_lossy().to_string())
}

/// What a command ends.
#[derive(Debug, Clone, PartialEq)]
enum Aim {
    /// By name, with the words for `pgrep` that find the same programs.
    Name(Vec<String>),
    /// By numbers written in the command.
    Numbers(Vec<u32>),
    /// Whatever a list, a port or `-1` gives when the command runs.
    List,
}

/// One simple command: its words, and the number of the command it stands in as `$(...)`.
#[derive(Debug, Default)]
struct Simple {
    words: Vec<String>,
    inside: Option<usize>,
}

/// Splits a shell line into simple commands. It knows quotes, `$(...)`, backticks, pipes and lists; that is enough to
/// tell a `kill` that runs from the word in a search or a text.
fn split(command: &str) -> Vec<Simple> {
    let mut all: Vec<Simple> = vec![Simple::default()];
    let mut open: Vec<usize> = Vec::new();
    let (mut word, mut started) = (String::new(), false);
    let mut quote = None;
    let mut chars = command.chars().peekable();
    fn close(all: &mut [Simple], word: &mut String, started: &mut bool) {
        if *started {
            if let Some(s) = all.last_mut() { s.words.push(std::mem::take(word)); }
            *started = false;
        }
    }
    while let Some(c) = chars.next() {
        if quote == Some('\'') {
            if c == '\'' { quote = None; } else { word.push(c); }
            continue;
        }
        let sub = (c == '$' && chars.peek() == Some(&'(')) || (c == '`' && open.last().map(|o| o & 1) != Some(1));
        if sub {
            if c == '$' { chars.next(); }
            word.push_str("$()");
            started = true;
            close(&mut all, &mut word, &mut started);
            let parent = all.len() - 1;
            open.push(parent * 2 + usize::from(c == '`'));
            all.push(Simple { words: Vec::new(), inside: Some(parent) });
            continue;
        }
        if quote == Some('"') && !matches!(c, ')' | '`') {
            match c {
                '"' => quote = None,
                '\\' => word.extend(chars.next()),
                _ => word.push(c),
            }
            continue;
        }
        match c {
            '\'' | '"' => { quote = if quote.is_some() { None } else { Some(c) }; started = true; }
            '\\' => { if let Some(n) = chars.next().filter(|n| *n != '\n') { word.push(n); started = true; } }
            ')' | '`' if !open.is_empty() => {
                close(&mut all, &mut word, &mut started);
                let parent = open.pop().map(|o| o / 2);
                all.push(Simple { words: Vec::new(), inside: parent.and_then(|p| all[p].inside) });
            }
            ';' | '&' | '|' | '\n' | '(' | ')' => {
                close(&mut all, &mut word, &mut started);
                let inside = all.last().and_then(|s| s.inside);
                all.push(Simple { words: Vec::new(), inside });
            }
            '#' if !started => while chars.peek().is_some_and(|n| *n != '\n') { chars.next(); },
            c if c.is_whitespace() => close(&mut all, &mut word, &mut started),
            c => { word.push(c); started = true; }
        }
    }
    close(&mut all, &mut word, &mut started);
    for s in &mut all { without_redirects(&mut s.words); }
    all
}

/// `2>/dev/null` and `> out.log` are no arguments of the program.
fn without_redirects(words: &mut Vec<String>) {
    let mut i = 0;
    while i < words.len() {
        let rest = words[i].trim_start_matches(|c: char| c.is_ascii_digit());
        if !rest.starts_with(['>', '<']) { i += 1; continue; }
        let alone = rest.trim_start_matches(['>', '<']).is_empty();
        words.drain(i..(i + 1 + usize::from(alone)).min(words.len()));
    }
}

/// How many words `sudo -u rene`, `timeout -s KILL 9` or `xargs -I PID` take before the program they start.
fn before_program(wrapper: &str, words: &[String]) -> usize {
    let (short, long): (&str, &[&str]) = match wrapper {
        "sudo" | "doas" => ("ughpCTUrtDR", &["--user", "--group", "--host", "--prompt", "--chdir", "--role", "--type", "--other-user", "--chroot", "--close-from", "--command-timeout"]),
        "env" => ("uCS", &["--unset", "--chdir", "--split-string"]),
        "nice" => ("n", &["--adjustment"]),
        "ionice" => ("cnpPu", &["--class", "--classdata", "--pid", "--pgid", "--uid"]),
        "timeout" => ("sk", &["--signal", "--kill-after"]),
        "stdbuf" => ("ioe", &["--input", "--output", "--error"]),
        _ => ("InPLdEsa", &["--max-args", "--max-procs", "--max-lines", "--delimiter", "--max-chars", "--arg-file", "--process-slot-var"]),
    };
    let mut i = 1;
    while let Some(w) = words.get(i) {
        if w == "--" { return i + 1; }
        // The last letter of `-nu` takes the next word as its value; `-oL` and `--user=x` carry it.
        let takes = if w.starts_with("--") { long.contains(&w.as_str()) }
            else { w.strip_prefix('-').is_some_and(|l| l.chars().all(|c| c.is_ascii_alphabetic()) && l.chars().next_back().is_some_and(|c| short.contains(c)) && !l.chars().rev().skip(1).any(|c| short.contains(c))) };
        if takes { i += 2; continue; }
        if !(w.starts_with('-') || w.contains('=') || w.trim_end_matches(['s', 'm', 'h']).parse::<f64>().is_ok() || w == "{}") { break; }
        i += 1;
    }
    i.min(words.len())
}

/// Whether a variable only holds numbers the command itself got from `$!` or that stand in it. `for p in $A $B` counts
/// when A and B do.
fn own_number(all: &[Simple], word: &str, depth: usize) -> bool {
    let name = word.trim_start_matches('$').trim_start_matches('{').trim_end_matches('}');
    if name.is_empty() || depth > 3 { return false; }
    let good = |v: &str| v == "$!" || (!v.is_empty() && v.chars().all(|c| c.is_ascii_digit())) || (v.starts_with('$') && v != "$()" && own_number(all, v, depth + 1));
    let mut set = false;
    for s in all {
        for w in &s.words {
            if let Some(v) = w.strip_prefix(name).and_then(|r| r.strip_prefix('=')) {
                if !v.split_whitespace().all(good) { return false; }
                set = true;
            }
        }
        if let Some(at) = s.words.iter().position(|w| w == "for").filter(|at| s.words.get(at + 1).is_some_and(|w| w == name)) {
            if !s.words.iter().skip(at + 3).all(|v| good(v)) { return false; }
            set = true;
        }
        if s.words.iter().any(|w| matches!(w.as_str(), "read" | "mapfile" | "readarray")) && s.words.iter().any(|w| w == name) { return false; }
    }
    set
}

/// The words of a command without what stands in front of the program, and whether `xargs` feeds it.
fn program(words: &[String]) -> (&[String], bool) {
    let (mut rest, mut fed) = (words, false);
    loop {
        let Some(first) = rest.first() else { return (rest, fed) };
        let name = first.rsplit('/').next().unwrap_or(first);
        let assignment = first.split_once('=').is_some_and(|(k, _)| !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
        let skip = match name {
            _ if assignment => 1,
            "do" | "then" | "else" | "{" | "!" | "if" | "while" | "until" | "exec" | "command" | "builtin" | "time" | "nohup" | "setsid" => 1,
            "sudo" | "doas" | "env" | "nice" | "ionice" | "timeout" | "stdbuf" | "xargs" => {
                fed |= name == "xargs";
                before_program(name, rest)
            }
            _ => return (rest, fed),
        };
        rest = &rest[skip.min(rest.len())..];
    }
}

fn is_signal(word: &str) -> bool {
    word.strip_prefix('-').is_some_and(|s| !s.is_empty() && (s.chars().all(|c| c.is_ascii_digit()) || (s.len() > 1 && s.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()))))
}

/// Without the signal: `-9`, `-KILL`, `-s KILL`, `--signal KILL`.
fn without_signal(args: &[String], short: bool) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if (short && a == "-s") || a == "--signal" { i += 2; continue; }
        if !(a.starts_with("--signal=") || matches!(a, "-e" | "--echo") || (is_signal(a) && (i == 0 || a.len() > 2 && a[1..].chars().all(|c| c.is_ascii_uppercase())))) {
            out.push(a.to_string());
        }
        i += 1;
    }
    out
}

fn aims(command: &str, depth: usize) -> Vec<Aim> {
    let all = split(command);
    let lists = |s: &Simple| program(&s.words).0.first().is_some_and(|w| matches!(w.rsplit('/').next().unwrap_or(w), "pgrep" | "pidof" | "ps" | "lsof" | "fuser" | "ss" | "netstat"));
    let mut out = Vec::new();
    for (i, s) in all.iter().enumerate() {
        let (words, fed) = program(&s.words);
        let Some(first) = words.first() else { continue };
        let args = &words[1..];
        let listed_before = || all[..i].iter().any(lists);
        match first.rsplit(['/', '\\']).next().unwrap_or(first).to_lowercase().trim_end_matches(".exe") {
            "pkill" => {
                let find = without_signal(args, false);
                if find.iter().any(|a| a == "-P" || a == "--parent" || a.starts_with("--parent=")) { continue; }
                if find.is_empty() { continue; }
                out.push(if find.iter().any(|a| a.contains('$')) { Aim::List } else { Aim::Name(find) });
            }
            "killall" => {
                let names: Vec<String> = without_signal(args, true).into_iter().filter(|a| !a.starts_with('-')).collect();
                if names.iter().any(|n| n.contains('$')) || fed { out.push(Aim::List); }
                else { out.extend(names.into_iter().map(|n| Aim::Name(vec!["-x".to_string(), n]))); }
            }
            "kill" => {
                let targets = without_signal(args, true);
                if targets.iter().any(|t| t == "-l" || t == "-L") { continue; }
                let nested = all.iter().any(|n| n.inside == Some(i) && lists(n));
                let from_name = targets.iter().any(|t| t.starts_with('$') && !matches!(t.as_str(), "$!" | "$$" | "$()") && !own_number(&all, t, 0));
                if fed && listed_before() || nested || from_name && listed_before() || targets.iter().any(|t| t == "-1") {
                    out.push(Aim::List);
                    continue;
                }
                let numbers: Vec<u32> = targets.iter().filter_map(|t| t.trim_start_matches('-').parse().ok()).filter(|n| *n > 1).collect();
                if !numbers.is_empty() { out.push(Aim::Numbers(numbers)); }
            }
            "fuser" if args.iter().any(|a| a == "--kill" || a.starts_with('-') && !a.starts_with("--") && a.contains('k')) => out.push(Aim::List),
            "taskkill" => {
                let after = |flag: &str| args.windows(2).filter(|w| w[0].trim_start_matches('/').eq_ignore_ascii_case(flag)).map(|w| w[1].clone()).collect::<Vec<_>>();
                if !after("im").is_empty() || !after("fi").is_empty() { out.push(Aim::List); }
                let numbers: Vec<u32> = after("pid").iter().filter_map(|n| n.parse().ok()).collect();
                if !numbers.is_empty() { out.push(Aim::Numbers(numbers)); }
            }
            "sh" | "bash" | "zsh" | "dash" | "fish" | "eval" if depth < 3 => {
                let inner = if first == "eval" { Some(args.join(" ")) } else { args.iter().position(|a| a.starts_with('-') && !a.starts_with("--") && a.contains('c')).and_then(|p| args.get(p + 1)).cloned() };
                out.extend(inner.map(|c| aims(&c, depth + 1)).unwrap_or_default());
            }
            _ => {}
        }
    }
    out
}

#[cfg(target_os = "linux")]
mod system {
    use std::fs;

    /// Whether `is_own` can answer here.
    pub const KNOWS: bool = true;

    /// The parent and the short name of a process.
    fn stat(pid: u32) -> Option<(u32, String)> {
        let s = fs::read_to_string(format!("/proc/{}/stat", pid)).ok()?;
        let (a, b) = (s.find('(')?, s.rfind(')')?);
        Some((s[b + 1..].split_whitespace().nth(1)?.parse().ok()?, s[a + 1..b].to_string()))
    }

    fn marked(pid: u32, mark: &[u8]) -> bool {
        fs::read(format!("/proc/{}/environ", pid)).map(|e| e.split(|b| *b == 0).any(|v| v == mark)).unwrap_or(false)
    }

    pub fn name(pid: u32) -> Option<String> {
        stat(pid).map(|s| s.1)
    }

    /// The mark stands at the process or at one above it: Chromium writes its title over the environment of its children.
    pub fn is_own(pid: u32, mark: &str) -> Option<bool> {
        let mut at = pid;
        for _ in 0..40 {
            if marked(at, mark.as_bytes()) { return Some(true); }
            match stat(at) {
                Some((up, _)) if up > 1 => at = up,
                _ => break,
            }
        }
        Some(false)
    }

    /// The programs with the mark whose parent has none: the ones to end.
    pub fn own(mark: &str) -> Vec<u32> {
        let mut out: Vec<u32> = fs::read_dir("/proc").map(|d| d.flatten().filter_map(|e| e.file_name().to_string_lossy().parse().ok())
            .filter(|p| marked(*p, mark.as_bytes()) && !stat(*p).is_some_and(|(up, _)| up > 1 && marked(up, mark.as_bytes()))).collect()).unwrap_or_default();
        out.sort_unstable();
        out
    }
}

#[cfg(not(target_os = "linux"))]
mod system {
    //! No cheap way to read a foreign environment: nobody can tell whose program it is, so the person decides.
    pub const KNOWS: bool = false;
    pub fn name(_: u32) -> Option<String> { None }
    pub fn is_own(_: u32, _: &str) -> Option<bool> { None }
    pub fn own(_: &str) -> Vec<u32> { Vec::new() }
}

/// The numbers `pgrep` finds. Penelope itself can be among them: it has no mark and counts as foreign. None when `pgrep` is missing or refuses the words.
fn found(words: &[String]) -> Option<Vec<u32>> {
    let out = std::process::Command::new("pgrep").args(words).env_remove(MARK).stdin(std::process::Stdio::null()).output().ok()?;
    if !matches!(out.status.code(), Some(0 | 1)) { return None; }
    Some(String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| l.split_whitespace().next()?.parse().ok()).collect())
}

fn listed(pids: &[u32]) -> String {
    let mut names: Vec<(String, Vec<u32>)> = Vec::new();
    for p in pids {
        let n = system::name(*p).unwrap_or_else(|| "?".to_string());
        match names.iter_mut().find(|(x, _)| *x == n) { Some((_, v)) => v.push(*p), None => names.push((n, vec![*p])) }
    }
    names.iter().take(6).map(|(n, v)| {
        let more = if v.len() > 6 { format!(" and {} more", v.len() - 6) } else { String::new() };
        format!("{} ({}{})", n, v.iter().take(6).map(u32::to_string).collect::<Vec<_>>().join(" "), more)
    }).collect::<Vec<_>>().join(", ")
}

/// What stands against a command that ends programs: a refusal, or a question to the person with its reason.
#[derive(Debug, PartialEq)]
pub enum Verdict {
    Free,
    Refuse(String),
    Ask(String),
}

pub fn verdict(ctx: &Ctx, command: &str) -> Verdict {
    if !["kill", "fuser"].iter().any(|w| command.contains(w)) {
        return Verdict::Free;
    }
    let mark = format!("{}={}", MARK, owner(ctx));
    let mut ask = Verdict::Free;
    for aim in aims(&crate::tools::strip_heredoc_bodies(command), 0) {
        let foreign: Option<Vec<u32>> = match &aim {
            Aim::Name(words) => found(words).and_then(|p| p.into_iter().filter_map(|p| match system::is_own(p, &mark) { Some(true) => None, Some(false) => Some(Some(p)), None => Some(None) }).collect()),
            Aim::Numbers(p) => Some(p.iter().copied().filter(|p| system::name(*p).is_some() && system::is_own(*p, &mark) == Some(false)).collect()),
            Aim::List => None,
        };
        match (&aim, foreign) {
            (_, Some(f)) if f.is_empty() => {}
            (Aim::Numbers(_), Some(f)) => ask = Verdict::Ask(format!("Ends programs that this chat did not start: {}.", listed(&f))),
            _ if !system::KNOWS => ask = Verdict::Ask("Ends programs by a name or a list, maybe also ones that this chat did not start.".to_string()),
            (_, f) => {
                let own = system::own(&mark);
                let whose = f.map(|f| format!("It would end programs that this chat did not start: {}.", listed(&f)))
                    .unwrap_or_else(|| "It ends programs by a name or a list, also ones that this chat did not start.".to_string());
                let mine = if own.is_empty() { "No program of this chat runs any more; leave the others alone.".to_string() }
                    else { format!("Programs of this chat: {}. End them with kill and their numbers.", listed(&own)) };
                return Verdict::Refuse(format!("NOT run. {} {}", whose, mine));
            }
        }
    }
    ask
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn name(words: &[&str]) -> Aim { Aim::Name(words.iter().map(|w| w.to_string()).collect()) }

    #[test]
    fn a_kill_is_told_apart_from_the_word_in_a_text() {
        for (command, want) in [
            ("pkill -f \"playwright_chromiumdev_profile\" 2>/dev/null; sleep 3", vec![name(&["-f", "playwright_chromiumdev_profile"])]),
            ("ps -eo pid,comm | awk '$2 ~ /chrom/ {print $1}' | xargs -r kill -9; sleep 4", vec![Aim::List]),
            ("kill -9 $(pgrep -f vite)", vec![Aim::List]),
            ("kill `pidof node`", vec![Aim::List]),
            ("lsof -ti:3000 | xargs kill -9", vec![Aim::List]),
            ("for p in $(pgrep node); do kill $p; done", vec![Aim::List]),
            ("sudo killall -9 firefox node", vec![name(&["-x", "firefox"]), name(&["-x", "node"])]),
            ("bash -c 'pkill node'", vec![name(&["node"])]),
            ("fuser -k 3000/tcp", vec![Aim::List]),
            ("kill -9 -1", vec![Aim::List]),
            ("taskkill /IM chrome.exe /F", vec![Aim::List]),
            ("timeout 5 kill -TERM 4711 4712", vec![Aim::Numbers(vec![4711, 4712])]),
            ("killall node > /dev/null 2>&1", vec![name(&["-x", "node"])]),
            ("kill -- -4711", vec![Aim::Numbers(vec![4711])]),
            ("npm run dev & PID=$!; sleep 3; kill $PID; ps aux | grep vite", vec![]),
            ("kill $(cat server.pid)", vec![]),
            ("sleep 60 & P=$!; lsof -i :3000; kill $P", vec![]),
            ("a & A=$!; b & B=$!; ps aux | head; for p in $A ${B}; do kill \"$p\"; done", vec![]),
            ("P=$(pgrep node); kill $P", vec![Aim::List]),
            ("P=$!; P=$(lsof -ti:3000); kill $P", vec![Aim::List]),
            ("pgrep node | while read p; do kill $p; done", vec![Aim::List]),
            ("lsof -ti:3000 | xargs -r -I PID kill -9 PID", vec![Aim::List]),
            ("sudo -nu rene pkill chrome", vec![name(&["chrome"])]),
            ("timeout -s KILL 9 pkill node; env -u A stdbuf -oL pkill vite", vec![name(&["node"]), name(&["vite"])]),
            ("pkill -P $$", vec![]),
            ("grep -rn 'pkill node' src; echo \"kill 12\"; git log --grep kill", vec![]),
            ("echo done # pkill node", vec![]),
            ("kill -l", vec![]),
        ] {
            assert_eq!(aims(command, 0), want, "{}", command);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_chat_ends_its_own_programs_and_no_others() {
        let word = format!("7{:05}", std::process::id() % 100_000);          // a sleep nobody else has
        // Session names of this run alone: programs an older run left behind carry another mark.
        let ctx = |s: &str| Ctx { root: std::path::PathBuf::from("/x/.penelope"), cfg: json!({"_session": format!("{}-{}", s, std::process::id())}) };
        /// Ends its program also when an assert fails: a sleep left behind holds the output of the test run open.
        struct Sleeper(std::process::Child);
        impl Drop for Sleeper {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let start = |s: &str| {
            let mut c = std::process::Command::new("sleep");
            c.arg(&word).env(MARK, owner(&ctx(s))).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
            Sleeper(c.spawn().unwrap())
        };
        let (mut a, mut b) = (start("chat-a"), start("chat-b"));
        std::thread::sleep(std::time::Duration::from_millis(150));
        let by_name = format!("pkill -f 'sleep {}' 2>/dev/null", word);
        match verdict(&ctx("chat-a"), &by_name) {
            Verdict::Refuse(t) => assert!(t.contains(&format!("did not start: sleep ({})", b.0.id())) && t.contains(&format!("Programs of this chat: sleep ({})", a.0.id())), "{}", t),
            v => panic!("{:?}", v),
        }
        assert_eq!(verdict(&ctx("chat-a"), &format!("kill {}", a.0.id())), Verdict::Free);
        assert!(matches!(verdict(&ctx("chat-a"), &format!("kill {}", b.0.id())), Verdict::Ask(_)));
        b.0.kill().unwrap();
        b.0.wait().unwrap();
        assert_eq!(verdict(&ctx("chat-a"), &by_name), Verdict::Free, "only the own one is left");
        a.0.kill().unwrap();
        a.0.wait().unwrap();
        assert_eq!(verdict(&ctx("chat-a"), &by_name), Verdict::Free, "nothing matches");
        let this = system::name(std::process::id()).unwrap();
        assert!(matches!(verdict(&ctx("chat-a"), &format!("pkill -x {}", this)), Verdict::Refuse(_)), "Penelope does not end itself");
    }
}
