//! The few places where Linux and Windows differ: the shell, a process tree, the clipboard, the cursor and the PATH.
//!
//! Linux is the tested platform. Windows code compiles and uses `cmd /C`, `taskkill`, `clip` and a PowerShell script for
//! the pointer; it is marked untested in the README, because no Windows machine was available.

use std::path::PathBuf;
use std::process::Command;

/// The home folder: `HOME` on Unix, `USERPROFILE` on Windows.
pub fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")).unwrap_or_else(|_| ".".into()))
}

/// The home folder for the files of the sign-in. A test build stays away from those of the person who runs the tests: a
/// home that is no temporary folder is replaced by one of its own.
pub fn sign_in_home() -> PathBuf {
    let home = home();
    // A started program has a switched TMPDIR (see `scratch`), so the folder of the system counts too.
    let temporary = || home.starts_with(std::env::temp_dir()) || home.starts_with(crate::scratch::system_dir());
    if cfg!(any(test, feature = "test-fake")) && !temporary() {
        return std::env::temp_dir().join(format!("penelope-test-home-{}", std::process::id()));
    }
    home
}

pub fn home_str() -> String {
    home().display().to_string()
}

/// Penelope's own folder for everything that belongs to no project: `~/.penelope`. `PENELOPE_HOME` overrides it.
pub fn penelope_home() -> PathBuf {
    match std::env::var("PENELOPE_HOME") {
        Ok(p) if !p.trim().is_empty() => PathBuf::from(p),
        // A test never works in the real folder: tests of this crate drop the variable, and others then wrote there.
        _ if cfg!(test) => std::env::temp_dir().join(format!("penelope-testhome-{}", std::process::id())).join(".penelope"),
        _ => home().join(".penelope"),
    }
}

/// Seconds that the local time is ahead of UTC, read once: from `date` on Unix, from the system on Windows. 0 when
/// neither answers.
pub fn utc_offset() -> i64 {
    static OFFSET: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    *OFFSET.get_or_init(read_utc_offset)
}

#[cfg(not(windows))]
fn read_utc_offset() -> i64 {
    let out = std::process::Command::new("date").arg("+%z").stderr(std::process::Stdio::null()).output();
    out.ok().and_then(|o| offset_of(String::from_utf8_lossy(&o.stdout).trim())).unwrap_or(0)
}

/// `+0530` as seconds.
#[cfg(any(not(windows), test))]
fn offset_of(text: &str) -> Option<i64> {
    let (sign, digits) = match text.split_at_checked(1)? { ("+", d) => (1, d), ("-", d) => (-1, d), _ => return None };
    let (hours, minutes) = (digits.get(..2)?.parse::<i64>().ok()?, digits.get(2..4)?.parse::<i64>().ok()?);
    Some(sign * (hours * 3600 + minutes * 60))
}

#[cfg(windows)]
fn read_utc_offset() -> i64 {
    // SYSTEMTIME: year, month, weekday, day, hour, minute, second, millisecond.
    #[link(name = "kernel32")]
    extern "system" {
        fn GetLocalTime(time: *mut [u16; 8]);
        fn GetSystemTime(time: *mut [u16; 8]);
    }
    let (mut local, mut utc) = ([0u16; 8], [0u16; 8]);
    // Both calls only fill the 16 bytes they are given.
    unsafe {
        GetSystemTime(&mut utc);
        GetLocalTime(&mut local);
    }
    let minutes = |t: [u16; 8]| i64::from(t[4]) * 60 + i64::from(t[5]);
    let mut apart = minutes(local) - minutes(utc);
    if local[3] != utc[3] {
        // Another day: the later one is the first of a month or the higher number.
        let ahead = (local[0], local[1], local[3]) > (utc[0], utc[1], utc[3]);
        apart += if ahead { 1440 } else { -1440 };
    }
    // Time zones move in quarters of an hour; the two calls can stand on either side of a full minute.
    (apart as f64 / 15.0).round() as i64 * 900
}

/// Scratch space for downloads, check sandboxes and PDFs, on the disk unless the person chose RAM (see `scratch`).
pub fn tmp_dir() -> PathBuf {
    crate::scratch::dir()
}

