//! Where temporary files live: on the disk (`"temp": "ssd"`, the default) or in memory (`"temp": "ram"`).
//!
//! Many Linux systems mount `/tmp` as a RAM disk. Builds, test folders and browser profiles of agents fill it, the
//! system starts to swap and other programs stop. `install` runs first in every program: with `ssd` it points `TMPDIR`
//! at `~/.cache/penelope/tmp` when the system folder is a RAM disk, so Penelope and every command it starts write to
//! the disk. A system folder that is on a disk already (macOS, Windows, many Linux systems) stays as it is.
//!
//! The setting belongs to the person: it is read from `~/.penelope/config.json` only, never from a project.

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

/// The system folder from before the switch, for child processes that inherit the new `TMPDIR`.
const SYSTEM_ENV: &str = "PENELOPE_SYSTEM_TMPDIR";
/// Entries in Penelope's own folder that nobody touched for this long are removed.
const KEEP: Duration = Duration::from_secs(3 * 24 * 3600);
/// The least time between two cleanups.
const SWEEP_EVERY: Duration = Duration::from_secs(24 * 3600);
const SWEEP_MARK: &str = ".last-sweep";

static IN_RAM: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Ssd,
    Ram,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Ssd => "ssd",
            Kind::Ram => "ram",
        }
    }

    pub fn parse(text: &str) -> Option<Kind> {
        match text.trim().to_ascii_lowercase().as_str() {
            "ssd" | "disk" => Some(Kind::Ssd),
            "ram" | "memory" => Some(Kind::Ram),
            _ => None,
        }
    }
}

/// The saved choice. Anything unknown is `ssd`.
pub fn saved() -> Kind {
    let text = crate::config::config_text(&crate::platform::penelope_home().join("config.json")).unwrap_or_default();
    of(&serde_json::from_str(&text).unwrap_or(Value::Null))
}

fn of(cfg: &Value) -> Kind {
    cfg["temp"].as_str().and_then(Kind::parse).unwrap_or(Kind::Ssd)
}

/// Writes the choice into the config of the home folder. Programs that run keep their folder until their next start.
pub fn save(kind: Kind) -> Result<(), String> {
    let home = crate::config::Ctx { root: crate::platform::penelope_home(), cfg: json!({"temp": kind.name()}) };
    crate::config::save_paths(&home, &[&["temp"]])
}

/// Penelope's folder on the disk. It lies in the cache folder: everything in it may be deleted at any time.
fn disk_dir() -> PathBuf {
    crate::platform::home().join(".cache").join("penelope").join("tmp")
}

/// The system's temporary folder, also in a program whose `TMPDIR` a parent has switched. Sockets stay here, because a
/// socket path is limited to about 104 bytes.
pub fn system_dir() -> PathBuf {
    system_of(std::env::temp_dir(), std::env::var_os(SYSTEM_ENV).map(PathBuf::from))
}

/// `current` is the folder in force, `before` what a parent noted. The note counts only while the switched folder is in
/// force: a `TMPDIR` that someone set later wins. The end of the path decides, because a child can have another `HOME`.
fn system_of(current: PathBuf, before: Option<PathBuf>) -> PathBuf {
    match before {
        Some(b) if b.is_absolute() && (current.ends_with(".cache/penelope/tmp") || current.starts_with("/dev/shm")) => b,
        _ => current,
    }
}

/// Picks the folder and hands it to this program and its children. Call it first in `main`, before any thread starts.
pub fn install() {
    let kind = saved();
    IN_RAM.store(kind == Kind::Ram, Ordering::Relaxed);
    let system = system_dir();
    let dir = pick(kind, &system, is_ram(&system), &disk_dir(), &ram_dir);
    if dir != std::env::temp_dir() {
        std::env::set_var(SYSTEM_ENV, &system);
        for key in if cfg!(windows) { &["TMP", "TEMP"][..] } else { &["TMPDIR"][..] } {
            std::env::set_var(key, &dir);
        }
    }
    sweep_if_due();
}