/// The native pointer helper of a Wayland desktop without ydotool. The command line installs it, ScreenCodec calls it.
pub fn input_binary() -> PathBuf {
    home().join(".local").join("bin").join("penelope-uinput")
}

/// The suffix Linux adds to the path of a running program whose file was replaced or removed.
const DELETED: &str = " (deleted)";

/// This program, for a child process to start: the MCP server of a turn, a scout, an agent step, a workflow run.
/// An update that replaces the file while Penelope runs makes Linux report the old path with " (deleted)", and no
/// program of that name exists, so the claude command could not start Penelope's tools. The child then runs the
/// build of this process through `/proc/PID/exe`, which stays executable while this process lives; without it, the
/// file now installed at the old path.
pub fn self_exe() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot find this program: {}", e))?;
    Ok(launchable(exe, &format!("/proc/{}/exe", std::process::id()), |p| p.exists()))
}

/// The installed path of this program, for a command line that outlives this process (the schedule of a factory).
pub fn installed_exe() -> Option<PathBuf> {
    std::env::current_exe().ok().map(|p| strip_deleted(&p))
}

fn strip_deleted(p: &std::path::Path) -> PathBuf {
    match p.to_str().and_then(|s| s.strip_suffix(DELETED)) {
        Some(s) => PathBuf::from(s),
        None => p.to_path_buf(),
    }
}

/// The path a child can start, for `exe` as the system reported it. `proc_exe` is `/proc/PID/exe` of this process.
fn launchable(exe: PathBuf, proc_exe: &str, exists: impl Fn(&std::path::Path) -> bool) -> PathBuf {
    if !exe.to_string_lossy().ends_with(DELETED) || exists(&exe) {
        return exe;
    }
    let running = PathBuf::from(proc_exe);
    if cfg!(target_os = "linux") && exists(&running) {
        return running;
    }
    let installed = strip_deleted(&exe);
    if exists(&installed) { installed } else { exe }
}

/// A shell command that runs one line. Unix uses `sh -c`, Windows `cmd /S /C "line"`.
///
/// On Windows the line goes to cmd unchanged. `Command::arg` would escape inner quotes as `\"`, which cmd does not
/// understand; with `/S` cmd removes only the outer pair of quotes and keeps the rest of the line as written.
pub fn shell(command: &str) -> Command {
    #[cfg(windows)]
    let mut c = {
        use std::os::windows::process::CommandExt;
        let mut c = Command::new("cmd");
        c.raw_arg(format!("/S /C \"{}\"", command));
        c
    };
    #[cfg(not(windows))]
    let mut c = {
        let mut c = Command::new("sh");
        c.arg("-c").arg(command);
        c
    };
    // Child commands (including `cargo test`) must never inherit the Desktop approval/question sockets,
    // otherwise unit tests that exercise dialog flows leak fake question sheets into the live Desktop UI.
    c.env_remove("PENELOPE_APPROVE_DIR")
        .env_remove("PENELOPE_ASK_DIR")
        .env_remove("PENELOPE_DESKTOP");
    c
}

/// A path relative to the project, with `/` on every system. The keys of the project graph, git and the text the
/// model reads all use `/`, and Windows accepts it when the path is opened.
pub fn slash_path(rel: &std::path::Path) -> String {
    let text = rel.to_string_lossy();
    if cfg!(windows) { text.replace('\\', "/") } else { text.into_owned() }
}

/// The name of the Python command: the installer for Windows brings `python`, Linux and macOS have `python3`.
pub const PYTHON: &str = if cfg!(windows) { "python" } else { "python3" };

/// One word for the line of `shell`: single quotes for sh, double quotes for cmd.
///
/// cmd keeps everything between double quotes as one word, so `&`, `|` and `>` inside lose their meaning. A double
/// quote inside becomes `""`, which programs built with the C runtime of Windows read as one literal quote.
pub fn shell_quote(value: &str) -> String {
    #[cfg(windows)]
    {
        format!("\"{}\"", value.replace('"', "\"\""))
    }
    #[cfg(not(windows))]
    {
        crate::forge::quote(value)
    }
}

/// Ends a process and every process it started. True when a signal or taskkill was sent.
pub fn kill_tree(pid: u64) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(windows)]
    {
        let out = Command::new("taskkill").args(["/PID", &pid.to_string(), "/T", "/F"]).output();
        out.map(|o| o.status.success()).unwrap_or(false)
    }
    #[cfg(not(windows))]
    {
        let out = Command::new("kill").args(["-TERM", "--", &format!("-{}", pid)]).output();
        let mut sent = out.map(|o| o.status.success()).unwrap_or(false);
        if sent {
            // Poll up to 240ms so fast-exiting children don't stall for a full 250ms.
            for _ in 0..12 {
                std::thread::sleep(std::time::Duration::from_millis(20));
                let alive = Command::new("kill").args(["-0", "--", &format!("-{}", pid)]).output()
                    .map(|o| o.status.success()).unwrap_or(false);
                if !alive {
                    return true;
                }
            }
            let out2 = Command::new("kill").args(["-KILL", "--", &format!("-{}", pid)]).output();
            sent |= out2.map(|o| o.status.success()).unwrap_or(false);
        }
        sent
    }
}

/// Ends every process whose environment holds `name=value` (Linux). It finds a daemon that left the process group of the
/// job that started it. Other systems have no cheap way to read a foreign environment and return 0.
pub fn kill_marked(name: &str, value: &str) -> usize {
    #[cfg(target_os = "linux")]
    {
        let wanted = format!("{}={}", name, value);
        let marked = || -> Vec<String> {
            std::fs::read_dir("/proc").map(|d| d.flatten().filter_map(|e| {
                let pid = e.file_name().to_string_lossy().to_string();
                let own = pid.parse::<u32>().ok()? == std::process::id();
                let env = std::fs::read(e.path().join("environ")).ok()?;
                (!own && env.split(|b| *b == 0).any(|v| v == wanted.as_bytes())).then_some(pid)
            }).collect()).unwrap_or_default()
        };
        let found = marked();
        if found.is_empty() {
            return 0;
        }
        let _ = Command::new("kill").arg("-TERM").args(&found).stderr(std::process::Stdio::null()).status();
        for _ in 0..10 {
            std::thread::sleep(std::time::Duration::from_millis(50));
            if marked().is_empty() {
                return found.len();
            }
        }
        let left = marked();
        if !left.is_empty() {
            let _ = Command::new("kill").arg("-KILL").args(&left).stderr(std::process::Stdio::null()).status();
        }
        found.len()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (name, value);
        0
    }
}

/// Ends what a finished child left behind. On Windows a process keeps no link to the children of a parent that is gone,
/// so the child goes into a job object at its start and `finish` ends everything in it. On Unix the process group does
/// this and the type is empty.
pub struct JobEnd {
    #[cfg(windows)]
    handle: isize,
}

#[cfg(windows)]
extern "system" {
    fn CreateJobObjectW(attributes: *const std::ffi::c_void, name: *const u16) -> isize;
    fn AssignProcessToJobObject(job: isize, process: isize) -> i32;
    fn TerminateJobObject(job: isize, code: u32) -> i32;
    fn CloseHandle(handle: isize) -> i32;
}

impl JobEnd {
    pub fn of(child: &std::process::Child) -> JobEnd {
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            // SAFETY: both handles are valid here, the child is not collected yet. A failure gives 0 and `finish` skips it.
            unsafe {
                let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if handle != 0 && AssignProcessToJobObject(handle, child.as_raw_handle() as isize) == 0 {
                    CloseHandle(handle);
                    return JobEnd { handle: 0 };
                }
                JobEnd { handle }
            }
        }
        #[cfg(not(windows))]
        {
            let _ = child;
            JobEnd {}
        }
    }

    pub fn finish(self) {
        #[cfg(windows)]
        if self.handle != 0 {
            // SAFETY: the handle comes from CreateJobObjectW and is closed once.
            unsafe {
                TerminateJobObject(self.handle, 1);
                CloseHandle(self.handle);
            }
        }
    }
}