/// The folder for `kind`. A folder that cannot be made falls back to the system's.
fn pick(kind: Kind, system: &Path, system_in_ram: bool, disk: &Path, ram: &dyn Fn() -> Option<PathBuf>) -> PathBuf {
    let own = match (kind, system_in_ram) {
        (Kind::Ssd, true) => usable(disk).then(|| disk.to_path_buf()),
        (Kind::Ram, false) => ram(),
        _ => None,
    };
    own.unwrap_or_else(|| system.to_path_buf())
}

/// A private folder on the RAM disk every Linux has. Other systems have none; there `ram` keeps the system folder.
fn ram_dir() -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        let shm = Path::new("/dev/shm");
        let uid = std::fs::metadata("/proc/self").ok()?.uid();
        let dir = shm.join(format!("penelope-{}", uid));
        if is_ram(shm) && usable(&dir) && std::fs::symlink_metadata(&dir).ok()?.uid() == uid {
            return Some(dir);
        }
    }
    None
}

/// True when `dir` is a private folder this program can write to. A service without `HOME` gets a relative path and a
/// service with a read-only home gets a folder it cannot fill: both keep the system folder.
fn usable(dir: &Path) -> bool {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    if !dir.is_absolute() || !private_dir(dir) {
        return false;
    }
    let probe = dir.join(format!(".probe-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    let made = std::fs::OpenOptions::new().write(true).create_new(true).open(&probe).is_ok();
    let _ = std::fs::remove_file(&probe);
    made
}

/// Makes `dir` with mode 0700. False when it cannot be made, is a link, or others can enter it.
fn private_dir(dir: &Path) -> bool {
    if let Some(parent) = dir.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = make_private(dir);
    let Ok(m) = std::fs::symlink_metadata(dir) else { return false };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if m.mode() & 0o077 != 0 {
            return false;
        }
    }
    m.is_dir()
}

/// Makes a new folder with mode 0700. An error when the path exists.
fn make_private(dir: &Path) -> std::io::Result<()> {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

/// True when `dir` lies on a RAM disk. Always false outside Linux.
fn is_ram(dir: &Path) -> bool {
    let Ok(table) = std::fs::read_to_string("/proc/self/mountinfo") else { return false };
    let real = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    matches!(fs_type(&table, &real).as_deref(), Some("tmpfs" | "ramfs"))
}

/// The file system type of the mount that holds `path`, from the text of `/proc/self/mountinfo`. The longest mount
/// point wins, and of two mounts on one point the later one.
fn fs_type(mountinfo: &str, path: &Path) -> Option<String> {
    let mut best: Option<(usize, String)> = None;
    for line in mountinfo.lines() {
        let Some((left, right)) = line.split_once(" - ") else { continue };
        let (Some(point), Some(kind)) = (left.split(' ').nth(4), right.split(' ').next()) else { continue };
        let point = point.replace("\\040", " ").replace("\\011", "\t").replace("\\012", "\n").replace("\\134", "\\");
        if path.starts_with(&point) && best.as_ref().map(|(n, _)| point.len() >= *n).unwrap_or(true) {
            best = Some((point.len(), kind.to_string()));
        }
    }
    best.map(|(_, kind)| kind)
}

/// Scratch space for Penelope's own downloads, check copies and PDFs. With `ssd` it is on the disk on every system, with
/// `ram` it is the folder in force.
pub fn dir() -> PathBuf {
    let disk = disk_dir();
    if !IN_RAM.load(Ordering::Relaxed) && usable(&disk) { disk } else { std::env::temp_dir() }
}

/// The folder behind `/tmp` of one sandboxed command, removed on drop. None with `ram`: the sandbox then makes its own
/// RAM disk.
pub struct SandboxTmp(Option<PathBuf>);

impl SandboxTmp {
    pub fn new() -> SandboxTmp {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        if IN_RAM.load(Ordering::Relaxed) {
            return SandboxTmp(None);
        }
        let base = dir();
        // A killed program leaves its folder behind, and its process number comes back: an existing folder is skipped.
        for _ in 0..1000 {
            let own = base.join(format!("sandbox-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
            match make_private(&own) {
                Ok(()) => return SandboxTmp(Some(own)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => break,
            }
        }
        SandboxTmp(None)
    }

    /// The bubblewrap arguments that make `/tmp`. The caller also sets `TMPDIR` to `/tmp` inside: the folder outside
    /// is not writable there.
    pub fn mount(&self) -> Vec<String> {
        match &self.0 {
            Some(dir) => vec!["--bind".into(), dir.to_string_lossy().to_string(), "/tmp".into()],
            None => vec!["--tmpfs".into(), "/tmp".into()],
        }
    }
}

impl Default for SandboxTmp {
    fn default() -> Self {
        SandboxTmp::new()
    }
}

impl Drop for SandboxTmp {
    fn drop(&mut self) {
        if let Some(dir) = &self.0 {
            remove(dir);
        }
    }
}

/// Removes a file or a folder tree, never what a link points at. Folders without write permission (the module cache of
/// Go) are opened first.
fn remove(path: &Path) {
    let Ok(m) = std::fs::symlink_metadata(path) else { return };
    if !m.is_dir() {
        let _ = std::fs::remove_file(path);
    } else if std::fs::remove_dir_all(path).is_err() {
        #[cfg(unix)]
        unlock(path);
        let _ = std::fs::remove_dir_all(path);
    }
}

#[cfg(unix)]
fn unlock(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            unlock(&e.path());
        }
    }
}

/// Starts the cleanup of Penelope's own folders in the background, at most once a day over all programs. The thread
/// reads no environment variable, so the caller may go on setting them.
fn sweep_if_due() {
    let now = std::env::temp_dir();
    let mut own = vec![disk_dir()];
    if now.starts_with("/dev/shm") && now.file_name().map(|n| n.to_string_lossy().starts_with("penelope-")).unwrap_or(false) {
        own.push(now);
    }
    own.retain(|dir| {
        let mark = dir.join(SWEEP_MARK);
        let fresh = std::fs::symlink_metadata(&mark).map(|m| !older(&m, SystemTime::now(), SWEEP_EVERY)).unwrap_or(false);
        !fresh && dir.is_absolute() && std::fs::symlink_metadata(dir).map(|m| m.is_dir()).unwrap_or(false) && std::fs::write(&mark, "").is_ok()
    });
    if !own.is_empty() {
        std::thread::spawn(move || own.iter().map(|dir| sweep(dir, SystemTime::now(), KEEP)).sum::<usize>());
    }
}

/// Removes the entries of `dir` in which nothing changed for `keep`. Returns how many went.
fn sweep(dir: &Path, now: SystemTime, keep: Duration) -> usize {
    let mut gone = 0;
    let Some(disk) = std::fs::symlink_metadata(dir).ok().map(|m| device(&m)) else { return 0 };
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if e.file_name() != SWEEP_MARK && untouched(&e.path(), disk, now, keep) {
            remove(&e.path());
            gone += 1;
        }
    }
    gone
}

/// True when neither `path` nor anything below it changed for `keep`. What cannot be read counts as in use, and so does
/// a socket: an idle server behind it does not change its times. A mount (sshfs, rclone) has another `disk` number and
/// counts as in use too, or the cleanup would delete the files behind it.
fn untouched(path: &Path, disk: u64, now: SystemTime, keep: Duration) -> bool {
    let Ok(m) = std::fs::symlink_metadata(path) else { return false };
    if device(&m) != disk || !older(&m, now, keep) {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        if m.file_type().is_socket() {
            return false;
        }
    }
    if !m.is_dir() {
        return true;
    }
    let Ok(list) = std::fs::read_dir(path) else { return false };
    list.into_iter().all(|e| e.map(|e| untouched(&e.path(), disk, now, keep)).unwrap_or(false))
}

/// The number of the file system a file lies on. Always 0 outside Unix.
fn device(m: &std::fs::Metadata) -> u64 {
    #[cfg(unix)]
    return std::os::unix::fs::MetadataExt::dev(m);
    #[cfg(not(unix))]
    {
        let _ = m;
        0
    }
}

/// The change time counts too on Unix: an unpacked file keeps the old write time of its archive. A file that a program
/// still reads is not old either. The read time of a folder says nothing, because the cleanup itself reads it.
fn older(m: &std::fs::Metadata, now: SystemTime, keep: Duration) -> bool {
    let old = |t: SystemTime| now.duration_since(t).map(|d| d > keep).unwrap_or(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if !old(SystemTime::UNIX_EPOCH + Duration::new(m.ctime().max(0) as u64, m.ctime_nsec().max(0) as u32)) {
            return false;
        }
    }
    m.modified().map(old).unwrap_or(false) && (m.is_dir() || m.accessed().map(old).unwrap_or(true))
}

/// The choice, the folder in force and whether a restart is due, for a settings page.
pub fn state() -> Value {
    let (saved, now) = (saved(), std::env::temp_dir());
    let system = system_dir();
    let next = pick(saved, &system, is_ram(&system), &disk_dir(), &ram_dir);
    json!({"temp": saved.name(), "folder": now.display().to_string(), "in_ram": is_ram(&now),
           "restart": next != now, "ram_possible": cfg!(target_os = "linux")})
}

/// One line for `penelope temp` and the doctor.
pub fn report() -> String {
    let s = state();
    format!("{} ({}, {}){}", s["temp"].as_str().unwrap_or("ssd"), s["folder"].as_str().unwrap_or(""),
            if s["in_ram"] == true { "in memory" } else { "on the disk" },
            if s["restart"] == true { "; the change counts from the next start" } else { "" })
}

/// `penelope temp [ssd|ram]` and `/temp`.
pub fn cli(arg: Option<&str>) -> Result<String, String> {
    if let Some(text) = arg.map(str::trim).filter(|t| !t.is_empty()) {
        let kind = Kind::parse(text).ok_or_else(|| format!("'{}' is neither ssd nor ram", text))?;
        save(kind)?;
    }
    Ok(format!("temporary files: {}", report()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn folder(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("penelope-scratch-{}-{}", name, std::process::id()));
        remove(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    const MOUNTS: &str = "\
22 1 0:20 / / rw,noatime shared:1 - btrfs /dev/nvme0n1p2 rw\n\
40 22 0:35 / /tmp rw,noatime shared:9 - tmpfs tmpfs rw\n\
41 22 0:36 / /dev/shm rw shared:3 - tmpfs tmpfs rw\n\
42 40 0:37 / /tmp/on\\040disk rw - ext4 /dev/sda1 rw\n\
43 22 0:38 / /var/tmp rw - tmpfs tmpfs rw\n\
44 43 0:39 / /var/tmp rw - ext4 /dev/sda2 rw\n";

    #[test]
    fn the_mount_table_tells_a_ram_disk_from_a_disk() {
        let of = |p: &str| fs_type(MOUNTS, Path::new(p)).unwrap();
        assert_eq!(of("/tmp"), "tmpfs");
        assert_eq!(of("/tmp/a/b"), "tmpfs");
        assert_eq!(of("/tmpfoo"), "btrfs", "a name that only starts alike is another folder");
        assert_eq!(of("/home/u"), "btrfs");
        assert_eq!(of("/tmp/on disk/x"), "ext4", "an escaped space in the mount point");
        assert_eq!(of("/var/tmp"), "ext4", "the later of two mounts on one point is the visible one");
        assert!(fs_type("broken\n", Path::new("/")).is_none());
    }

    #[test]
    fn ssd_leaves_a_ram_disk_and_keeps_a_system_folder_on_a_disk() {
        let base = folder("pick");
        let (system, disk, ram) = (base.join("system"), base.join("cache/penelope/tmp"), base.join("shm"));
        let shm = || Some(ram.clone());
        assert_eq!(pick(Kind::Ssd, &system, true, &disk, &shm), disk);
        assert!(disk.is_dir());
        assert_eq!(pick(Kind::Ssd, &system, false, &disk, &shm), system);
        assert_eq!(pick(Kind::Ram, &system, true, &disk, &shm), system);
        assert_eq!(pick(Kind::Ram, &system, false, &disk, &shm), ram);
        assert_eq!(pick(Kind::Ram, &system, false, &disk, &|| None), system, "no RAM disk: the system folder stays");
        fs::write(base.join("file"), "").unwrap();
        assert_eq!(pick(Kind::Ssd, &system, true, &base.join("file/tmp"), &shm), system, "a folder that cannot be made");
        assert_eq!(pick(Kind::Ssd, &system, true, Path::new(".cache/penelope/tmp"), &shm), system, "no HOME: a relative path");
        remove(&base);
    }

    #[cfg(unix)]
    #[test]
    fn a_child_knows_the_system_folder_and_a_later_tmpdir_wins() {
        let disk = Path::new("/home/u/.cache/penelope/tmp");
        let note = Some(PathBuf::from("/tmp"));
        assert_eq!(system_of(disk.into(), note.clone()), PathBuf::from("/tmp"));
        assert_eq!(system_of("/dev/shm/penelope-1000".into(), note.clone()), PathBuf::from("/tmp"));
        assert_eq!(system_of("/other/home/.cache/penelope/tmp".into(), note.clone()), PathBuf::from("/tmp"), "a child with another HOME");
        assert_eq!(system_of("/scratch/u".into(), note), PathBuf::from("/scratch/u"));
        assert_eq!(system_of("/tmp".into(), None), PathBuf::from("/tmp"));
        assert_eq!(system_of(disk.into(), Some("relative".into())), disk);
    }

    #[test]
    fn the_choice_is_ssd_unless_ram_is_written() {
        assert_eq!(of(&json!({})), Kind::Ssd);
        assert_eq!(of(&json!({"temp": "RAM"})), Kind::Ram);
        assert_eq!(of(&json!({"temp": "floppy"})), Kind::Ssd);
        assert_eq!(of(&crate::config::default_config()), Kind::Ssd);
        assert!(cli(Some("floppy")).unwrap_err().contains("neither ssd nor ram"));
    }

    #[test]
    fn the_cleanup_takes_only_what_nobody_touched() {
        let d = folder("sweep");
        fs::create_dir_all(d.join("tree/deep")).unwrap();
        fs::write(d.join("tree/deep/file"), "x").unwrap();
        fs::write(d.join("single"), "x").unwrap();
        fs::write(d.join(SWEEP_MARK), "").unwrap();
        let later = |h: u64| SystemTime::now() + Duration::from_secs(h * 3600);
        assert_eq!(sweep(&d, later(71), KEEP), 0, "71 hours are too young");
        assert_eq!(sweep(&d, later(73), KEEP), 2);
        assert!(d.join(SWEEP_MARK).is_file() && !d.join("tree").exists() && !d.join("single").exists());
        remove(&d);
    }

    #[cfg(unix)]
    #[test]
    fn a_young_file_deep_inside_keeps_the_whole_tree() {
        let d = folder("young");
        fs::create_dir_all(d.join("tree/deep")).unwrap();
        fs::write(d.join("tree/old"), "x").unwrap();
        std::thread::sleep(Duration::from_millis(60));
        fs::write(d.join("tree/deep/new"), "x").unwrap();
        let now = fs::metadata(d.join("tree/deep/new")).unwrap().modified().unwrap() + Duration::from_millis(1);
        let keep = Duration::from_millis(30);
        let disk = device(&fs::metadata(&d).unwrap());
        assert!(untouched(&d.join("tree/old"), disk, now, keep) && !untouched(&d.join("tree"), disk, now, keep));
        assert_eq!(sweep(&d, now, keep), 0);
        assert!(d.join("tree/old").is_file() && d.join("tree/deep/new").is_file());
        remove(&d);
    }

    #[cfg(unix)]
    #[test]
    fn a_mount_and_a_file_someone_still_reads_stay() {
        let d = folder("mount");
        fs::write(d.join("file"), "x").unwrap();
        let (disk, later) = (device(&fs::metadata(&d).unwrap()), SystemTime::now() + 2 * KEEP);
        assert!(untouched(&d.join("file"), disk, later, KEEP));
        assert!(!untouched(&d.join("file"), disk + 1, later, KEEP), "another file system");
        let times = fs::FileTimes::new().set_accessed(later).set_modified(SystemTime::UNIX_EPOCH);
        fs::File::options().write(true).open(d.join("file")).unwrap().set_times(times).unwrap();
        assert!(!untouched(&d.join("file"), disk, later, KEEP), "read a moment ago");
        remove(&d);
    }

    #[cfg(unix)]
    #[test]
    fn a_socket_keeps_its_folder() {
        let d = folder("sock");
        fs::create_dir_all(d.join("srv")).unwrap();
        drop(std::os::unix::net::UnixListener::bind(d.join("srv/s")).unwrap());
        assert_eq!(sweep(&d, SystemTime::now() + 2 * KEEP, KEEP), 0);
        remove(&d);
    }

    #[cfg(unix)]
    #[test]
    fn removing_opens_locked_folders_and_never_follows_a_link() {
        use std::os::unix::fs::PermissionsExt;
        let d = folder("remove");
        fs::create_dir_all(d.join("tree/locked")).unwrap();
        fs::create_dir_all(d.join("outside")).unwrap();
        fs::write(d.join("tree/locked/file"), "x").unwrap();
        fs::write(d.join("outside/keep"), "x").unwrap();
        std::os::unix::fs::symlink(d.join("outside"), d.join("tree/link")).unwrap();
        std::os::unix::fs::symlink(d.join("outside"), d.join("link")).unwrap();
        fs::set_permissions(d.join("tree/locked"), fs::Permissions::from_mode(0o500)).unwrap();
        remove(&d.join("tree"));
        remove(&d.join("link"));
        assert!(!d.join("tree").exists() && fs::symlink_metadata(d.join("link")).is_err());
        assert!(d.join("outside/keep").is_file());
        remove(&d);
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_open_to_others_or_a_link_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let d = folder("private");
        assert!(private_dir(&d.join("own")));
        assert_eq!(fs::metadata(d.join("own")).unwrap().permissions().mode() & 0o777, 0o700);
        fs::create_dir(d.join("open")).unwrap();
        fs::set_permissions(d.join("open"), fs::Permissions::from_mode(0o777)).unwrap();
        assert!(!private_dir(&d.join("open")));
        std::os::unix::fs::symlink(d.join("own"), d.join("link")).unwrap();
        assert!(!private_dir(&d.join("link")));
        remove(&d);
    }

    #[test]
    fn the_sandbox_folder_is_private_and_goes_with_its_command() {
        let tmp = SandboxTmp::new();
        let args = tmp.mount();
        let own = tmp.0.clone().expect("a folder on the disk");
        assert!(own.is_dir());
        assert_eq!(args, ["--bind", own.to_str().unwrap(), "/tmp"]);
        fs::write(own.join("left"), "x").unwrap();
        let next = SandboxTmp::new();
        assert!(next.0.is_some() && next.0.as_ref() != Some(&own), "two commands never share a folder");
        assert!(make_private(&own).is_err(), "a folder left by a killed program is not taken over");
        drop(tmp);
        assert!(!own.exists());
        assert_eq!(SandboxTmp(None).mount(), ["--tmpfs", "/tmp"]);
    }
}