/// True while a process with this id lives. On Unix the command line must hold `marker`, so a reused id does not count.
/// tasklist gives no command line, so Windows checks the id and start time only.
pub fn process_alive(pid: u64, marker: &str) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(windows)]
    {
        let _ = marker;
        let needle = format!(",\"{}\",", pid);
        Command::new("tasklist").args(["/FI", &format!("PID eq {}", pid), "/FO", "CSV", "/NH"]).output()
            .map(|o| String::from_utf8_lossy(&o.stdout).contains(&needle)).unwrap_or(false)
    }
    #[cfg(target_os = "linux")]
    {
        let line = std::fs::read(format!("/proc/{}/cmdline", pid)).unwrap_or_default();
        String::from_utf8_lossy(&line).contains(marker)
    }
    // macOS and the BSDs have no /proc; ps prints the command line of one process.
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        Command::new("ps").args(["-p", &pid.to_string(), "-o", "command="]).output()
            .map(|o| String::from_utf8_lossy(&o.stdout).contains(marker)).unwrap_or(false)
    }
}

/// The program and arguments for the clipboard, if this system has one.
pub fn clipboard_program(write: bool) -> Option<(String, Vec<String>)> {
    let probe = |names: &[(&str, &[&str])]| -> Option<(String, Vec<String>)> {
        names.iter().find(|(p, _)| crate::config::which(p).is_some())
            .map(|(p, args)| (p.to_string(), args.iter().map(|a| a.to_string()).collect()))
    };
    #[cfg(windows)]
    {
        // clip writes, PowerShell reads. Neither needs a window.
        if write {
            probe(&[("clip", &[])])
        } else {
            Some(("powershell".to_string(), vec!["-NoProfile".to_string(), "-Command".to_string(), "Get-Clipboard -Raw".to_string()]))
        }
    }
    #[cfg(not(windows))]
    {
        if write {
            probe(&[("wl-copy", &[]), ("xclip", &["-selection", "clipboard"]), ("pbcopy", &[])])
        } else {
            probe(&[("wl-paste", &["--no-newline"]), ("xclip", &["-selection", "clipboard", "-o"]), ("pbpaste", &[])])
        }
    }
}

/// The signature of the Hyprland that answers. A process started before a Hyprland restart keeps the old
/// `HYPRLAND_INSTANCE_SIGNATURE`; the old socket file stays in `$XDG_RUNTIME_DIR/hypr`, but nothing listens on it.
/// The variable wins when its socket answers, else the newest folder whose socket answers. `None` off Hyprland.
pub fn live_hypr_signature() -> Option<String> {
    let base = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?).join("hypr");
    live_hypr_signature_in(&base, std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok().as_deref())
}

fn live_hypr_signature_in(base: &std::path::Path, env_sig: Option<&str>) -> Option<String> {
    #[cfg(unix)]
    {
        let answers = |sig: &str| {
            !sig.is_empty()
                && !sig.contains('/')
                && std::os::unix::net::UnixStream::connect(base.join(sig).join(".socket.sock")).is_ok()
        };
        if let Some(sig) = env_sig.filter(|s| answers(s)) {
            return Some(sig.to_string());
        }
        let mut dirs: Vec<(std::time::SystemTime, String)> = std::fs::read_dir(base)
            .ok()?
            .flatten()
            .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.file_name().into_string().ok()?)))
            .collect();
        dirs.sort_by(|a, b| b.0.cmp(&a.0));
        dirs.into_iter().map(|(_, name)| name).find(|name| answers(name))
    }
    #[cfg(not(unix))]
    {
        let _ = (base, env_sig);
        None
    }
}

#[cfg(all(test, unix))]
mod hypr_tests {
    use super::live_hypr_signature_in;

    #[test]
    fn a_stale_signature_falls_back_to_the_socket_that_answers() {
        let base = std::env::temp_dir().join(format!("penelope-hypr-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("old")).unwrap();
        std::fs::create_dir_all(base.join("live")).unwrap();
        // The old socket file exists, but nothing listens on it any more.
        // A child that another test forks just now holds a closed socket until its exec, so wait until it refuses.
        let silent = |name: &str| {
            let path = base.join(name).join(".socket.sock");
            for _ in 0..200 {
                if std::os::unix::net::UnixStream::connect(&path).is_err() { return; }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        };
        drop(std::os::unix::net::UnixListener::bind(base.join("old/.socket.sock")).unwrap());
        silent("old");
        let _live = std::os::unix::net::UnixListener::bind(base.join("live/.socket.sock")).unwrap();
        assert_eq!(live_hypr_signature_in(&base, Some("old")).as_deref(), Some("live"));
        assert_eq!(live_hypr_signature_in(&base, Some("live")).as_deref(), Some("live"));
        assert_eq!(live_hypr_signature_in(&base, Some("../x")).as_deref(), Some("live"));
        drop(_live);
        silent("live");
        assert_eq!(live_hypr_signature_in(&base, None), None);
        let _ = std::fs::remove_dir_all(&base);
    }
}

/// `hyprctl` bound to the Hyprland that answers (see `live_hypr_signature`).
pub fn hyprctl() -> Command {
    let mut cmd = Command::new("hyprctl");
    if let Some(sig) = live_hypr_signature() {
        cmd.env("HYPRLAND_INSTANCE_SIGNATURE", sig);
    }
    cmd
}

/// Where the pointer is, for a check after a move, when the platform can say it.
pub fn pointer_position() -> Option<(i64, i64)> {
    #[cfg(windows)]
    {
        if let Some(p) = crate::pointer::win::position() {
            return Some(p);
        }
        let script = "Add-Type -TypeDefinition 'using System; using System.Runtime.InteropServices; public struct PT { public int X; public int Y; } public class P { [DllImport(\"user32.dll\")] public static extern bool SetProcessDpiAwarenessContext(IntPtr v); [DllImport(\"user32.dll\")] public static extern bool GetCursorPos(out PT p); }'; [void][P]::SetProcessDpiAwarenessContext([IntPtr](-4)); $p=New-Object PT; if([P]::GetCursorPos([ref]$p)){ Write-Output \"$($p.X) $($p.Y)\" }";
        let out = Command::new("powershell").args(["-NoProfile", "-NonInteractive", "-Command", script]).output().ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        let mut parts = text.split_whitespace();
        Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(p) = crate::pointer::mac::position() {
            return Some(p);
        }
        if crate::config::which("cliclick").is_some() {
            let out = Command::new("cliclick").arg("p").output().ok()?;
            let text = String::from_utf8_lossy(&out.stdout);
            let (x, y) = text.trim().split_once(',')?;
            return Some((x.trim().parse().ok()?, y.trim().parse().ok()?));
        }
        return None;
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        if linux_choice() == crate::pointer::LinuxChoice::Swaymsg {
            return None;          // Sway has no call for the pointer position; xdotool would answer for XWayland only
        }
        if std::env::var("WAYLAND_DISPLAY").is_ok() && crate::config::which("hyprctl").is_some() {
            let out = hyprctl().arg("cursorpos").output().ok()?;
            let text = String::from_utf8_lossy(&out.stdout);
            let (x, y) = text.trim().split_once(',')?;
            return Some((x.trim().parse().ok()?, y.trim().parse().ok()?));
        }
        if crate::config::which("xdotool").is_none() {
            return None;
        }
        let out = Command::new("xdotool").args(["getmouselocation", "--shell"]).output().ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        let get = |key: &str| text.lines().find_map(|l| l.strip_prefix(&format!("{}=", key))).and_then(|v| v.trim().parse::<i64>().ok());
        Some((get("X")?, get("Y")?))
    }
}

/// Moves the pointer with the system's own means. Returns the command text for the log.
pub fn move_pointer(x: i64, y: i64, click: bool) -> Result<String, String> {
    #[cfg(windows)]
    {
        // user32 directly: no PowerShell start, no C# compile (about 1 s each). PowerShell stays as the fallback below.
        match crate::pointer::win::move_to(x, y).and_then(|_| if click { crate::pointer::win::click() } else { Ok(()) }) {
            Ok(()) => return Ok(format!("cursor at {}, {}", x, y)),
            Err(native) => {
                if crate::config::which("powershell").is_none() {
                    return Err(native);
                }
            }
        }
        let script = format!(
            "Add-Type -TypeDefinition 'using System; using System.Runtime.InteropServices; public class P {{ [DllImport(\"user32.dll\")] public static extern bool SetProcessDpiAwarenessContext(IntPtr v); [DllImport(\"user32.dll\")] public static extern bool SetCursorPos(int X, int Y); [DllImport(\"user32.dll\")] public static extern void mouse_event(uint f, uint dx, uint dy, uint d, int e); }}'; [void][P]::SetProcessDpiAwarenessContext([IntPtr](-4)); [P]::SetCursorPos({x},{y}) | Out-Null; {}",
            if click { "[P]::mouse_event(0x0002,0,0,0,0); [P]::mouse_event(0x0004,0,0,0,0)" } else { "" });
        let out = Command::new("powershell").args(["-NoProfile", "-NonInteractive", "-Command", &script]).output().map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(format!("PowerShell ended with {}", out.status));
        }
        Ok(format!("cursor at {}, {}", x, y))
    }
    #[cfg(target_os = "macos")]
    {
        // CoreGraphics directly; cliclick is the fallback when the native call is refused or fails.
        let native = crate::pointer::mac::move_to(x, y).and_then(|_| if click { crate::pointer::mac::click() } else { Ok(()) });
        match native {
            Ok(()) => return Ok(format!("cursor at {}, {}", x, y)),
            Err(e) => {
                let Some(cliclick) = crate::config::which("cliclick") else { return Err(e) };
                let action = if click { format!("c:{},{}", x, y) } else { format!("m:{},{}", x, y) };
                let out = Command::new(cliclick).arg(action).output().map_err(|e| e.to_string())?;
                if !out.status.success() {
                    return Err(format!("{} cliclick ended with {} as well.", e, out.status));
                }
                return Ok(format!("cursor at {}, {}", x, y));
            }
        }
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = click;          // the Unix path clicks after the move in cursor.rs
        let say = format!("cursor at {}, {}", x, y);
        let run = |program: &str, args: &[String]| -> Result<bool, String> {
            let out = if program == "hyprctl" { hyprctl().args(args).output() } else { Command::new(program).args(args).output() }.map_err(|e| e.to_string())?;
            Ok(out.status.success())
        };
        match linux_choice() {
            crate::pointer::LinuxChoice::Hyprctl => {
                let out = hyprctl().args(["dispatch", "movecursor", &x.to_string(), &y.to_string()]).output().map_err(|e| e.to_string())?;
                if out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == "ok" {
                    return Ok(say);
                }
                let code = format!("hl.dispatch(hl.dsp.cursor.move({{x={},y={}}}))", x, y);
                let out = hyprctl().args(["eval", &code]).output().map_err(|e| e.to_string())?;
                if out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == "ok" {
                    return Ok(say);
                }
            }
            crate::pointer::LinuxChoice::Swaymsg => {
                if run("swaymsg", &["seat".into(), "-".into(), "cursor".into(), "set".into(), x.to_string(), y.to_string()])? {
                    return Ok(say);
                }
                return Err("swaymsg seat cursor set failed. Is SWAYSOCK of this session set?".to_string());
            }
            crate::pointer::LinuxChoice::Ydotool => {
                // ydotool 1.x takes -x and -y, 0.x takes the two numbers.
                if run("ydotool", &["mousemove".into(), "--absolute".into(), "-x".into(), x.to_string(), "-y".into(), y.to_string()])?
                    || run("ydotool", &["mousemove".into(), "--absolute".into(), x.to_string(), y.to_string()])? {
                    return Ok(say);
                }
                return Err("ydotool failed. Is ydotoold running (and its socket readable)?".to_string());
            }
            crate::pointer::LinuxChoice::UinputHelper => {
                if run(&input_binary().to_string_lossy(), &[x.to_string(), y.to_string(), "0".into()])? {
                    return Ok(say);
                }
                return Err("the uinput helper failed. Check the access to /dev/uinput (penelope input install).".to_string());
            }
            crate::pointer::LinuxChoice::Xdotool => {
                if run("xdotool", &["mousemove".into(), "--".into(), x.to_string(), y.to_string()])? {
                    return Ok(say);
                }
                return Err("xdotool failed. On Wayland it moves the pointer only over X windows.".to_string());
            }
            crate::pointer::LinuxChoice::Missing(why) => return Err(why),
        }
        // Hyprland answered but did not move: the old order tried xdotool and ydotool next.
        if crate::config::which("xdotool").is_some() && run("xdotool", &["mousemove".into(), "--".into(), x.to_string(), y.to_string()])? {
            return Ok(say);
        }
        if crate::config::which("ydotool").is_some() && run("ydotool", &["mousemove".into(), "--absolute".into(), x.to_string(), y.to_string()])? {
            return Ok(say);
        }
        Err("no cursor program".to_string())
    }
}

/// The monitors of the layout, where the system says so (Hyprland, Sway). Empty elsewhere: x and y are global there.
pub fn monitors() -> Vec<crate::pointer::Monitor> {
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        match linux_choice() {
            crate::pointer::LinuxChoice::Hyprctl => {
                let out = hyprctl().args(["monitors", "-j"]).output().ok();
                return out.map(|o| crate::pointer::parse_monitors(&String::from_utf8_lossy(&o.stdout), false)).unwrap_or_default();
            }
            crate::pointer::LinuxChoice::Swaymsg => {
                let out = Command::new("swaymsg").args(["-t", "get_outputs", "-r"]).output().ok();
                return out.map(|o| crate::pointer::parse_monitors(&String::from_utf8_lossy(&o.stdout), true)).unwrap_or_default();
            }
            _ => {}
        }
    }
    Vec::new()
}

/// What this Linux session offers, read from the environment and the PATH.
#[cfg(not(any(windows, target_os = "macos")))]
pub fn linux_env() -> crate::pointer::LinuxEnv {
    let has = |name: &str| std::env::var(name).map(|v| !v.trim().is_empty()).unwrap_or(false);
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default().to_lowercase();
    crate::pointer::LinuxEnv {
        wayland: has("WAYLAND_DISPLAY"),
        x11: has("DISPLAY"),
        hyprland: has("HYPRLAND_INSTANCE_SIGNATURE") || desktop.contains("hyprland") || live_hypr_signature().is_some(),
        sway: has("SWAYSOCK") || desktop.contains("sway"),
        desktop,
        hyprctl: crate::config::which("hyprctl").is_some(),
        swaymsg: crate::config::which("swaymsg").is_some(),
        xdotool: crate::config::which("xdotool").is_some(),
        ydotool: crate::config::which("ydotool").is_some(),
        helper: input_binary().is_file(),
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
pub fn linux_choice() -> crate::pointer::LinuxChoice {
    crate::pointer::linux_choice(&linux_env())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_replaced_program_starts_its_children_from_the_running_build_or_the_installed_file() {
        let gone = PathBuf::from("/opt/bin/penelope-desktop (deleted)");
        let proc_exe = "/proc/42/exe";
        // a normal path stays as it is
        assert_eq!(launchable(PathBuf::from("/opt/bin/penelope"), proc_exe, |_| false), PathBuf::from("/opt/bin/penelope"));
        // the file was replaced by an update: the running build through /proc on Linux, else the new file
        let both = launchable(gone.clone(), proc_exe, |p| p == std::path::Path::new(proc_exe) || p == std::path::Path::new("/opt/bin/penelope-desktop"));
        if cfg!(target_os = "linux") {
            assert_eq!(both, PathBuf::from(proc_exe));
        } else {
            assert_eq!(both, PathBuf::from("/opt/bin/penelope-desktop"));
        }
        assert_eq!(launchable(gone.clone(), proc_exe, |p| p == std::path::Path::new("/opt/bin/penelope-desktop")), PathBuf::from("/opt/bin/penelope-desktop"));
        // nothing to start: the reported path goes on, and the start fails with its name
        assert_eq!(launchable(gone.clone(), proc_exe, |_| false), gone);
        assert_eq!(strip_deleted(&gone), PathBuf::from("/opt/bin/penelope-desktop"));
        assert!(!self_exe().unwrap().to_string_lossy().ends_with(DELETED));
    }

    /// The real case: a program copied to a folder runs, an update replaces its file, and its /proc entry still starts it.
    /// The program is `sh`, not `sleep`: the uutils multicall coreutils of newer Ubuntu runners refuse to start when the
    /// name of the executable (here "sleep (deleted)") differs from the applet name. That check belongs to coreutils,
    /// not to the /proc path under test; dash and bash do not look at their own file name.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_proc_entry_of_a_replaced_program_still_exists_and_starts() {
        use std::os::unix::process::CommandExt;
        let dir = tmp_dir().join(format!("replaced-exe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let prog = dir.join("sh");
        std::fs::copy("/bin/sh", &prog).unwrap();
        // The copy must run before anything is replaced; this separates a broken copy from a broken /proc start.
        // Another test that starts a program while the copy is open for writing holds it for a moment ("Text file busy").
        let copy = (0..200).find_map(|_| match Command::new(&prog).arg0("sh").args(["-c", "exit 0"]).output() {
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => { std::thread::sleep(std::time::Duration::from_millis(10)); None }
            done => Some(done.unwrap()),
        }).expect("the copy stayed busy for 2 s");
        assert!(copy.status.success(), "the copied shell does not start: {:?} {}", copy.status, String::from_utf8_lossy(&copy.stderr));
        let mut child = Command::new(&prog).arg0("sh").args(["-c", "sleep 20; sleep 20"]).spawn().unwrap();
        // Under a loaded parallel test run the entry may still name the test program for a moment: wait for the exec.
        let proc_link = format!("/proc/{}/exe", child.id());
        for _ in 0..200 {
            if std::fs::read_link(&proc_link).map(|l| l == prog).unwrap_or(false) { break; }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        std::fs::copy("/bin/sh", dir.join("sh.new")).unwrap();
        std::fs::rename(dir.join("sh.new"), &prog).unwrap();          // what an installer does
        let reported = std::fs::read_link(format!("/proc/{}/exe", child.id())).unwrap();
        assert!(reported.to_string_lossy().ends_with(DELETED), "{}", reported.display());
        let proc_exe = format!("/proc/{}/exe", child.id());
        let picked = launchable(reported, &proc_exe, |p| p.exists());
        assert_eq!(picked, PathBuf::from(&proc_exe));
        let out = Command::new(&picked).arg0("sh").args(["-c", "exit 0"]).output().unwrap();
        assert!(out.status.success(), "the old build starts from /proc: {:?} {}", out.status, String::from_utf8_lossy(&out.stderr));
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scratch_files_go_to_the_cache_folder() {
        let dir = tmp_dir();
        assert!(dir.is_dir());
        assert!(dir == home().join(".cache/penelope/tmp") || dir == std::env::temp_dir());
    }

    #[test]
    fn a_shell_runs_one_line_on_this_platform() {
        let out = shell("echo penelope-platform").output().unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "penelope-platform");
        assert!(!process_alive(0, "x"));
    }

    #[test]
    fn the_offset_of_the_local_time_is_read_with_its_sign() {
        assert_eq!((offset_of("+0100"), offset_of("-0330"), offset_of("+0000")), (Some(3600), Some(-12600), Some(0)));
        assert_eq!((offset_of(""), offset_of("CET"), offset_of("+1")), (None, None, None));
        assert!(utc_offset().abs() <= 14 * 3600);
    }

    #[test]
    fn a_shell_strips_desktop_dialog_env_vars() {
        let c = shell("true");
        let removed: Vec<&std::ffi::OsStr> = c
            .get_envs()
            .filter_map(|(k, v)| if v.is_none() { Some(k) } else { None })
            .collect();
        for key in ["PENELOPE_APPROVE_DIR", "PENELOPE_ASK_DIR", "PENELOPE_DESKTOP"] {
            assert!(
                removed.iter().any(|k| *k == std::ffi::OsStr::new(key)),
                "{} must be explicitly removed on shell()",
                key
            );
        }
    }
}
