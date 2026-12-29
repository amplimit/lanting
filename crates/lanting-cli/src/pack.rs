//! `lanting pack` (issue #520): install, update, list and remove capability
//! packs, as root, on the gateway's host.
//!
//! A pack is one of amplimit's, by name, from its repository's releases
//! (`lanting-pack-<name>-<version>.tar.gz`, with its `.sha256` and its
//! minisign `.minisig`), or a `.tar.gz` someone brings, with those beside
//! it if they have them. Its archive is checked against the checksum and
//! its signature verified with a key Lanting ships ([`crate::signature`]).
//! One not verified is installed only with `--unsigned-ok`, before anything
//! of it is unpacked: a file, or an official release while Lanting ships no
//! release key; never over a version that verified. It is unpacked
//! (directories and regular files only) into a directory beside the packs,
//! its `pack.toml` checked, and what the manifest asks for shown and agreed
//! to. Then its files are put in [`FILES_DIR`]`/<name>` in one rename (in
//! place of the files of the version before, in one exchange), its
//! installer runs as root from there (umask 0022, an environment of its
//! own, in a cgroup of its own, at most [`SCRIPT_TIMEOUT`]), and its record
//! is written ([`InstalledPack`], in [`REGISTRY_DIR`]). An installer that
//! fails, or is stopped (by the timeout, or SIGINT, SIGTERM or SIGHUP to
//! `lanting pack`), or a record that cannot be written, leaves the pack as
//! it was: the files of the version before put back, the directories made
//! in the pack's mounts removed, the record the one before, or none. No
//! process the installer started outlives it: its cgroup is killed once it
//! ends, however it ends.
//!
//! Each pack installed, updated or removed is recorded in the gateway's
//! audit log once its record is written or removed: `pack.installed`,
//! `pack.updated` and `pack.removed`, as done on the host by the gateway's
//! first user, as `lanting user` records its changes ([`Machine::note`]).
//!
//! One `lanting pack` changes packs at a time: it holds a lock on
//! [`LOCK_FILE`] in [`FILES_DIR`], as `lanting update` holds one beside the
//! binaries, once it has checked that [`FILES_DIR`] and the directory it is
//! in are root's and written by root only. With the lock it first sees to
//! what a run stopped before it finished left ([`Machine::tidy`]).

use std::collections::BTreeSet;
use std::ffi::CString;
use std::io::{IsTerminal as _, Read as _, Write as _};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow, bail};
use lanting_core::pack::{
    FILES_DIR, InstalledPack, LOCK_FILE, MANIFEST_FILE, MAX_MANIFEST_BYTES, PackManifest,
    PackSource, RECORD_FORMAT, REGISTRY_DIR, SettingValue, Signature,
};
use lanting_core::release;

use crate::download::{self, Github};
use crate::lock::Lock;
use crate::signature::{self, Checked};

/// amplimit's packs, which `lanting pack install` takes by name: the name,
/// and the repository whose releases are the pack's.
const OFFICIAL: [(&str, &str); 3] = [
    ("browser", "amplimit/lanting-pack-browser"),
    ("video", "amplimit/lanting-pack-video"),
    ("semantic", "amplimit/lanting-pack-semantic"),
];

/// Bytes of a pack's archive, at most: its scripts, skills and what else it
/// ships, not what its installer downloads.
const MAX_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;

/// Bytes of a `.sha256` or `.minisig`, at most.
const MAX_SIDE_BYTES: u64 = 64 * 1024;

/// Bytes of the files of an archive unpacked, in all, at most.
const MAX_UNPACKED_BYTES: u64 = 1024 * 1024 * 1024;

/// Directories and files of an archive, at most.
const MAX_ENTRIES: usize = 10_000;

/// Bytes of a record or a settings file, at most.
const MAX_TEXT_BYTES: u64 = 1024 * 1024;

/// How long `lanting pack` waits for the lock.
const LOCK_WAIT: Duration = Duration::from_secs(2);

/// How long a pack's installer or uninstaller may run: then it is stopped,
/// with every process in its [`Tree`], and an installer's pack put back as
/// it was.
const SCRIPT_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Where the cgroup v2 hierarchy is, in which each installer and
/// uninstaller gets a cgroup of its own.
const CGROUPS: &str = "/sys/fs/cgroup";

/// The start of the name of a script's cgroup,
/// `lanting-pack-<pid>-<start>-<n>`: `<pid>` and `<start>` those of the
/// `lanting pack` that made it ([`Machine::make_cgroup`]).
const CGROUP_PREFIX: &str = "lanting-pack-";

/// How long the processes of a script, once killed, are waited for.
const KILL_WAIT: Duration = Duration::from_secs(10);

/// The start of the name of a stage, the directory beside the installed
/// packs a pack is unpacked into.
const STAGE_PREFIX: &str = ".stage-";

/// The signals that stop a `lanting pack` while it changes a pack: its
/// script is stopped and the pack put back as it was, then it exits.
const STOPPING: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];

/// The `PATH` of a pack's installer and uninstaller.
const SCRIPT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Variables of `lanting pack`'s own environment its scripts get too, when
/// set: what they need to download through a proxy.
const SCRIPT_PASSED: [&str; 6] = [
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
];

/// The machine packs are installed on: `/`, or in tests a directory
/// standing in for it.
#[derive(Debug, Clone)]
pub struct Machine {
    root: PathBuf,
    /// Whether the commands need root, and give what they write to root.
    as_root: bool,
    /// Variables installers and uninstallers get besides their own
    /// ([`script_env`]): in tests, where the machine is.
    env: Vec<(String, String)>,
    /// How long an installer or uninstaller may run ([`SCRIPT_TIMEOUT`]).
    script_timeout: Duration,
    /// The cgroup v2 hierarchy scripts get cgroups of their own in
    /// ([`CGROUPS`]).
    cgroups: PathBuf,
    /// The minisign keys signatures are verified with.
    keys: Vec<String>,
    /// The packs taken by name: names and repositories, as [`OFFICIAL`].
    official: Vec<(String, String)>,
    /// The Lanting a pack must run on.
    lanting: String,
    /// Where what is installed, updated and removed is recorded.
    audit: AuditLog,
}

/// The audit log `lanting pack` records what it changed in.
#[derive(Debug, Clone)]
enum AuditLog {
    /// The gateway's, in its database as `lanting user` finds it.
    Gateway,
    /// The one of the database at this path.
    #[cfg(test)]
    At(PathBuf),
}

/// An installed pack's record: its name (its file's), and the record, or
/// why it cannot be read.
#[derive(Debug)]
pub struct Entry {
    pub name: String,
    pub record: Result<InstalledPack, String>,
}

/// An installed pack as `lanting pack list` and `lanting update` show it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Looked {
    pub name: String,
    /// The repository of its releases, when it came from one.
    pub repository: Option<String>,
    /// Its version, when its record can be read.
    pub version: Option<String>,
    pub latest: Latest,
}

/// What was found of an installed pack's releases.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Latest {
    /// Installed from a file: no release is looked for.
    FromFile,
    /// Its latest release, by its tag, is the one installed (or older).
    Current(String),
    /// A newer release is out, by its tag.
    Newer(String),
    /// Its repository has no release.
    NoRelease,
    /// Not known, and why: the record cannot be read, or the releases could
    /// not be looked at.
    Unknown(String),
}

/// What `lanting pack install` is asked for.
#[derive(Debug, PartialEq, Eq)]
enum Wanted {
    /// One of `Machine::official`: its name, repository and the version
    /// asked for (the latest when `None`).
    Release {
        name: String,
        repository: String,
        version: Option<String>,
    },
    /// A pack's archive at this path.
    File(PathBuf),
}

/// A pack's archive, checked.
#[derive(Debug)]
struct Fetched {
    archive: Vec<u8>,
    sha256: String,
    source: PackSource,
    checked: Checked,
    /// For a release: the name and version its manifest must have.
    expected: Option<(String, String)>,
}

/// A pack unpacked beside the installed ones, its manifest read and
/// checked: what is installed if it is agreed to.
#[derive(Debug)]
struct Candidate {
    stage: Stage,
    manifest: PackManifest,
    fetched: Fetched,
}

/// A pack's files put in place, its install not finished: what
/// [`Machine::put_back`] needs to undo it.
#[derive(Debug)]
struct Placed<'a> {
    name: &'a str,
    /// Where the files were unpacked: those of the version before, once
    /// `exchanged`.
    stage: Stage,
    target: &'a Path,
    exchanged: bool,
    /// The pack's mounts that were not there before.
    made: &'a [String],
    /// The settings files, as they were.
    kept: &'a [(String, Vec<u8>)],
}

/// A directory beside the installed packs ([`STAGE_PREFIX`]), removed with
/// all it holds when dropped, unless kept: a removal that fails is said,
/// with how to finish it. One no longer there (renamed into place) is
/// left as it is.
#[derive(Debug)]
struct Stage(Option<tempfile::TempDir>);

impl Stage {
    fn path(&self) -> &Path {
        self.0.as_ref().expect("a stage not kept").path()
    }

    /// Keep it where it is: its path.
    fn keep(mut self) -> PathBuf {
        self.0.take().expect("a stage not kept").keep()
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            let path = dir.path().to_path_buf();
            if let Err(e) = dir.close()
                && e.kind() != std::io::ErrorKind::NotFound
            {
                warn(&format!(
                    "removing {path} failed ({e}): remove it (sudo rm -rf {path})",
                    path = path.display()
                ));
            }
        }
    }
}

/// The processes of a pack's installer or uninstaller, killed together:
/// when it ends, fails, runs too long or `lanting pack` is stopped.
#[derive(Debug)]
enum Tree {
    /// A cgroup of its own, under [`CGROUPS`], which the script joined
    /// before it began: no process it starts leaves it.
    Cgroup(PathBuf),
    /// Its process group, by the script's pid, where cgroup v2 cannot be
    /// used: a process that leaves the group (by `setsid`, or a double
    /// fork) is not killed with it.
    Group(libc::pid_t),
}

impl Tree {
    /// Which of the processes the script started a kill reaches.
    fn reach(&self) -> &'static str {
        match self {
            Self::Cgroup(_) => "every process it started",
            Self::Group(_) => {
                "the processes of its process group (one that left the group is not stopped)"
            }
        }
    }

    /// The processes in it: known of a cgroup only.
    fn processes(&self) -> Vec<libc::pid_t> {
        match self {
            Self::Cgroup(path) => cgroup_processes(path),
            Self::Group(_) => Vec::new(),
        }
    }

    /// Kill every process in it with SIGKILL: by `cgroup.kill` (Linux 5.14
    /// and later), else each process of the cgroup frozen; or the group.
    fn kill(&self) {
        match self {
            Self::Cgroup(path) => {
                if write_cgroup(path, "cgroup.kill", "1").is_err() {
                    let _ = write_cgroup(path, "cgroup.freeze", "1");
                    for pid in cgroup_processes(path) {
                        // SAFETY: kill has no preconditions.
                        unsafe { libc::kill(pid, libc::SIGKILL) };
                    }
                }
            }
            // SAFETY: killpg has no preconditions; the group is the
            // script's own, made for it (process_group(0)).
            Self::Group(group) => unsafe {
                libc::killpg(*group, libc::SIGKILL);
            },
        }
    }

    /// Once killed: wait up to [`KILL_WAIT`] for its processes to end, and
    /// remove its cgroup; what is left is said.
    fn close(self) {
        let until = Instant::now() + KILL_WAIT;
        loop {
            match &self {
                Self::Cgroup(path) => {
                    let left = cgroup_processes(path);
                    if left.is_empty() {
                        match std::fs::remove_dir(path) {
                            Ok(()) => return,
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
                            Err(e) if Instant::now() >= until => {
                                warn(&format!(
                                    "removing the cgroup {path} failed ({e}): remove it (sudo \
                                     rmdir {path})",
                                    path = path.display()
                                ));
                                return;
                            }
                            Err(_) => {}
                        }
                    } else if Instant::now() >= until {
                        warn(&format!(
                            "processes of a pack's script ({}) are still in {} once killed: see \
                             to them, then remove it (sudo rmdir {})",
                            shown_pids(&left),
                            path.display(),
                            path.display()
                        ));
                        return;
                    } else {
                        self.kill();
                    }
                }
                Self::Group(group) => {
                    // SAFETY: as in kill; signal 0 only looks.
                    if unsafe { libc::killpg(*group, 0) } != 0 || Instant::now() >= until {
                        return;
                    }
                    self.kill();
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// The pid and start time ([`process_start`]) of the `lanting pack` that
/// made the cgroup `name`, `lanting-pack-<pid>-<start>-<n>`; `None` for
/// any other name.
fn cgroup_maker(name: &str) -> Option<(u32, u64)> {
    let mut parts = name.strip_prefix(CGROUP_PREFIX)?.split('-');
    let pid = parts.next()?.parse().ok()?;
    let start = parts.next()?.parse().ok()?;
    parts.next()?.parse::<u64>().ok()?;
    parts.next().is_none().then_some((pid, start))
}

/// When the process `pid` started, in clock ticks after boot (field 22 of
/// `/proc/<pid>/stat`): with its pid, what tells it from a process that
/// got the same pid later. `None` when it is not there.
fn process_start(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The name, field 2, is in parentheses and may hold spaces and ')':
    // the fields after the last ')' are 3 on.
    let (_, after) = stat.rsplit_once(')')?;
    after.split_whitespace().nth(22 - 3)?.parse().ok()
}

/// The pids in the cgroup at `path`; none when it cannot be read.
fn cgroup_processes(path: &Path) -> Vec<libc::pid_t> {
    std::fs::read_to_string(path.join("cgroup.procs"))
        .map(|text| {
            text.lines()
                .filter_map(|line| line.trim().parse().ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Write `value` to the file `file` of the cgroup at `path`.
fn write_cgroup(path: &Path, file: &str, value: &str) -> std::io::Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .open(path.join(file))?
        .write_all(value.as_bytes())
}

fn shown_pids(pids: &[libc::pid_t]) -> String {
    let shown: Vec<String> = pids.iter().map(ToString::to_string).collect();
    format!("pid {}", shown.join(", "))
}

/// The signal of [`STOPPING`] caught while an [`Interrupt`] is held; 0
/// when none.
static CAUGHT: AtomicI32 = AtomicI32::new(0);

/// How many [`Interrupt`]s are held, and the actions of the signals of
/// [`STOPPING`] before the first was taken, put back when the last goes.
static HELD: std::sync::Mutex<(usize, Vec<(libc::c_int, libc::sigaction)>)> =
    std::sync::Mutex::new((0, Vec::new()));

extern "C" fn catch(signal: libc::c_int) {
    CAUGHT.store(signal, Ordering::SeqCst);
}

/// While it is held, a signal of [`STOPPING`] does not end `lanting pack`
/// but is noted ([`Interrupt::caught`]), for it to stop the script it runs,
/// put the pack back as it was and then exit: from when a pack's files are
/// put in place until the stage of the version before is removed, or while
/// an uninstaller runs and its pack's files are deleted. A signal ignored
/// when it is taken (as under `nohup`) stays ignored. A signal caught stays
/// noted for the rest of the run, so that what comes after it (the next
/// pack of `lanting pack update`) is not done.
#[derive(Debug)]
struct Interrupt(());

impl Interrupt {
    fn hold() -> Self {
        let mut held = HELD
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if held.0 == 0 {
            for signal in STOPPING {
                // SAFETY: a sigaction of zeros is a valid value; sigaction
                // reads `caught` and writes `old`, both living through the
                // call; `catch` only stores to an atomic, which is
                // async-signal-safe.
                unsafe {
                    let mut old: libc::sigaction = std::mem::zeroed();
                    if libc::sigaction(signal, std::ptr::null(), &mut old) != 0
                        || old.sa_sigaction == libc::SIG_IGN
                    {
                        continue;
                    }
                    let mut caught: libc::sigaction = std::mem::zeroed();
                    caught.sa_sigaction = catch as extern "C" fn(libc::c_int) as libc::sighandler_t;
                    libc::sigemptyset(&mut caught.sa_mask);
                    caught.sa_flags = libc::SA_RESTART;
                    if libc::sigaction(signal, &caught, &mut old) == 0 {
                        held.1.push((signal, old));
                    }
                }
            }
        }
        held.0 += 1;
        Self(())
    }

    /// The signal caught, if one was.
    fn caught() -> Option<libc::c_int> {
        match CAUGHT.load(Ordering::SeqCst) {
            0 => None,
            signal => Some(signal),
        }
    }
}

impl Drop for Interrupt {
    fn drop(&mut self) {
        let mut held = HELD
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        held.0 = held.0.saturating_sub(1);
        if held.0 == 0 {
            for (signal, old) in held.1.drain(..) {
                // SAFETY: `old` is the action sigaction gave for `signal`.
                unsafe { libc::sigaction(signal, &old, std::ptr::null_mut()) };
            }
        }
    }
}

/// The name of the signal `signal`, as messages say it.
fn signal_name(signal: libc::c_int) -> &'static str {
    match signal {
        libc::SIGINT => "SIGINT (Ctrl-C)",
        libc::SIGTERM => "SIGTERM",
        libc::SIGHUP => "SIGHUP (a hangup)",
        _ => "a signal",
    }
}

/// What the audit log says of the pack of `record`: its version, the
/// archive's sha256, where it came from, its signature and who installed it.
fn audited(record: &InstalledPack) -> serde_json::Value {
    serde_json::json!({
        "pack": record.manifest.name,
        "version": record.manifest.version,
        "sha256": record.sha256,
        "source": record.source,
        "signature": record.signature,
        "installed_by": record.installed_by,
    })
}

/// Say `text` as a warning on stderr: never a panic where stderr is gone
/// (a hangup), as it may be said while a pack is put back.
fn warn(text: &str) {
    let _ = writeln!(std::io::stderr(), "warning: {text}");
}

/// Whether the script `child` has ended, without reaping it: its pid (and
/// its process group) stays its own until it is waited for.
#[cfg(target_os = "linux")]
fn ended(child: &mut std::process::Child) -> std::io::Result<bool> {
    let pid: libc::id_t = child.id();
    // SAFETY: a siginfo_t of zeros is a valid value, and its si_pid is 0
    // unless waitid finds the child ended; `info` lives through the call.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: as above.
    let done = unsafe {
        libc::waitid(
            libc::P_PID,
            pid,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if done != 0 {
        let e = std::io::Error::last_os_error();
        if e.kind() == std::io::ErrorKind::Interrupted {
            return Ok(false);
        }
        return Err(e);
    }
    // SAFETY: waitid filled `info` (or left it zeros).
    Ok(unsafe { info.si_pid() } != 0)
}

#[cfg(not(target_os = "linux"))]
fn ended(child: &mut std::process::Child) -> std::io::Result<bool> {
    child.try_wait().map(|status| status.is_some())
}

impl Machine {
    /// This machine.
    pub fn system() -> Self {
        Self {
            root: PathBuf::from("/"),
            as_root: true,
            env: Vec::new(),
            script_timeout: SCRIPT_TIMEOUT,
            cgroups: PathBuf::from(CGROUPS),
            keys: signature::TRUSTED_KEYS
                .iter()
                .map(|key| (*key).to_string())
                .collect(),
            official: OFFICIAL
                .iter()
                .map(|(name, repo)| ((*name).to_string(), (*repo).to_string()))
                .collect(),
            lanting: env!("CARGO_PKG_VERSION").to_string(),
            audit: AuditLog::Gateway,
        }
    }

    /// Record `action` of a pack in the gateway's audit log ([`AuditLog`]),
    /// with `details`. A log that cannot be written is said, and nothing is
    /// undone: the pack is as `action` says.
    async fn note(&self, action: &str, details: serde_json::Value) {
        let written: anyhow::Result<()> = async {
            let pool = match &self.audit {
                AuditLog::Gateway => crate::user::open_db_pub().await?,
                #[cfg(test)]
                AuditLog::At(path) => lanting_db::connect(path).await?,
            };
            let noted = crate::login::note_with(&pool, action, None, details).await;
            pool.close().await;
            noted
        }
        .await;
        if let Err(e) = written {
            warn(&format!(
                "{action} is not in the gateway's audit log: {e:#}"
            ));
        }
    }

    /// Where the absolute `path` is on this machine.
    fn at(&self, path: &str) -> PathBuf {
        self.root.join(path.trim_start_matches('/'))
    }

    fn registry(&self) -> PathBuf {
        self.at(REGISTRY_DIR)
    }

    fn files(&self) -> PathBuf {
        self.at(FILES_DIR)
    }

    fn record_path(&self, name: &str) -> PathBuf {
        self.registry().join(format!("{name}.toml"))
    }

    fn files_of(&self, name: &str) -> PathBuf {
        self.files().join(name)
    }

    fn keys(&self) -> Vec<&str> {
        self.keys.iter().map(String::as_str).collect()
    }

    /// An error unless this runs as root, for `command`.
    fn need_root(&self, command: &str) -> anyhow::Result<()> {
        // SAFETY: geteuid has no preconditions and cannot fail.
        if self.as_root && unsafe { libc::geteuid() } != 0 {
            bail!(
                "{command} changes what every agent's sandbox has: run it as root (sudo {command})"
            );
        }
        Ok(())
    }

    /// The lock of `lanting pack`, taken once [`FILES_DIR`] and the
    /// directory it is in are made if need be and checked ([`Self::own_dir`]),
    /// with the umask of the process 0022: what it and the scripts it runs
    /// make is not writable by others.
    fn lock(&self) -> anyhow::Result<Lock> {
        // SAFETY: umask has no preconditions and cannot fail.
        unsafe { libc::umask(0o022) };
        let files = self.files();
        let within = files
            .parent()
            .ok_or_else(|| anyhow!("{} is in no directory", files.display()))?;
        if let Some(above) = within.parent() {
            make_dir(above)?;
        }
        self.own_dir(within)?;
        self.own_dir(&files)?;
        let lock = Lock::take(&files.join(LOCK_FILE), "lanting pack", LOCK_WAIT)?;
        self.tidy()?;
        Ok(lock)
    }

    /// See to what a `lanting pack` stopped before it finished (killed, or
    /// the machine stopped) left, once the lock is held, so that no other
    /// run is changing it: the cgroups of its scripts ([`Self::left_cgroups`]:
    /// one with processes in it refused), its stages and its records not yet
    /// in place removed, each said. A stage that holds the version of a pack
    /// its record names, while the pack's files are of another, is an update
    /// stopped before it was put back: that is said, with how to put it
    /// back, and nothing is done until it is; so is a stage of a pack whose
    /// record cannot be read. A pack's files with no record are said.
    fn tidy(&self) -> anyhow::Result<()> {
        self.left_cgroups()?;
        let stopped = "left by a lanting pack stopped before it finished";
        let files = self.files();
        let mut names: Vec<String> = std::fs::read_dir(&files)
            .with_context(|| format!("reading {}", files.display()))?
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .collect();
        names.sort();
        let mut blocked = Vec::new();
        for name in &names {
            let path = files.join(name);
            if name.starts_with(STAGE_PREFIX) {
                if let Some(how) = self.stopped_update(&path) {
                    blocked.push(how);
                    continue;
                }
                match std::fs::remove_dir_all(&path) {
                    Ok(()) => warn(&format!("removed {}, {stopped}", path.display())),
                    Err(e) => warn(&format!(
                        "{path} was {stopped}, and removing it failed ({e}): remove it (sudo rm \
                         -rf {path})",
                        path = path.display()
                    )),
                }
            } else if !name.starts_with('.')
                && lanting_core::pack::record_path(name).is_some()
                && std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir())
                && matches!(self.record(name), Ok(None))
            {
                warn(&format!(
                    "{} holds the files of {name}, but {name} has no record: an install or a \
                     removal of {name} was stopped before it finished, and what its installer \
                     made is not undone. Install {name} again, or remove its files (sudo rm -rf \
                     {})",
                    path.display(),
                    path.display()
                ));
            }
        }
        let registry = self.registry();
        if let Ok(listed) = std::fs::read_dir(&registry) {
            let mut parts: Vec<PathBuf> = listed
                .filter_map(|entry| {
                    let path = entry.ok()?.path();
                    let name = path.file_name()?.to_str()?;
                    (name.starts_with('.') && name.ends_with(".toml.part")).then_some(path)
                })
                .collect();
            parts.sort();
            for path in parts {
                match std::fs::remove_file(&path) {
                    Ok(()) => warn(&format!(
                        "removed {}, a record not yet in place, {stopped}",
                        path.display()
                    )),
                    Err(e) => warn(&format!(
                        "{path}, a record not yet in place, was {stopped}, and removing it \
                         failed ({e}): remove it (sudo rm -f {path})",
                        path = path.display()
                    )),
                }
            }
        }
        if !blocked.is_empty() {
            bail!("{}", blocked.join("\n"));
        }
        Ok(())
    }

    /// How to put back the update the stage at `stage` is left of, when it
    /// holds the version of a pack its record names while the pack's files
    /// are of another (or missing): what an update stopped between putting
    /// the new files in place and putting the old ones back leaves. Kept
    /// too, and said, when the pack's record cannot be read: the stage may
    /// hold its only good version.
    fn stopped_update(&self, stage: &Path) -> Option<String> {
        let staged = manifest_in(stage)?;
        let record = match self.record(&staged.name) {
            Ok(record) => record?,
            Err(e) => {
                return Some(format!(
                    "{stage} holds {name} {version}, and the record of {name} cannot be read \
                     ({e:#}): it may hold the only good version of {name}, so it is kept. See \
                     to the record, then run lanting pack again; remove {stage} yourself once \
                     you know it is not needed (sudo rm -rf {stage}). Refusing to go on until \
                     then",
                    stage = stage.display(),
                    name = staged.name,
                    version = staged.version,
                ));
            }
        };
        if record.manifest.version != staged.version {
            return None;
        }
        let target = self.files_of(&staged.name);
        let there = manifest_in(&target);
        if there.as_ref().is_some_and(|m| m.version == staged.version) {
            return None;
        }
        let (stage, target_shown) = (stage.display(), target.display());
        let (holds, how) = if std::fs::symlink_metadata(&target).is_ok() {
            (
                match &there {
                    Some(manifest) => format!("holds {}", manifest.version),
                    None => "holds no pack".to_string(),
                },
                format!(
                    "sudo mv -T {target_shown} {stage}.new && sudo mv -T {stage} {target_shown} \
                     && sudo rm -rf {stage}.new"
                ),
            )
        } else {
            (
                "is missing".to_string(),
                format!("sudo mv -T {stage} {target_shown}"),
            )
        };
        Some(format!(
            "{stage} holds {name} {version}, the version its record names, and {target_shown} \
             {holds}: an update of {name} was stopped before the files of {version} were put \
             back. Put them back ({how}), then run lanting pack again; what the installer of \
             the update changed is not undone. Refusing to go on until then",
            name = staged.name,
            version = staged.version,
        ))
    }

    /// The cgroups of scripts a `lanting pack` that is gone (killed before
    /// it finished) made: an empty one is removed, said; one with processes
    /// still in it is refused, as its script may still be installing (apt,
    /// dpkg), with how to go on: wait for it, or kill it.
    fn left_cgroups(&self) -> anyhow::Result<()> {
        let Ok(listed) = std::fs::read_dir(&self.cgroups) else {
            return Ok(());
        };
        let mut running = Vec::new();
        for entry in listed.flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let Some(maker) = cgroup_maker(&name) else {
                continue;
            };
            if process_start(maker.0) == Some(maker.1) {
                continue;
            }
            let path = entry.path();
            let left = cgroup_processes(&path);
            if !left.is_empty() {
                running.push(format!(
                    "{} still has {} in it, the script of a lanting pack that was stopped before \
                     it finished, which may still be installing (apt, dpkg): wait for it to end, \
                     or kill it (echo 1 | sudo tee {}/cgroup.kill)",
                    path.display(),
                    shown_pids(&left),
                    path.display()
                ));
                continue;
            }
            match std::fs::remove_dir(&path) {
                Ok(()) => warn(&format!(
                    "removed the empty cgroup {}, left by a lanting pack stopped before it \
                     finished",
                    path.display()
                )),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => warn(&format!(
                    "{path}, an empty cgroup left by a lanting pack stopped before it finished, \
                     cannot be removed ({e}): remove it (sudo rmdir {path})",
                    path = path.display()
                )),
            }
        }
        if !running.is_empty() {
            bail!(
                "{}; then run lanting pack again. Refusing to go on until then",
                running.join("; ")
            );
        }
        Ok(())
    }

    /// Make `dir` if it is missing, mode 0755, root's; then refuse it unless
    /// it is a directory, not a link, root's (in tests, this user's), and
    /// writable by nobody else: the files of the packs are kept in it, and
    /// their scripts run from it as root.
    fn own_dir(&self, dir: &Path) -> anyhow::Result<()> {
        use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};

        match std::fs::DirBuilder::new().mode(0o755).create(dir) {
            Ok(()) => {
                if self.as_root {
                    std::os::unix::fs::lchown(dir, Some(0), Some(0))
                        .with_context(|| format!("giving {} to root", dir.display()))?;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e).with_context(|| format!("making {}", dir.display())),
        }
        let meta =
            std::fs::symlink_metadata(dir).with_context(|| format!("reading {}", dir.display()))?;
        let owner = if self.as_root {
            0
        } else {
            // SAFETY: geteuid has no preconditions and cannot fail.
            unsafe { libc::geteuid() }
        };
        let why = if meta.file_type().is_symlink() {
            Some("a link")
        } else if !meta.is_dir() {
            Some("not a directory")
        } else if meta.uid() != owner {
            Some("not root's")
        } else if meta.mode() & 0o022 != 0 {
            Some("writable by others than root")
        } else {
            None
        };
        if let Some(why) = why {
            bail!(
                "{} is {why}: the files of the packs are kept there and their installers run \
                 from there as root, so it must be a directory of root's that only root writes \
                 (chown root:root and chmod 755 it, once you know why it is not): refusing to \
                 go on",
                dir.display()
            );
        }
        Ok(())
    }

    /// The pack `name` is: one of `Machine::official` also by its
    /// repository's name (`lanting-pack-browser`), else `name` itself.
    fn short_name(&self, name: &str) -> anyhow::Result<String> {
        let short = self
            .official
            .iter()
            .find(|(short, repo)| short == name || repo.rsplit('/').next() == Some(name))
            .map_or(name, |(short, _)| short.as_str());
        if lanting_core::pack::record_path(short).is_none() {
            bail!("{name:?} is not a pack's name: lowercase letters, digits and '-'");
        }
        Ok(short.to_string())
    }

    /// What `pack`, as `lanting pack install` takes it, asks for.
    fn wanted(&self, pack: &str) -> anyhow::Result<Wanted> {
        if pack.ends_with(".tar.gz") || pack.contains('/') {
            return Ok(Wanted::File(PathBuf::from(pack)));
        }
        let (name, version) = match pack.split_once('@') {
            Some((name, version)) => (name, Some(version)),
            None => (pack, None),
        };
        let version = match version {
            Some(asked) => {
                let version = asked.strip_prefix('v').unwrap_or(asked);
                if release::parse_version(version).is_none() || version.trim() != version {
                    bail!("{asked:?} is not a version such as 0.1.0");
                }
                Some(version.to_string())
            }
            None => None,
        };
        let short = self.short_name(name)?;
        let Some((_, repository)) = self.official.iter().find(|(n, _)| *n == short) else {
            let known: Vec<&str> = self.official.iter().map(|(n, _)| n.as_str()).collect();
            bail!(
                "{name} is not one of amplimit's packs ({}); another is installed from its file: \
                 lanting pack install <file.tar.gz>",
                known.join(", ")
            );
        };
        Ok(Wanted::Release {
            name: short,
            repository: repository.clone(),
            version,
        })
    }

    /// The records of the installed packs, by name.
    pub fn records(&self) -> anyhow::Result<Vec<Entry>> {
        let dir = self.registry();
        let listed = match std::fs::read_dir(&dir) {
            Ok(listed) => listed,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("reading {} (run it as root)", dir.display()));
            }
        };
        let mut entries = Vec::new();
        for item in listed {
            let item = item.with_context(|| format!("reading {}", dir.display()))?;
            let file = item.file_name();
            let Some(name) = file.to_str().and_then(|f| f.strip_suffix(".toml")) else {
                continue;
            };
            if lanting_core::pack::record_path(name).is_none() {
                continue;
            }
            entries.push(Entry {
                name: name.to_string(),
                record: read_record(&item.path(), name),
            });
        }
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(entries)
    }

    /// The record of the pack `name`; `None` when it is not installed.
    fn record(&self, name: &str) -> anyhow::Result<Option<InstalledPack>> {
        let path = self.record_path(name);
        match std::fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            _ => read_record(&path, name)
                .map(Some)
                .map_err(|why| anyhow!("{}: {why}", path.display())),
        }
    }

    /// The archive of `repository`'s release of `version` (its latest when
    /// `None`) of the pack `name`, downloaded and checked.
    async fn download_release(
        &self,
        http: &reqwest::Client,
        github: &Github,
        name: &str,
        repository: &str,
        version: Option<&str>,
    ) -> anyhow::Result<Fetched> {
        let tag = match version {
            Some(version) => format!("v{version}"),
            None => {
                download::latest(http, &github.latest_of(repository))
                    .await?
                    .ok_or_else(|| anyhow!("{repository} has no release"))?
                    .0
            }
        };
        let version = tag.trim_start_matches('v').to_string();
        let file = asset(repository, &version);
        let url = github.download(repository, &tag, &file);
        println!("Downloading {file} from {repository}…");
        let archive = download::fetch(http, &url, MAX_ARCHIVE_BYTES, "a pack's archive").await?;
        let sums = download::fetch(
            http,
            &format!("{url}.sha256"),
            MAX_SIDE_BYTES,
            "a checksum file",
        )
        .await?;
        download::check_sha256(&archive, &String::from_utf8_lossy(&sums))?;
        let minisig = download::fetch_if_there(
            http,
            &format!("{url}.minisig"),
            MAX_SIDE_BYTES,
            "a signature",
        )
        .await?
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
        let checked = signature::check(&archive, minisig.as_deref(), &self.keys())?;
        Ok(Fetched {
            sha256: download::sha256_hex(&archive),
            archive,
            source: PackSource::Release {
                repository: repository.to_string(),
                tag,
            },
            checked,
            expected: Some((name.to_string(), version)),
        })
    }

    /// The archive at `path`, checked against the `.sha256` beside it if
    /// there is one, its signature the `.minisig` beside it.
    fn read_archive(&self, path: &Path) -> anyhow::Result<Fetched> {
        let absolute =
            std::path::absolute(path).with_context(|| format!("finding {}", path.display()))?;
        let shown = absolute
            .to_str()
            .ok_or_else(|| anyhow!("{} is not a path of UTF-8", absolute.display()))?
            .to_string();
        let file = {
            use std::os::unix::fs::OpenOptionsExt as _;
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&absolute)
                .with_context(|| format!("opening {shown}"))?
        };
        let meta = file.metadata()?;
        if !meta.is_file() {
            bail!("{shown} is not a file");
        }
        if meta.len() > MAX_ARCHIVE_BYTES {
            bail!("{shown} is larger than a pack's archive can be");
        }
        let mut archive = Vec::new();
        file.take(MAX_ARCHIVE_BYTES + 1)
            .read_to_end(&mut archive)
            .with_context(|| format!("reading {shown}"))?;
        if archive.len() as u64 > MAX_ARCHIVE_BYTES {
            bail!("{shown} is larger than a pack's archive can be");
        }
        let beside = |extension: &str| -> anyhow::Result<Option<String>> {
            let path = PathBuf::from(format!("{shown}.{extension}"));
            match std::fs::symlink_metadata(&path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                _ => read_regular(&path, MAX_SIDE_BYTES).map(Some),
            }
        };
        if let Some(sums) = beside("sha256")? {
            download::check_sha256(&archive, &sums)?;
        }
        let checked = signature::check(&archive, beside("minisig")?.as_deref(), &self.keys())?;
        Ok(Fetched {
            sha256: download::sha256_hex(&archive),
            archive,
            source: PackSource::File { path: shown },
            checked,
            expected: None,
        })
    }

    /// Unpack `fetched` beside the installed packs and check its manifest.
    fn prepare(&self, fetched: Fetched) -> anyhow::Result<Candidate> {
        let stage = Stage(Some(
            tempfile::Builder::new()
                .prefix(STAGE_PREFIX)
                .tempdir_in(self.files())
                .context("making a directory to unpack the pack into")?,
        ));
        unpack(&fetched.archive, stage.path())?;
        let text = read_regular(
            &stage.path().join(MANIFEST_FILE),
            MAX_MANIFEST_BYTES as u64 + 1,
        )?;
        let manifest = PackManifest::parse(&text)?;
        if let Some((name, version)) = &fetched.expected {
            if manifest.name != *name {
                bail!(
                    "the release's {MANIFEST_FILE} is of the pack {:?}, not {name}: refusing it",
                    manifest.name
                );
            }
            if manifest.version != *version {
                bail!(
                    "the release is v{version}, but its {MANIFEST_FILE} says {}: refusing it",
                    manifest.version
                );
            }
        }
        if !manifest.runs_on(&self.lanting) {
            bail!(
                "{} {} needs Lanting {} or later, and this is {}: update Lanting first (sudo \
                 lanting update)",
                manifest.name,
                manifest.version,
                manifest.lanting,
                self.lanting
            );
        }
        check_contents(&manifest, stage.path())?;
        Ok(Candidate {
            stage,
            manifest,
            fetched,
        })
    }

    /// Refuse `fetched` unless its signature verified or `unsigned_ok` lets
    /// it in, which it does for a pack's file, and for an official release
    /// only while this Lanting has no release key ([`signature::TRUSTED_KEYS`]
    /// empty). Checked before anything of it is unpacked or parsed.
    fn may_install(&self, fetched: &Fetched, unsigned_ok: bool) -> anyhow::Result<()> {
        let Checked::Unverified(why) = &fetched.checked else {
            return Ok(());
        };
        let release = matches!(fetched.source, PackSource::Release { .. });
        if release && !self.keys.is_empty() {
            bail!(
                "{why}: an official release is installed only when its signature verifies with a \
                 key this Lanting ships, --unsigned-ok or not: refusing it"
            );
        }
        let until = if release {
            " That lasts only until a release of Lanting ships its release key: from then on an \
             official release that does not verify is refused, --unsigned-ok or not."
        } else {
            ""
        };
        if !unsigned_ok {
            bail!(
                "{why}: not installed. --unsigned-ok installs it all the same, if you trust where \
                 it came from: its installer runs as root.{until}"
            );
        }
        if release {
            eprintln!("warning: {why}: going on, as --unsigned-ok asks.{until}");
        }
        Ok(())
    }

    /// Show what `candidate` asks for and, once agreed to (or with `yes`),
    /// install it over `previous`: never one not verified over one that was.
    async fn offer(
        &self,
        candidate: Candidate,
        previous: Option<&InstalledPack>,
        yes: bool,
    ) -> anyhow::Result<()> {
        keeps_verified(&candidate.fetched.checked, previous)?;
        let name = candidate.manifest.name.clone();
        let version = candidate.manifest.version.clone();
        print!("{}", describe(&candidate, previous, &self.files_of(&name)));
        let verb = if previous.is_some() {
            "Update"
        } else {
            "Install"
        };
        confirm(&format!("{verb} {name} {version}?"), yes)?;
        let record = self.apply(candidate, previous)?;
        let mut details = audited(&record);
        match previous {
            Some(previous) => {
                details["from"] = previous.manifest.version.clone().into();
                self.note("pack.updated", details).await;
            }
            None => self.note("pack.installed", details).await,
        }
        let done = if previous.is_some() {
            "Updated"
        } else {
            "Installed"
        };
        println!(
            "{done} {name} {version}; its record is {}.",
            self.record_path(&name).display()
        );
        // A signal once the record was written: nothing is undone, but the
        // run ends here, and not well.
        if let Some(signal) = Interrupt::caught() {
            bail!(
                "{name} {version} is {}; a signal arrived ({}) once its record was written, so \
                 nothing is undone (sudo lanting pack remove {name} removes it)",
                done.to_lowercase(),
                signal_name(signal)
            );
        }
        Ok(())
    }

    /// The manifest's mounts the pack owns once installed over `previous`:
    /// those it owned and still has, and those not there now.
    fn owned_mounts(
        &self,
        manifest: &PackManifest,
        previous: Option<&InstalledPack>,
    ) -> Vec<String> {
        manifest
            .mounts
            .iter()
            .map(|mount| &mount.path)
            .filter(|path| {
                previous.is_some_and(|p| p.owned_mounts.contains(path)) || !self.there(path)
            })
            .cloned()
            .collect()
    }

    /// Whether anything, a link too, is at the absolute `path`.
    fn there(&self, path: &str) -> bool {
        !matches!(
            std::fs::symlink_metadata(self.at(path)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound
        )
    }

    /// Install `candidate` over `previous`: its files in place, its
    /// installer run, the settings files kept, its record written. An
    /// installer that fails or is stopped, a signal of [`STOPPING`] before
    /// the record is written, or a record that cannot be written, leaves
    /// the pack as it was ([`Self::put_back`]).
    fn apply(
        &self,
        candidate: Candidate,
        previous: Option<&InstalledPack>,
    ) -> anyhow::Result<InstalledPack> {
        let Candidate {
            stage,
            manifest,
            fetched,
        } = candidate;
        let name = manifest.name.clone();
        let owned = self.owned_mounts(&manifest, previous);
        let made: Vec<String> = manifest
            .mounts
            .iter()
            .map(|mount| mount.path.clone())
            .filter(|path| !self.there(path))
            .collect();
        let kept = match previous {
            Some(previous) => self.read_settings(&previous.manifest, &manifest)?,
            None => Vec::new(),
        };
        let target = self.files_of(&name);
        set_mode(stage.path(), 0o755)?;
        let _interrupt = Interrupt::hold();
        let exchanged = place(stage.path(), &target)?;
        let placed = Placed {
            name: &name,
            stage,
            target: &target,
            exchanged,
            made: &made,
            kept: &kept,
        };
        if let Some(installer) = &manifest.installer
            && let Err(e) = self.run_script(&target, installer, "installer")
        {
            return Err(self.put_back(e, placed));
        }
        let mut warning = None;
        if let Err(e) = self.write_settings(&kept) {
            warning = Some(format!("its settings files were not all kept: {e:#}"));
        }
        if let Some(signal) = Interrupt::caught() {
            return Err(self.put_back(anyhow!("lanting pack got {}", signal_name(signal)), placed));
        }
        let record = InstalledPack {
            format: RECORD_FORMAT,
            sha256: fetched.sha256,
            installed_at: chrono::Utc::now(),
            installed_by: invoker(),
            source: fetched.source,
            signature: match fetched.checked {
                Checked::Verified { key_id } => Signature::Verified { key_id },
                Checked::Unverified(_) => Signature::Unsigned,
            },
            owned_mounts: owned,
            manifest,
        };
        if let Err(e) = self.write_record(&record) {
            return Err(self.put_back(
                e.context("its installer ran, but its record could not be written"),
                placed,
            ));
        }
        // What was at the target before, now at the stage's path, goes with it.
        drop(placed.stage);
        if let Some(warning) = warning {
            eprintln!("warning: {warning}");
        }
        Ok(record)
    }

    /// Put the pack back as it was once `failed` stopped its install: the
    /// files of the version before back (exchanged again) or the new ones
    /// removed, the directories made in its mounts removed, its settings
    /// files as they were; its record is the one before, or none. What
    /// `failed` is said with, then: what was done, or, when that fails too,
    /// what is where and how to finish by hand, the files of the version
    /// before kept.
    fn put_back(&self, failed: anyhow::Error, placed: Placed<'_>) -> anyhow::Error {
        let Placed {
            name,
            stage,
            target,
            exchanged,
            made,
            kept,
        } = placed;
        let files_back = if exchanged {
            exchange(stage.path(), target)
        } else {
            std::fs::remove_dir_all(target)
                .with_context(|| format!("removing {}", target.display()))
        };
        if let Err(again) = files_back {
            let how = if exchanged {
                let old = stage.keep();
                format!(
                    "the files of {name} as it was are in {old}, the new ones in {target}, and its \
                     record is the one before: put them back by hand (sudo mv -T {target} \
                     {old}.new && sudo mv -T {old} {target} && sudo rm -rf {old}.new)",
                    old = old.display(),
                    target = target.display(),
                )
            } else {
                format!(
                    "no record is written, but its files are in {target}: remove them (sudo rm \
                     -rf {target}) and what its installer made in {}",
                    made.join(", "),
                    target = target.display(),
                )
            };
            return failed.context(format!(
                "{name} is not {}, and putting it back as it was failed ({again:#}): {how}",
                if exchanged { "updated" } else { "installed" }
            ));
        }
        let rest = made
            .iter()
            .try_for_each(|path| self.delete_mount(path))
            .and_then(|()| self.write_settings(kept));
        let not = if exchanged {
            "not updated: the files of the version before are back, its record the one before"
        } else {
            "not installed: its files are removed, no record is written"
        };
        match rest {
            Ok(()) => failed.context(format!(
                "{name} is {not}, and the directories made in the pack's mounts removed; what else \
                 its installer changed is not undone"
            )),
            Err(again) => failed.context(format!(
                "{name} is {not}, but the rest of putting it back failed ({again:#}): see to the \
                 directories made in its mounts ({}) and its settings files by hand",
                made.join(", ")
            )),
        }
    }

    /// Run the pack's `script` (its `what`, `installer`) from its files at
    /// `dir`, with no input, its environment only [`script_env`] and
    /// `Machine::env`, in a cgroup of its own ([`Self::spawn_script`]).
    /// Once it ends, fails, runs longer than `Machine::script_timeout`, or
    /// a signal of [`STOPPING`] is caught ([`Interrupt`]), every process in
    /// its [`Tree`] is killed and waited for: none outlives it. Not run at
    /// all once such a signal is caught.
    fn run_script(&self, dir: &Path, script: &str, what: &str) -> anyhow::Result<()> {
        if let Some(signal) = Interrupt::caught() {
            bail!(
                "lanting pack got {}, so its {what} {script} was not run",
                signal_name(signal)
            );
        }
        println!("Running its {what}, {script}…");
        let (mut child, tree) = self.spawn_script(dir, script, what)?;
        let until = Instant::now() + self.script_timeout;
        let stopped = loop {
            if let Some(signal) = Interrupt::caught() {
                break Some(anyhow!(
                    "lanting pack got {}: its {what} {script} was stopped, with {}",
                    signal_name(signal),
                    tree.reach()
                ));
            }
            match ended(&mut child) {
                Ok(true) => break None,
                Ok(false) => {}
                Err(e) => {
                    break Some(anyhow!(
                        "waiting for its {what} {script} failed ({e}): it was stopped, with {}",
                        tree.reach()
                    ));
                }
            }
            if Instant::now() >= until {
                break Some(anyhow!(
                    "its {what} {script} did not finish in {}: it was stopped, with {}",
                    shown_duration(self.script_timeout),
                    tree.reach()
                ));
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        // What it left running once it ended, as nothing it starts may
        // outlive it: a pack that needs a service installs a systemd unit.
        let pid = child.id() as libc::pid_t;
        let left: Vec<libc::pid_t> = tree.processes().into_iter().filter(|p| *p != pid).collect();
        if stopped.is_some() {
            let _ = child.kill();
        }
        tree.kill();
        let status = child.wait();
        tree.close();
        if let Some(stopped) = stopped {
            return Err(stopped);
        }
        let status = status.with_context(|| format!("waiting for its {what} {script}"))?;
        if !left.is_empty() {
            warn(&format!(
                "its {what} {script} left processes running ({}): they were killed, as no process \
                 a pack's {what} starts may outlive it. A pack that needs a service installs a \
                 systemd unit",
                shown_pids(&left)
            ));
        }
        if !status.success() {
            bail!("its {what} {script} failed ({status})");
        }
        Ok(())
    }

    /// Start the pack's `script` from `dir`, as [`Self::run_script`] runs
    /// it, in a process group of its own and, where cgroup v2 can be used,
    /// in a cgroup of its own it joins before it begins
    /// ([`Self::make_cgroup`]); else, with a warning, in its process group
    /// alone.
    fn spawn_script(
        &self,
        dir: &Path,
        script: &str,
        what: &str,
    ) -> anyhow::Result<(std::process::Child, Tree)> {
        use std::os::unix::process::CommandExt as _;

        let command = || {
            let mut command = std::process::Command::new(dir.join(script));
            command
                .current_dir(dir)
                .env_clear()
                .envs(script_env())
                .envs(self.env.iter().map(|(key, value)| (key, value)))
                .stdin(std::process::Stdio::null())
                .process_group(0);
            command
        };
        let why = match self.make_cgroup() {
            Ok((cgroup, procs)) => {
                let fd = procs.as_raw_fd();
                let mut joining = command();
                // SAFETY: between fork and exec the closure calls only
                // write(2), which is async-signal-safe, on a descriptor that
                // stays open until spawn returns.
                unsafe {
                    joining.pre_exec(move || {
                        if libc::write(fd, b"0".as_ptr().cast(), 1) == 1 {
                            Ok(())
                        } else {
                            Err(std::io::Error::last_os_error())
                        }
                    });
                }
                let spawned = joining.spawn();
                drop(procs);
                match spawned {
                    Ok(child) => return Ok((child, Tree::Cgroup(cgroup))),
                    // The script did not start: it starts once, below. Its
                    // error is said if it fails there too, not this one.
                    Err(e) => {
                        let _ = std::fs::remove_dir(&cgroup);
                        format!("joining {} failed: {e}", cgroup.display())
                    }
                }
            }
            Err(e) => format!("{e:#}"),
        };
        let child = command()
            .spawn()
            .with_context(|| format!("running its {what} {script}"))?;
        warn(&format!(
            "a cgroup cannot be made for its {what} ({why}): it runs in a process group of its \
             own instead, and a process it starts that leaves that group (by setsid, or a double \
             fork) is not stopped with it"
        ));
        let group = child.id() as libc::pid_t;
        Ok((child, Tree::Group(group)))
    }

    /// A cgroup of its own for a script, in `Machine::cgroups` when that is
    /// a cgroup v2 hierarchy, and its `cgroup.procs` open for writing. Its
    /// name, `lanting-pack-<pid>-<start>-<n>`, has this process's pid and
    /// start time ([`process_start`]), so that a later run tells a cgroup of
    /// a run that is gone from one of a run that has its pid now
    /// ([`Machine::left_cgroups`]); one already there is passed over.
    fn make_cgroup(&self) -> anyhow::Result<(PathBuf, std::fs::File)> {
        use std::os::unix::fs::OpenOptionsExt as _;

        static MADE: AtomicU64 = AtomicU64::new(0);
        if !self.cgroups.join("cgroup.controllers").is_file() {
            bail!("{} is not a cgroup v2 hierarchy", self.cgroups.display());
        }
        let pid = std::process::id();
        let start = process_start(pid)
            .ok_or_else(|| anyhow!("the start time of this process cannot be read"))?;
        let mut tries = 0;
        let path = loop {
            let path = self.cgroups.join(format!(
                "{CGROUP_PREFIX}{pid}-{start}-{}",
                MADE.fetch_add(1, Ordering::SeqCst)
            ));
            match std::fs::create_dir(&path) {
                Ok(()) => break path,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && tries < 100 => {
                    tries += 1;
                }
                Err(e) => {
                    return Err(e).with_context(|| format!("making {}", path.display()));
                }
            }
        };
        match std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_CLOEXEC)
            .open(path.join("cgroup.procs"))
        {
            Ok(procs) => Ok((path, procs)),
            Err(e) => {
                let _ = std::fs::remove_dir(&path);
                Err(e).with_context(|| format!("opening {}/cgroup.procs", path.display()))
            }
        }
    }

    /// The settings files of `old` that `new` has too, with what they hold:
    /// kept across an update, whose installer may write them as they ship.
    fn read_settings(
        &self,
        old: &PackManifest,
        new: &PackManifest,
    ) -> anyhow::Result<Vec<(String, Vec<u8>)>> {
        let files: BTreeSet<&str> = new
            .settings
            .iter()
            .map(|s| s.file.as_str())
            .filter(|file| old.settings.iter().any(|s| s.file == *file))
            .collect();
        let mut kept = Vec::new();
        for file in files {
            if let Some(bytes) = read_without_links(&self.root, file)? {
                kept.push((file.to_string(), bytes));
            }
        }
        Ok(kept)
    }

    /// Write back each of `kept` that holds something else now.
    fn write_settings(&self, kept: &[(String, Vec<u8>)]) -> anyhow::Result<()> {
        for (file, bytes) in kept {
            if read_without_links(&self.root, file)?.as_deref() != Some(bytes.as_slice()) {
                write_without_links(&self.root, file, bytes, self.as_root)?;
            }
        }
        Ok(())
    }

    /// Write `record` in one rename, mode 0644, root's, in a directory of
    /// root's that only root writes (0755): as the gateway reads records.
    /// The file written first is `.<name>.toml.part`, which the gateway
    /// does not take for a record. An error only when the record is not in
    /// place: the one before is there still, or none.
    fn write_record(&self, record: &InstalledPack) -> anyhow::Result<()> {
        use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};

        record.validate()?;
        let name = &record.manifest.name;
        let text = format!(
            "# The record of the pack {name}, kept by `lanting pack`: do not edit it.\n{}",
            record.text()?
        );
        let dir = self.registry();
        make_dir(&dir)?;
        if self.as_root {
            std::os::unix::fs::chown(&dir, Some(0), Some(0))
                .with_context(|| format!("giving {} to root", dir.display()))?;
        }
        set_mode(&dir, 0o755)?;
        let path = self.record_path(name);
        let fresh = dir.join(format!(".{name}.toml.part"));
        let _ = std::fs::remove_file(&fresh);
        let written = (|| -> std::io::Result<()> {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o644)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&fresh)?;
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
            file.set_permissions(std::fs::Permissions::from_mode(0o644))?;
            if self.as_root {
                std::os::unix::fs::fchown(&file, Some(0), Some(0))?;
            }
            drop(file);
            std::fs::rename(&fresh, &path)
        })();
        if written.is_err() {
            let _ = std::fs::remove_file(&fresh);
        }
        written.with_context(|| format!("writing {}", path.display()))?;
        // The record is in place: one not yet on disk is said, not undone.
        if let Err(e) = std::fs::File::open(&dir).and_then(|d| d.sync_all()) {
            eprintln!(
                "warning: {} is written, but syncing {} failed: {e}",
                path.display(),
                dir.display()
            );
        }
        Ok(())
    }

    /// Delete the mount `path` (absolute, as a manifest has it): a
    /// directory with all it holds, or a link alone, never what a link
    /// points at; nothing when it is not there. A directory on the way that
    /// is a link leaves it where it is, as an error.
    fn delete_mount(&self, path: &str) -> anyhow::Result<()> {
        let relative = Path::new(path.trim_start_matches('/'));
        let mut on_the_way = self.root.clone();
        for part in relative.parent().into_iter().flat_map(Path::components) {
            on_the_way.push(part);
            match std::fs::symlink_metadata(&on_the_way) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(e) => {
                    return Err(e).with_context(|| format!("reading {}", on_the_way.display()));
                }
                Ok(meta) if meta.file_type().is_symlink() => bail!(
                    "{} is a link: {path} is left where it is",
                    on_the_way.display()
                ),
                Ok(_) => {}
            }
        }
        let target = self.at(path);
        match std::fs::symlink_metadata(&target) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e).with_context(|| format!("reading {}", target.display())),
            Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(&target)
                .with_context(|| format!("removing {}", target.display())),
            Ok(_) => std::fs::remove_file(&target)
                .with_context(|| format!("removing {}", target.display())),
        }
    }
}

/// Refuse what `checked` shows when it is not verified and `previous`, the
/// version installed, was: a pack verified is replaced only by one that is,
/// whatever `--unsigned-ok` says.
fn keeps_verified(checked: &Checked, previous: Option<&InstalledPack>) -> anyhow::Result<()> {
    if let (Checked::Unverified(why), Some(previous)) = (checked, previous)
        && let Signature::Verified { key_id } = &previous.signature
    {
        let name = &previous.manifest.name;
        bail!(
            "{why}: {name} {} is installed, and its signature verified (key {key_id}): a pack \
             verified is not replaced by one that is not, --unsigned-ok or not. Remove it first \
             (sudo lanting pack remove {name}) if you mean to install this one",
            previous.manifest.version
        );
    }
    Ok(())
}

/// The environment of a pack's installer and uninstaller, besides
/// `Machine::env`: [`SCRIPT_PATH`], root's home, the C locale, and those of
/// [`SCRIPT_PASSED`] that are set.
fn script_env() -> Vec<(String, String)> {
    let mut env = vec![
        ("PATH".to_string(), SCRIPT_PATH.to_string()),
        ("HOME".to_string(), "/root".to_string()),
        ("LANG".to_string(), "C".to_string()),
    ];
    for key in SCRIPT_PASSED {
        if let Ok(value) = std::env::var(key) {
            env.push((key.to_string(), value));
        }
    }
    env
}

/// `duration` in minutes, or seconds when not whole minutes.
fn shown_duration(duration: Duration) -> String {
    match duration.as_secs() {
        60 => "a minute".to_string(),
        s if s > 60 && s.is_multiple_of(60) => format!("{} minutes", s / 60),
        1 => "a second".to_string(),
        s => format!("{s} seconds"),
    }
}

/// The name of the archive of `repository`'s release of `version`.
fn asset(repository: &str, version: &str) -> String {
    let name = repository.rsplit('/').next().unwrap_or(repository);
    format!("{name}-{version}.tar.gz")
}

/// Make `dir` and those above it that are missing, mode 0755.
fn make_dir(dir: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(dir)
        .with_context(|| format!("making {}", dir.display()))
}

fn set_mode(path: &Path, mode: u32) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .with_context(|| format!("setting the mode of {}", path.display()))
}

/// The text of the regular file at `path`, not through a link at its end,
/// of at most `most` bytes.
pub(crate) fn read_regular(path: &Path, most: u64) -> anyhow::Result<String> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    if !file.metadata()?.is_file() {
        bail!("{} is not a regular file", path.display());
    }
    let mut text = String::new();
    file.take(most + 1)
        .read_to_string(&mut text)
        .with_context(|| format!("reading {}", path.display()))?;
    if text.len() as u64 > most {
        bail!("{} is larger than {most} bytes", path.display());
    }
    Ok(text)
}

/// The manifest of the pack whose files are in `dir`, when it can be read.
fn manifest_in(dir: &Path) -> Option<PackManifest> {
    let text = read_regular(&dir.join(MANIFEST_FILE), MAX_MANIFEST_BYTES as u64 + 1).ok()?;
    PackManifest::parse(&text).ok()
}

/// The record at `path` of the pack `name`, or why it cannot be read.
fn read_record(path: &Path, name: &str) -> Result<InstalledPack, String> {
    let text = read_regular(path, MAX_TEXT_BYTES).map_err(|e| format!("{e:#}"))?;
    let record = InstalledPack::parse(&text).map_err(|e| e.to_string())?;
    if record.manifest.name != name {
        return Err(format!(
            "it is the record of the pack {}",
            record.manifest.name
        ));
    }
    Ok(record)
}

/// The names of an archive's path, `raw`: within it, of UTF-8 without
/// control characters, `.` and empty names left out.
fn names_of(raw: &[u8]) -> anyhow::Result<Vec<String>> {
    let text =
        std::str::from_utf8(raw).map_err(|_| anyhow!("a path in the archive is not UTF-8"))?;
    if text.starts_with('/') {
        bail!("{text:?} in the archive is an absolute path: a pack's paths are within it");
    }
    if text.chars().any(char::is_control) {
        bail!("{text:?} in the archive has a control character");
    }
    let names: Vec<String> = text
        .split('/')
        .filter(|name| !name.is_empty() && *name != ".")
        .map(str::to_string)
        .collect();
    if names.iter().any(|name| name == "..") {
        bail!("{text:?} in the archive leads out of it");
    }
    Ok(names)
}

/// What an entry of an archive is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Directory,
    File,
    /// A header for the entries after it, which holds nothing.
    Header,
}

fn kind_of(header: &tar::Header, path: &str) -> anyhow::Result<Kind> {
    let kind = header.entry_type();
    Ok(match kind {
        tar::EntryType::Directory => Kind::Directory,
        tar::EntryType::Regular | tar::EntryType::Continuous => Kind::File,
        tar::EntryType::XGlobalHeader | tar::EntryType::XHeader => Kind::Header,
        other => bail!(
            "{path:?} in the archive is {other:?}: a pack holds only directories and regular \
             files, no links or devices"
        ),
    })
}

/// Unpack `archive`, a pack's `.tar.gz`, into the empty directory `into`:
/// its directories and regular files only (mode 0755 or, for a file not
/// executable, 0644), by paths within it, at most [`MAX_ENTRIES`] and
/// [`MAX_UNPACKED_BYTES`] in all. Its `pack.toml` is at its top or in its
/// one top directory, which is then left out.
fn unpack(archive: &[u8], into: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};

    let read = || tar::Archive::new(flate2::read::GzDecoder::new(archive));
    let mut listed = Vec::new();
    let mut tar = read();
    for entry in tar.entries().context("reading the archive")? {
        let entry = entry.context("reading the archive")?;
        let names = names_of(&entry.path_bytes())?;
        let kind = kind_of(entry.header(), &names.join("/"))?;
        if kind != Kind::Header {
            listed.push((names, kind));
        }
        if listed.len() > MAX_ENTRIES {
            bail!("the archive has more than {MAX_ENTRIES} files and directories");
        }
    }
    let manifest_at = |names: &[String]| names.len() == 1 && names[0] == MANIFEST_FILE;
    let strip = if listed.iter().any(|(names, _)| manifest_at(names)) {
        0
    } else {
        let top = listed.iter().find_map(|(names, _)| names.first()).cloned();
        let one_top = top.as_ref().is_some_and(|top| {
            listed
                .iter()
                .all(|(names, _)| names.first() == Some(top) || names.is_empty())
                && listed
                    .iter()
                    .any(|(names, _)| names.len() == 2 && names[1] == MANIFEST_FILE)
        });
        if !one_top {
            bail!(
                "the archive has no {MANIFEST_FILE} at its top or in its one top directory: it is \
                 not a pack"
            );
        }
        1
    };
    let mut total = 0u64;
    let mut tar = read();
    for entry in tar.entries().context("reading the archive")? {
        let mut entry = entry.context("reading the archive")?;
        let names = names_of(&entry.path_bytes())?;
        let shown = names.join("/");
        let kind = kind_of(entry.header(), &shown)?;
        if kind == Kind::Header || names.len() <= strip {
            continue;
        }
        let path = names[strip..]
            .iter()
            .fold(into.to_path_buf(), |path, name| path.join(name));
        if kind == Kind::Directory {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o755)
                .create(&path)
                .with_context(|| format!("unpacking {shown}"))?;
            continue;
        }
        if let Some(parent) = path.parent() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o755)
                .create(parent)
                .with_context(|| format!("unpacking {shown}"))?;
        }
        let size = entry.header().size().unwrap_or(u64::MAX);
        total = total.saturating_add(size);
        if total > MAX_UNPACKED_BYTES {
            bail!("the archive holds more than {MAX_UNPACKED_BYTES} bytes");
        }
        let executable = entry.header().mode().unwrap_or(0) & 0o111 != 0;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(if executable { 0o755 } else { 0o644 })
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
            .with_context(|| format!("unpacking {shown} (twice in the archive?)"))?;
        let copied = std::io::copy(&mut (&mut entry).take(size), &mut file)
            .with_context(|| format!("unpacking {shown}"))?;
        if copied != size {
            bail!("{shown} in the archive is cut short");
        }
    }
    Ok(())
}

/// Check that what `manifest` names is in the pack unpacked at `dir`: its
/// installer and uninstaller regular files (made executable), and each
/// skill a `SKILL.md` or a directory holding one.
fn check_contents(manifest: &PackManifest, dir: &Path) -> anyhow::Result<()> {
    for (what, script) in [
        ("installer", &manifest.installer),
        ("uninstaller", &manifest.uninstaller),
    ] {
        if let Some(script) = script {
            let path = dir.join(script);
            if !std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file()) {
                bail!("its {what} {script} is not a file in the pack");
            }
            set_mode(&path, 0o755)?;
        }
    }
    for skill in &manifest.skills {
        let path = dir.join(skill);
        let meta = std::fs::symlink_metadata(&path)
            .with_context(|| format!("its skill {skill} is not in the pack"))?;
        let holds = if meta.is_dir() {
            std::fs::symlink_metadata(path.join("SKILL.md")).is_ok_and(|m| m.is_file())
        } else {
            meta.is_file() && path.file_name() == Some(std::ffi::OsStr::new("SKILL.md"))
        };
        if !holds {
            bail!("its skill {skill} is not a SKILL.md or a directory holding one");
        }
    }
    Ok(())
}

/// Put the directory `from` at `to`: renamed there, or, with a directory
/// there, exchanged with it in one step, so that `to` is never missing.
/// Whether it was exchanged: what was at `to` is at `from` then.
fn place(from: &Path, to: &Path) -> anyhow::Result<bool> {
    match std::fs::symlink_metadata(to) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::rename(from, to)
                .with_context(|| format!("putting the pack at {}", to.display()))?;
            Ok(false)
        }
        Err(e) => Err(e).with_context(|| format!("reading {}", to.display())),
        Ok(meta) if meta.is_dir() => {
            exchange(from, to)?;
            Ok(true)
        }
        Ok(_) => bail!("{} is not a directory: remove it", to.display()),
    }
}

/// Exchange the directories `a` and `b` in one step.
#[cfg(target_os = "linux")]
fn exchange(a: &Path, b: &Path) -> anyhow::Result<()> {
    const RENAME_EXCHANGE: libc::c_uint = 1 << 1;
    let from = CString::new(a.as_os_str().as_bytes())?;
    let to = CString::new(b.as_os_str().as_bytes())?;
    // SAFETY: both paths are NUL-terminated and live through the call,
    // which only reads them.
    let done = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            RENAME_EXCHANGE,
        )
    };
    if done != 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("putting the pack at {}", b.display()));
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn exchange(_a: &Path, b: &Path) -> anyhow::Result<()> {
    bail!(
        "putting the pack at {}: packs are installed on Linux",
        b.display()
    )
}

/// The directory `dir` (absolute) below `root`, opened without following a
/// link on the way: `root` as it is, each directory below it with
/// `O_NOFOLLOW`.
fn open_dir(root: &Path, dir: &Path) -> std::io::Result<OwnedFd> {
    let mut fd: OwnedFd = std::fs::File::open(root)?.into();
    for part in dir.components() {
        let name = match part {
            Component::RootDir => continue,
            Component::Normal(name) => CString::new(name.as_bytes())?,
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "not a clean absolute path",
                ));
            }
        };
        // SAFETY: `fd` is an open directory and `name` NUL-terminated.
        let next = unsafe {
            libc::openat(
                fd.as_raw_fd(),
                name.as_ptr(),
                libc::O_DIRECTORY | libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            )
        };
        if next < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: openat returned a descriptor nothing else owns.
        fd = unsafe { OwnedFd::from_raw_fd(next) };
    }
    Ok(fd)
}

/// The directory and name of the absolute `file`.
fn split(file: &str) -> anyhow::Result<(&Path, CString)> {
    let path = Path::new(file);
    match (path.parent(), path.file_name()) {
        (Some(dir), Some(name)) => Ok((dir, CString::new(name.as_bytes())?)),
        _ => bail!("{file} is not a file's path"),
    }
}

/// What the file `file` (absolute, below `root`) holds, read without
/// following a link anywhere on the way; `None` when it is not there.
fn read_without_links(root: &Path, file: &str) -> anyhow::Result<Option<Vec<u8>>> {
    let (dir, name) = split(file)?;
    let dir = match open_dir(root, dir) {
        Ok(dir) => dir,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(e).with_context(|| {
                format!("opening the directory of {file} (a link on the way is not followed)")
            });
        }
    };
    // SAFETY: `dir` is an open directory and `name` NUL-terminated.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        if e.kind() == std::io::ErrorKind::NotFound {
            return Ok(None);
        }
        return Err(e).with_context(|| format!("opening {file} (a link is not followed)"));
    }
    // SAFETY: openat returned a descriptor nothing else owns.
    let file_held = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    if !file_held.metadata()?.is_file() {
        bail!("{file} is not a regular file");
    }
    let mut bytes = Vec::new();
    file_held
        .take(MAX_TEXT_BYTES + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("reading {file}"))?;
    if bytes.len() as u64 > MAX_TEXT_BYTES {
        bail!("{file} is larger than {MAX_TEXT_BYTES} bytes");
    }
    Ok(Some(bytes))
}

/// Write `bytes` to the file `file` (absolute, below `root`), mode 0644
/// (root's, `as_root`), without following a link anywhere on the way: a
/// new file beside it, renamed over it.
fn write_without_links(root: &Path, file: &str, bytes: &[u8], as_root: bool) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    let (dir, name) = split(file)?;
    let dir = open_dir(root, dir).with_context(|| {
        format!("opening the directory of {file} (a link on the way is not followed)")
    })?;
    let fresh = CString::new(format!(
        ".{}.lanting-{}",
        Path::new(file)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        std::process::id()
    ))?;
    // SAFETY: `dir` is an open directory and `fresh` NUL-terminated.
    unsafe { libc::unlinkat(dir.as_raw_fd(), fresh.as_ptr(), 0) };
    // SAFETY: as above; the mode is the variadic argument O_CREAT takes.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            fresh.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o644 as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error()).with_context(|| format!("writing {file}"));
    }
    // SAFETY: openat returned a descriptor nothing else owns.
    let mut out = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    let written = (|| -> std::io::Result<()> {
        out.write_all(bytes)?;
        out.sync_all()?;
        out.set_permissions(std::fs::Permissions::from_mode(0o644))?;
        if as_root {
            std::os::unix::fs::fchown(&out, Some(0), Some(0))?;
        }
        // SAFETY: `dir` is an open directory and both names NUL-terminated.
        if unsafe {
            libc::renameat(
                dir.as_raw_fd(),
                fresh.as_ptr(),
                dir.as_raw_fd(),
                name.as_ptr(),
            )
        } != 0
        {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    })();
    if written.is_err() {
        // SAFETY: as above.
        unsafe { libc::unlinkat(dir.as_raw_fd(), fresh.as_ptr(), 0) };
    }
    written.with_context(|| format!("writing {file}"))
}

/// Who `lanting pack` runs for: `SUDO_USER`, else the user it runs as.
fn invoker() -> String {
    let named = |name: &str| {
        !name.trim().is_empty() && name.len() <= 256 && !name.chars().any(char::is_control)
    };
    if let Ok(user) = std::env::var("SUDO_USER")
        && named(&user)
    {
        return user;
    }
    // SAFETY: geteuid has no preconditions and cannot fail.
    let uid = unsafe { libc::geteuid() };
    user_name(uid)
        .filter(|name| named(name))
        .unwrap_or_else(|| format!("uid {uid}"))
}

/// The name of the user `uid`, as the password database has it.
fn user_name(uid: u32) -> Option<String> {
    let mut buffer = vec![0 as libc::c_char; 16 * 1024];
    // SAFETY: a passwd of zeros is a valid value for getpwuid_r to fill.
    let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
    let mut found: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: the buffer is as long as said, and `entry` and `found` live
    // through the call.
    let failed = unsafe {
        libc::getpwuid_r(
            uid,
            &mut entry,
            buffer.as_mut_ptr(),
            buffer.len(),
            &mut found,
        )
    };
    if failed != 0 || found.is_null() || entry.pw_name.is_null() {
        return None;
    }
    // SAFETY: getpwuid_r set pw_name to a NUL-terminated string in `buffer`.
    let name = unsafe { std::ffi::CStr::from_ptr(entry.pw_name) };
    name.to_str().ok().map(str::to_string)
}

/// A setting's default as the manifest writes it.
fn shown_value(value: &SettingValue) -> String {
    match value {
        SettingValue::Bool(b) => b.to_string(),
        SettingValue::Int(n) => n.to_string(),
        SettingValue::Text(text) => format!("{text:?}"),
    }
}

/// What `candidate` asks for, said plainly, for the person to agree to;
/// installed over `previous`, its files to be at `files`.
fn describe(candidate: &Candidate, previous: Option<&InstalledPack>, files: &Path) -> String {
    let manifest = &candidate.manifest;
    let fetched = &candidate.fetched;
    let mut out = String::new();
    let mut line = |text: String| {
        out.push_str(&text);
        out.push('\n');
    };
    line(match previous {
        Some(previous) => format!(
            "{} {}, over {} installed: {}",
            manifest.name, manifest.version, previous.manifest.version, manifest.description.en
        ),
        None => format!(
            "{} {}: {}",
            manifest.name, manifest.version, manifest.description.en
        ),
    });
    line(match &fetched.source {
        PackSource::Release { repository, tag } => {
            format!("  From: the release {tag} of {repository}")
        }
        PackSource::File { path } => format!("  From: the file {path}"),
    });
    line(format!("  SHA-256: {}", fetched.sha256));
    line(match &fetched.checked {
        Checked::Verified { key_id } => {
            format!("  Signature: verified, with Lanting's release key {key_id}")
        }
        Checked::Unverified(why) => format!("  Signature: NOT VERIFIED: {why}"),
    });
    line(format!("  Needs: Lanting {} or later", manifest.lanting));
    match &manifest.installer {
        Some(installer) => line(format!(
            "  Runs as root now: {installer}, from {}. It may install system packages and \
             change the system; removing the pack does not undo that.",
            files.display()
        )),
        None => line("  Runs as root now: nothing".into()),
    }
    if let Some(uninstaller) = &manifest.uninstaller {
        line(format!("  Runs as root when removed: {uninstaller}"));
    }
    if !manifest.mounts.is_empty() {
        let paths: Vec<&str> = manifest.mounts.iter().map(|m| m.path.as_str()).collect();
        line(format!(
            "  Seen read-only in every agent's sandbox: {}",
            paths.join(", ")
        ));
    }
    for tmpfs in &manifest.tmpfs {
        line(format!(
            "  A tmpfs in every agent's sandbox: {}, up to {} MB, counted against the agent's \
             memory",
            tmpfs.path, tmpfs.size_mb
        ));
    }
    let mut limits = Vec::new();
    if let Some(mb) = manifest.limits.memory_mb {
        limits.push(format!("{mb} MB of memory"));
    }
    if let Some(pids) = manifest.limits.pids_max {
        limits.push(format!("{pids} processes"));
    }
    if !limits.is_empty() {
        line(format!(
            "  An agent it is enabled for gets at least: {}",
            limits.join(", ")
        ));
    }
    if !manifest.skills.is_empty() {
        line(format!(
            "  Skills, in the workspace of an agent it is enabled for: {}",
            manifest.skills.join(", ")
        ));
    }
    if manifest.network {
        line(
            "  Needs network access: its tools reach the internet from the agent's sandbox. \
             Enabling the pack does not turn it on; the agent's owner does."
                .into(),
        );
    }
    if !manifest.settings.is_empty() {
        let settings: Vec<String> = manifest
            .settings
            .iter()
            .map(|s| format!("{} (default {})", s.name, shown_value(&s.default)))
            .collect();
        line(format!("  Settings: {}", settings.join(", ")));
    }
    for (name, server) in &manifest.mcp_servers {
        let command = std::iter::once(server.binary.as_str())
            .chain(server.args.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" ");
        line(format!(
            "  MCP server {name}, for an agent it is enabled for: {command}"
        ));
    }
    let chats: Vec<&str> = manifest
        .mcp_servers
        .iter()
        .filter(|(_, server)| server.chats)
        .map(|(name, _)| name.as_str())
        .collect();
    if !chats.is_empty() {
        line(format!(
            "  {} would like the owner's chats: only the agent's owner can turn that on, in the \
             agent's own settings",
            chats.join(", ")
        ));
    }
    if let Some(previous) = previous {
        let files: BTreeSet<&str> = manifest
            .settings
            .iter()
            .map(|s| s.file.as_str())
            .filter(|file| previous.manifest.settings.iter().any(|s| s.file == *file))
            .collect();
        if !files.is_empty() {
            line(format!(
                "  Kept as they are: {}",
                files.into_iter().collect::<Vec<_>>().join(", ")
            ));
        }
    }
    out
}

/// Ask `question`, unless `yes`; an error unless it is answered yes, or
/// where nobody can be asked.
pub(crate) fn confirm(question: &str, yes: bool) -> anyhow::Result<()> {
    if yes {
        return Ok(());
    }
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        bail!("{question} Nobody can be asked here: pass --yes to agree");
    }
    print!("{question} [y/N] ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    stdin.read_line(&mut answer)?;
    if matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        Ok(())
    } else {
        bail!("nothing was done: the answer was no")
    }
}

/// The table of `rows`, the first its head, each cell as wide as its
/// column's widest.
fn table(rows: &[Vec<String>]) -> String {
    let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
    let mut widths = vec![0; columns];
    for row in rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let mut out = String::new();
    for row in rows {
        let last = row.len().saturating_sub(1);
        for (i, (cell, width)) in row.iter().zip(widths.iter().copied()).enumerate() {
            if i == last {
                out.push_str(cell);
            } else {
                out.push_str(&format!("{cell:<width$}  "));
            }
        }
        out.push('\n');
    }
    out
}

/// What the releases of each of `entries` show.
pub async fn look(http: &reqwest::Client, github: &Github, entries: &[Entry]) -> Vec<Looked> {
    let mut looked = Vec::new();
    for entry in entries {
        let record = match &entry.record {
            Ok(record) => record,
            Err(why) => {
                looked.push(Looked {
                    name: entry.name.clone(),
                    repository: None,
                    version: None,
                    latest: Latest::Unknown(format!("its record cannot be read: {why}")),
                });
                continue;
            }
        };
        let version = record.manifest.version.clone();
        let (repository, latest) = match &record.source {
            PackSource::File { .. } => (None, Latest::FromFile),
            PackSource::Release { repository, .. } => {
                let latest = match download::latest(http, &github.latest_of(repository)).await {
                    Ok(Some((tag, _))) if release::newer(&tag, &version) => Latest::Newer(tag),
                    Ok(Some((tag, _))) => Latest::Current(tag),
                    Ok(None) => Latest::NoRelease,
                    Err(e) => Latest::Unknown(format!("{e:#}")),
                };
                (Some(repository.clone()), latest)
            }
        };
        looked.push(Looked {
            name: entry.name.clone(),
            repository,
            version: Some(version),
            latest,
        });
    }
    looked
}

/// The installed packs of `machine`, and what their releases show.
pub async fn installed(
    machine: &Machine,
    http: &reqwest::Client,
    github: &Github,
) -> anyhow::Result<Vec<Looked>> {
    Ok(look(http, github, &machine.records()?).await)
}

/// `lanting pack install`: `pack` is one of amplimit's by name, as
/// `NAME[@VERSION]`, or the path of a pack's `.tar.gz`. Installed over an
/// installed one only when newer.
pub async fn install(
    machine: &Machine,
    http: &reqwest::Client,
    github: &Github,
    pack: &str,
    unsigned_ok: bool,
    yes: bool,
) -> anyhow::Result<()> {
    machine.need_root("lanting pack install")?;
    let wanted = machine.wanted(pack)?;
    let _lock = machine.lock()?;
    let fetched = match &wanted {
        Wanted::Release {
            name,
            repository,
            version,
        } => {
            machine
                .download_release(http, github, name, repository, version.as_deref())
                .await?
        }
        Wanted::File(path) => machine.read_archive(path)?,
    };
    machine.may_install(&fetched, unsigned_ok)?;
    if let Wanted::Release { name, .. } = &wanted {
        keeps_verified(&fetched.checked, machine.record(name)?.as_ref())?;
    }
    let candidate = machine.prepare(fetched)?;
    let name = candidate.manifest.name.clone();
    let previous = machine.record(&name)?;
    if let Some(previous) = &previous {
        let (have, got) = (&previous.manifest.version, &candidate.manifest.version);
        if have == got {
            bail!("{name} {have} is installed already");
        }
        if !release::newer(got, have) {
            bail!(
                "{name} {have} is installed, which is newer than {got}: remove it first (lanting \
                 pack remove {name}) to install an older one"
            );
        }
    }
    machine.offer(candidate, previous.as_ref(), yes).await
}

/// `lanting pack update`: install the newer release of the installed pack
/// `name`, or of each when `None`. A pack installed from a file is left as
/// it is.
pub async fn update(
    machine: &Machine,
    http: &reqwest::Client,
    github: &Github,
    name: Option<&str>,
    unsigned_ok: bool,
    yes: bool,
) -> anyhow::Result<()> {
    machine.need_root("lanting pack update")?;
    let name = name.map(|name| machine.short_name(name)).transpose()?;
    let _lock = machine.lock()?;
    let entries = machine.records()?;
    let chosen: Vec<&Entry> = match &name {
        Some(name) => vec![
            entries
                .iter()
                .find(|entry| entry.name == *name)
                .ok_or_else(|| anyhow!("{name} is not installed"))?,
        ],
        None => entries.iter().collect(),
    };
    if chosen.is_empty() {
        println!("No pack is installed.");
        return Ok(());
    }
    let mut failed = Vec::new();
    for entry in chosen {
        let done = machine
            .update_one(http, github, entry, unsigned_ok, yes)
            .await;
        // Stopped by a signal, whether the pack was updated, put back or
        // left: the packs after it are left as they are.
        if let Some(signal) = Interrupt::caught() {
            let stop = format!(
                "lanting pack got {}: the packs after {} are not looked at",
                signal_name(signal),
                entry.name
            );
            return Err(match done {
                Ok(()) => anyhow!(stop),
                Err(e) => e.context(stop),
            });
        }
        if let Err(e) = done {
            eprintln!("{}: {e:#}", entry.name);
            failed.push(entry.name.clone());
        }
    }
    if !failed.is_empty() {
        bail!("not updated: {}", failed.join(", "));
    }
    Ok(())
}

impl Machine {
    /// [`update`] of the installed pack of `entry`.
    async fn update_one(
        &self,
        http: &reqwest::Client,
        github: &Github,
        entry: &Entry,
        unsigned_ok: bool,
        yes: bool,
    ) -> anyhow::Result<()> {
        let record = entry
            .record
            .as_ref()
            .map_err(|why| anyhow!("its record cannot be read: {why}"))?;
        let version = &record.manifest.version;
        let PackSource::Release { repository, .. } = &record.source else {
            println!(
                "{}: {version}, installed from a file, so no release is looked for; install a \
                 newer file with lanting pack install",
                entry.name
            );
            return Ok(());
        };
        let Some((tag, _)) = download::latest(http, &github.latest_of(repository)).await? else {
            println!("{}: {repository} has no release", entry.name);
            return Ok(());
        };
        if !release::newer(&tag, version) {
            println!("{}: {version} is the latest", entry.name);
            return Ok(());
        }
        let fetched = self
            .download_release(
                http,
                github,
                &record.manifest.name,
                repository,
                Some(tag.trim_start_matches('v')),
            )
            .await?;
        self.may_install(&fetched, unsigned_ok)?;
        keeps_verified(&fetched.checked, Some(record))?;
        let candidate = self.prepare(fetched)?;
        self.offer(candidate, Some(record), yes).await
    }
}

/// `lanting pack list`: each installed pack, its version, where it came
/// from, its signature and whether a newer release is out.
pub async fn list(
    machine: &Machine,
    http: &reqwest::Client,
    github: &Github,
) -> anyhow::Result<()> {
    let entries = machine.records()?;
    if entries.is_empty() {
        println!(
            "No pack is installed (no record in {}).",
            machine.registry().display()
        );
        return Ok(());
    }
    let looked = look(http, github, &entries).await;
    let mut rows = vec![
        ["pack", "version", "from", "signature", "newer release"]
            .map(str::to_string)
            .to_vec(),
    ];
    for (entry, looked) in entries.iter().zip(&looked) {
        let (from, signature) = match &entry.record {
            Ok(record) => (
                match &record.source {
                    PackSource::Release { repository, .. } => repository.clone(),
                    PackSource::File { path } => format!("file {path}"),
                },
                match &record.signature {
                    Signature::Verified { key_id } => format!("verified (key {key_id})"),
                    Signature::Unsigned => "unsigned".to_string(),
                },
            ),
            Err(_) => ("-".to_string(), "-".to_string()),
        };
        let newer = match &looked.latest {
            Latest::FromFile => "not looked for: installed from a file".to_string(),
            Latest::Current(_) => "none".to_string(),
            Latest::Newer(tag) => format!("{tag}: sudo lanting pack update {}", entry.name),
            Latest::NoRelease => "none: no release".to_string(),
            Latest::Unknown(why) => format!("unknown: {why}"),
        };
        rows.push(vec![
            entry.name.clone(),
            looked.version.clone().unwrap_or_else(|| "-".to_string()),
            from,
            signature,
            newer,
        ]);
    }
    print!("{}", table(&rows));
    Ok(())
}

/// `lanting pack remove`: run the pack's uninstaller, then delete its
/// record, the mounts it alone installed and its files. Refused while
/// another pack has a mount this one installed.
pub async fn remove(machine: &Machine, name: &str, yes: bool) -> anyhow::Result<()> {
    machine.need_root("lanting pack remove")?;
    let name = machine.short_name(name)?;
    let _lock = machine.lock()?;
    let record = machine.record(&name)?.ok_or_else(|| {
        anyhow!(
            "{name} is not installed (there is no {})",
            machine.record_path(&name).display()
        )
    })?;
    let mut others = Vec::new();
    for entry in machine.records()? {
        if entry.name == name {
            continue;
        }
        match entry.record {
            Ok(other) => others.push(other),
            Err(why) => bail!(
                "the record of {} cannot be read ({why}), and it may have the mounts of {name}: \
                 fix it or remove it first",
                entry.name
            ),
        }
    }
    // Another pack whose mount is one this one installed, or within it,
    // sees what this one installed: this one goes after it. One whose
    // mount holds this one's does not stop it (the two would wait for each
    // other); the mount is left then ([`InstalledPack::removable_mounts`]).
    for path in &record.owned_mounts {
        for other in &others {
            if let Some(theirs) = other
                .manifest
                .mounts
                .iter()
                .find(|m| Path::new(&m.path).starts_with(path))
            {
                let other = &other.manifest.name;
                let how = if theirs.path == *path {
                    format!("{path} too")
                } else {
                    format!("{}, within {path}", theirs.path)
                };
                bail!("{other} has {how}, which {name} installed: remove {other} first");
            }
        }
    }
    let mounts = record.removable_mounts(&others);
    let files = machine.files_of(&name);
    println!("{name} {}:", record.manifest.version);
    if let Some(uninstaller) = &record.manifest.uninstaller {
        println!("  Runs as root: {uninstaller}, from {}", files.display());
    }
    if !mounts.is_empty() {
        println!("  Deletes: {}", mounts.join(", "));
    }
    println!(
        "  Deletes: {} and {}",
        files.display(),
        machine.record_path(&name).display()
    );
    println!(
        "  Stays: the system packages its installer added (apt's and the like), which other \
         programs may use: remove them yourself if nothing needs them"
    );
    confirm(&format!("Remove {name}?"), yes)?;
    let _interrupt = Interrupt::hold();
    if let Some(uninstaller) = &record.manifest.uninstaller {
        if !files.is_dir() {
            bail!(
                "its files are not in {}, so its uninstaller cannot run: install it again, then \
                 remove it",
                files.display()
            );
        }
        machine
            .run_script(&files, uninstaller, "uninstaller")
            .with_context(|| {
                format!(
                    "{name} is not removed: its record and its files are as they were; what its \
                     uninstaller changed before it ended is not undone"
                )
            })?;
    }
    let path = machine.record_path(&name);
    std::fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
    let mut details = audited(&record);
    details["removed_by"] = invoker().into();
    machine.note("pack.removed", details).await;
    for mount in &mounts {
        machine.delete_mount(mount)?;
    }
    if let Err(e) = std::fs::remove_dir_all(&files)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        return Err(e).with_context(|| format!("removing {}", files.display()));
    }
    println!(
        "Removed {name}. The system packages its installer added stay: remove them yourself if \
         nothing needs them."
    );
    // A signal once its uninstaller had run: the removal is finished, as
    // its record would name what the uninstaller took away.
    if let Some(signal) = Interrupt::caught() {
        bail!(
            "{name} is removed; a signal arrived ({}) once its uninstaller had run, so the \
             removal was finished",
            signal_name(signal)
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;

    const SIGNED: &[u8] = include_bytes!("../tests/fixtures/packs/lanting-pack-demo-0.1.0.tar.gz");
    const SIGNATURE: &str =
        include_str!("../tests/fixtures/packs/lanting-pack-demo-0.1.0.tar.gz.minisig");
    const MANIFEST: &str = include_str!("../tests/fixtures/packs/demo/pack.toml");
    const SETUP: &str = include_str!("../tests/fixtures/packs/demo/setup.sh");
    const UNINSTALL: &str = include_str!("../tests/fixtures/packs/demo/uninstall.sh");
    const SKILL: &str = include_str!("../tests/fixtures/packs/demo/SKILL.md");

    /// A machine in `dir`, which takes the demo pack by name, from
    /// `amplimit/lanting-pack-demo`, and trusts the tests' key.
    fn machine_in(dir: &Path) -> Machine {
        Machine {
            root: dir.to_path_buf(),
            as_root: false,
            env: vec![("PACK_TEST_ROOT".into(), dir.display().to_string())],
            script_timeout: SCRIPT_TIMEOUT,
            cgroups: PathBuf::from(CGROUPS),
            keys: vec![signature::TEST_KEY.to_string()],
            official: vec![("demo".into(), "amplimit/lanting-pack-demo".into())],
            lanting: "0.4.3".into(),
            audit: AuditLog::At(dir.join("lanting.db")),
        }
    }

    /// A `.tar.gz` of `entries`: paths, bodies and modes, regular files;
    /// a path ending in `/` is a directory.
    fn archive(entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let gz = flate2::write::GzEncoder::new(&mut out, flate2::Compression::fast());
            let mut tar = tar::Builder::new(gz);
            for (path, body, mode) in entries {
                let mut header = tar::Header::new_gnu();
                if path.ends_with('/') {
                    header.set_entry_type(tar::EntryType::Directory);
                    header.set_size(0);
                } else {
                    header.set_entry_type(tar::EntryType::Regular);
                    header.set_size(body.len() as u64);
                }
                header.set_mode(*mode);
                let name = path.as_bytes();
                header.as_old_mut().name[..name.len()].copy_from_slice(name);
                header.set_cksum();
                tar.append(&header, *body).unwrap();
            }
            tar.into_inner().unwrap().finish().unwrap();
        }
        out
    }

    /// The demo pack at `version`, `extra` added to its manifest.
    fn demo(version: &str, extra: &str) -> Vec<u8> {
        let manifest = format!(
            "{}{extra}",
            MANIFEST.replace("version = \"0.1.0\"", &format!("version = \"{version}\""))
        );
        archive(&[
            ("pack.toml", manifest.as_bytes(), 0o644),
            ("setup.sh", SETUP.as_bytes(), 0o755),
            ("uninstall.sh", UNINSTALL.as_bytes(), 0o644),
            ("SKILL.md", SKILL.as_bytes(), 0o644),
        ])
    }

    /// `bytes` written to `name` in `dir`; its path.
    fn file(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    fn offline() -> (reqwest::Client, Github) {
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let github = Github {
            api: "http://127.0.0.1:9".into(),
            downloads: "http://127.0.0.1:9".into(),
        };
        (http, github)
    }

    fn log(dir: &Path) -> String {
        std::fs::read_to_string(dir.join("lanting-pack-demo.log")).unwrap_or_default()
    }

    async fn install_file(machine: &Machine, path: &Path, unsigned_ok: bool) -> anyhow::Result<()> {
        let (http, github) = offline();
        install(
            machine,
            &http,
            &github,
            path.to_str().unwrap(),
            unsigned_ok,
            true,
        )
        .await
    }

    #[test]
    fn the_signed_fixture_is_the_demo_pack_s_files() {
        let dir = tempfile::tempdir().unwrap();
        unpack(SIGNED, dir.path()).unwrap();
        for (name, text) in [
            ("pack.toml", MANIFEST),
            ("setup.sh", SETUP),
            ("uninstall.sh", UNINSTALL),
            ("SKILL.md", SKILL),
        ] {
            assert_eq!(
                std::fs::read_to_string(dir.path().join(name)).unwrap(),
                text,
                "{name}"
            );
        }
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |name: &str| {
            std::fs::metadata(dir.path().join(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(mode("setup.sh"), 0o755);
        assert_eq!(mode("pack.toml"), 0o644);
    }

    #[tokio::test]
    async fn a_signed_pack_is_installed_from_a_file_and_recorded() {
        let host = tempfile::tempdir().unwrap();
        let machine = machine_in(host.path());
        let files = tempfile::tempdir().unwrap();
        let path = file(files.path(), "lanting-pack-demo-0.1.0.tar.gz", SIGNED);
        file(
            files.path(),
            "lanting-pack-demo-0.1.0.tar.gz.minisig",
            SIGNATURE.as_bytes(),
        );
        file(
            files.path(),
            "lanting-pack-demo-0.1.0.tar.gz.sha256",
            format!(
                "{}  lanting-pack-demo-0.1.0.tar.gz\n",
                download::sha256_hex(SIGNED)
            )
            .as_bytes(),
        );
        install_file(&machine, &path, false).await.unwrap();

        let record = machine.record("demo").unwrap().expect("recorded");
        assert_eq!(record.manifest.version, "0.1.0");
        assert_eq!(
            record.signature,
            Signature::Verified {
                key_id: signature::TEST_KEY_ID.into()
            }
        );
        assert_eq!(
            record.source,
            PackSource::File {
                path: path.to_str().unwrap().into()
            }
        );
        assert_eq!(record.sha256, download::sha256_hex(SIGNED));
        assert_eq!(record.owned_mounts, ["/opt/lanting/demo"]);
        assert!(!record.installed_by.is_empty());
        assert_eq!(log(host.path()), "installed 0.1.0\n");
        assert!(machine.files_of("demo").join("pack.toml").is_file());
        assert!(host.path().join("opt/lanting/demo/settings.conf").is_file());

        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(machine.record_path("demo"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o644);
        let mode = std::fs::metadata(machine.registry())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o777,
            0o755,
            "only root writes the records' directory"
        );
        let text = std::fs::read_to_string(machine.record_path("demo")).unwrap();
        assert!(text.starts_with("# The record of the pack demo"), "{text}");
        let leftovers: Vec<_> = std::fs::read_dir(machine.files())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n != LOCK_FILE)
            .collect();
        assert_eq!(leftovers, ["demo"], "no stage left behind");

        // A checksum beside it that is not the file's: refused.
        let other = tempfile::tempdir().unwrap();
        let path = file(other.path(), "demo.tar.gz", &demo("0.2.0", ""));
        file(other.path(), "demo.tar.gz.sha256", b"00  demo.tar.gz\n");
        let err = install_file(&machine, &path, true).await.unwrap_err();
        assert!(err.to_string().contains("checksum"), "{err}");
    }

    #[tokio::test]
    async fn a_pack_not_verified_needs_the_flag_and_is_recorded_unsigned() {
        let host = tempfile::tempdir().unwrap();
        let mut machine = machine_in(host.path());
        let files = tempfile::tempdir().unwrap();
        let path = file(files.path(), "demo.tar.gz", &demo("0.1.0", ""));
        let err = install_file(&machine, &path, false).await.unwrap_err();
        assert!(
            err.to_string().contains("no signature") && err.to_string().contains("--unsigned-ok"),
            "{err}"
        );
        assert!(machine.record("demo").unwrap().is_none());
        assert!(!machine.files_of("demo").exists());
        assert_eq!(log(host.path()), "", "nothing ran");

        // Signed, but with no key to verify it: Lanting's case until its
        // release key is made.
        machine.keys.clear();
        let signed = file(files.path(), "signed.tar.gz", SIGNED);
        file(files.path(), "signed.tar.gz.minisig", SIGNATURE.as_bytes());
        let err = install_file(&machine, &signed, false).await.unwrap_err();
        assert!(err.to_string().contains("no release key yet"), "{err}");

        // Refused before anything of it is unpacked or parsed: not even an
        // archive.
        let junk = file(files.path(), "junk.tar.gz", b"not a pack");
        let err = install_file(&machine, &junk, false).await.unwrap_err();
        assert!(err.to_string().contains("--unsigned-ok"), "{err:#}");
        let err = install_file(&machine, &junk, true).await.unwrap_err();
        assert!(
            format!("{err:#}").contains("reading the archive"),
            "{err:#}"
        );

        install_file(&machine, &path, true).await.unwrap();
        let record = machine.record("demo").unwrap().unwrap();
        assert_eq!(record.signature, Signature::Unsigned);
    }

    #[tokio::test]
    async fn a_pack_verified_is_not_replaced_by_one_that_is_not() {
        let host = tempfile::tempdir().unwrap();
        let machine = machine_in(host.path());
        let files = tempfile::tempdir().unwrap();
        let signed = file(files.path(), "demo-0.1.0.tar.gz", SIGNED);
        file(
            files.path(),
            "demo-0.1.0.tar.gz.minisig",
            SIGNATURE.as_bytes(),
        );
        install_file(&machine, &signed, false).await.unwrap();
        let newer = file(files.path(), "demo-0.2.0.tar.gz", &demo("0.2.0", ""));
        let err = install_file(&machine, &newer, true).await.unwrap_err();
        assert!(
            err.to_string().contains("its signature verified (key")
                && err.to_string().contains("--unsigned-ok or not"),
            "{err}"
        );
        let record = machine.record("demo").unwrap().unwrap();
        assert_eq!(record.manifest.version, "0.1.0");
        assert_eq!(
            log(host.path()),
            "installed 0.1.0\n",
            "no installer of 0.2.0 ran"
        );
    }

    #[tokio::test]
    async fn a_checksum_or_signature_beside_a_file_is_read_as_a_regular_file_only() {
        let host = tempfile::tempdir().unwrap();
        let machine = machine_in(host.path());
        let files = tempfile::tempdir().unwrap();
        let path = file(files.path(), "demo.tar.gz", SIGNED);
        let real = file(files.path(), "real.minisig", SIGNATURE.as_bytes());
        std::os::unix::fs::symlink(&real, files.path().join("demo.tar.gz.minisig")).unwrap();
        let err = install_file(&machine, &path, true).await.unwrap_err();
        assert!(
            format!("{err:#}").contains("demo.tar.gz.minisig"),
            "{err:#}"
        );
        std::fs::remove_file(files.path().join("demo.tar.gz.minisig")).unwrap();
        file(
            files.path(),
            "demo.tar.gz.sha256",
            "0".repeat(MAX_SIDE_BYTES as usize + 1).as_bytes(),
        );
        let err = install_file(&machine, &path, true).await.unwrap_err();
        assert!(format!("{err:#}").contains("larger than"), "{err:#}");
        assert!(machine.record("demo").unwrap().is_none());
    }

    #[tokio::test]
    async fn a_file_that_is_not_the_one_signed_is_refused_even_with_the_flag() {
        let host = tempfile::tempdir().unwrap();
        let machine = machine_in(host.path());
        let files = tempfile::tempdir().unwrap();
        let path = file(files.path(), "demo.tar.gz", &demo("0.1.0", ""));
        file(files.path(), "demo.tar.gz.minisig", SIGNATURE.as_bytes());
        let err = install_file(&machine, &path, true).await.unwrap_err();
        assert!(err.to_string().contains("does not verify"), "{err}");
        assert!(machine.record("demo").unwrap().is_none());
    }

    #[test]
    fn an_archive_holds_only_directories_and_regular_files_within_it() {
        let refused = |entries: Vec<u8>, says: &str| {
            let dir = tempfile::tempdir().unwrap();
            let err = unpack(&entries, dir.path()).unwrap_err();
            assert!(format!("{err:#}").contains(says), "{err:#}, not {says}");
        };
        let manifest = MANIFEST.as_bytes();
        refused(
            archive(&[("pack.toml", manifest, 0o644), ("../evil", b"x", 0o644)]),
            "leads out of it",
        );
        refused(
            archive(&[("pack.toml", manifest, 0o644), ("/etc/evil", b"x", 0o644)]),
            "absolute path",
        );
        refused(
            archive(&[
                ("pack.toml", manifest, 0o644),
                ("a/../../evil", b"x", 0o644),
            ]),
            "leads out of it",
        );
        refused(archive(&[("setup.sh", b"x", 0o755)]), "no pack.toml");
        refused(
            archive(&[("a/pack.toml", manifest, 0o644), ("b/x", b"x", 0o644)]),
            "no pack.toml",
        );
        refused(
            archive(&[
                ("pack.toml", manifest, 0o644),
                ("pack.toml", manifest, 0o644),
            ]),
            "twice",
        );
        for kind in [
            tar::EntryType::Symlink,
            tar::EntryType::Link,
            tar::EntryType::Char,
            tar::EntryType::Block,
            tar::EntryType::Fifo,
        ] {
            let mut out = Vec::new();
            {
                let gz = flate2::write::GzEncoder::new(&mut out, flate2::Compression::fast());
                let mut tar = tar::Builder::new(gz);
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(tar::EntryType::Regular);
                header.set_size(manifest.len() as u64);
                header.set_path("pack.toml").unwrap();
                header.set_mode(0o644);
                header.set_cksum();
                tar.append(&header, manifest).unwrap();
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(kind);
                header.set_size(0);
                header.set_path("SKILL.md").unwrap();
                header.set_link_name("/etc/passwd").unwrap();
                header.set_mode(0o644);
                header.set_cksum();
                tar.append(&header, &[][..]).unwrap();
                tar.into_inner().unwrap().finish().unwrap();
            }
            refused(out, "no links or devices");
        }

        // One top directory is left out; modes are 0755 or 0644 only.
        let dir = tempfile::tempdir().unwrap();
        unpack(
            &archive(&[
                ("demo-0.1.0/", b"", 0o755),
                ("demo-0.1.0/pack.toml", manifest, 0o4777),
                ("demo-0.1.0/bin/tool", b"x", 0o6755),
                ("./demo-0.1.0/doc/a.md", b"x", 0o600),
            ]),
            dir.path(),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |name: &str| {
            std::fs::metadata(dir.path().join(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777
        };
        assert_eq!(mode("pack.toml"), 0o755);
        assert_eq!(mode("bin/tool"), 0o755);
        assert_eq!(mode("doc/a.md"), 0o644);
    }

    #[tokio::test]
    async fn a_pack_s_manifest_and_contents_are_checked() {
        let host = tempfile::tempdir().unwrap();
        let mut machine = machine_in(host.path());
        let files = tempfile::tempdir().unwrap();
        let refused = async |machine: &Machine, bytes: Vec<u8>, says: &str| {
            let path = file(files.path(), "demo.tar.gz", &bytes);
            let err = install_file(machine, &path, true).await.unwrap_err();
            assert!(format!("{err:#}").contains(says), "{err:#}, not {says}");
            assert!(machine.record("demo").unwrap().is_none());
        };
        refused(&machine, demo("0.1.0", "[seccomp]\n"), "syscall blocklist").await;
        let no_setup = archive(&[
            ("pack.toml", MANIFEST.as_bytes(), 0o644),
            ("uninstall.sh", UNINSTALL.as_bytes(), 0o644),
            ("SKILL.md", SKILL.as_bytes(), 0o644),
        ]);
        refused(&machine, no_setup, "installer setup.sh is not a file").await;
        let no_skill = archive(&[
            ("pack.toml", MANIFEST.as_bytes(), 0o644),
            ("setup.sh", SETUP.as_bytes(), 0o755),
            ("uninstall.sh", UNINSTALL.as_bytes(), 0o644),
            ("SKILL.md/", b"", 0o755),
        ]);
        refused(&machine, no_skill, "not a SKILL.md").await;
        machine.lanting = "0.3.9".into();
        refused(
            &machine,
            demo("0.1.0", ""),
            "needs Lanting 0.4.0 or later, and this is 0.3.9",
        )
        .await;
        assert_eq!(log(host.path()), "", "no installer ran");
    }

    #[tokio::test]
    async fn an_installed_pack_is_updated_from_a_newer_file_keeping_its_settings() {
        let host = tempfile::tempdir().unwrap();
        let machine = machine_in(host.path());
        let files = tempfile::tempdir().unwrap();
        let first = file(files.path(), "demo-0.1.0.tar.gz", &demo("0.1.0", ""));
        install_file(&machine, &first, true).await.unwrap();
        let settings = host.path().join("opt/lanting/demo/settings.conf");
        std::fs::write(&settings, "level=5\n").unwrap();

        let second = file(files.path(), "demo-0.2.0.tar.gz", &demo("0.2.0", ""));
        install_file(&machine, &second, true).await.unwrap();
        let record = machine.record("demo").unwrap().unwrap();
        assert_eq!(record.manifest.version, "0.2.0");
        assert_eq!(record.owned_mounts, ["/opt/lanting/demo"], "still its own");
        assert_eq!(std::fs::read_to_string(&settings).unwrap(), "level=5\n");
        assert_eq!(
            std::fs::read_to_string(host.path().join("opt/lanting/demo/VERSION")).unwrap(),
            "0.2.0\n"
        );
        let unpacked = std::fs::read_to_string(machine.files_of("demo").join("pack.toml")).unwrap();
        assert!(unpacked.contains("version = \"0.2.0\""));
        assert_eq!(log(host.path()), "installed 0.1.0\ninstalled 0.2.0\n");

        let err = install_file(&machine, &second, true).await.unwrap_err();
        assert!(err.to_string().contains("installed already"), "{err}");
        let err = install_file(&machine, &first, true).await.unwrap_err();
        assert!(err.to_string().contains("newer than 0.1.0"), "{err}");
    }

    #[tokio::test]
    async fn what_lanting_pack_changes_is_in_the_gateway_s_audit_log() {
        let host = tempfile::tempdir().unwrap();
        let machine = machine_in(host.path());
        let files = tempfile::tempdir().unwrap();
        let first = file(files.path(), "demo-0.1.0.tar.gz", &demo("0.1.0", ""));
        install_file(&machine, &first, true).await.unwrap();
        let second = file(files.path(), "demo-0.2.0.tar.gz", &demo("0.2.0", ""));
        install_file(&machine, &second, true).await.unwrap();
        // Refused, so nothing changed: nothing recorded.
        install_file(&machine, &second, true).await.unwrap_err();
        let updated = machine.record("demo").unwrap().unwrap();
        remove(&machine, "demo", true).await.unwrap();

        let pool = lanting_db::connect(host.path().join("lanting.db"))
            .await
            .unwrap();
        let host_user = lanting_db::repo::users::ensure_default(&pool)
            .await
            .unwrap();
        let events = lanting_db::repo::audit::list(
            &pool,
            lanting_db::repo::audit::ListFilter {
                actions: &["pack."],
                limit: 10,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(events.len(), 3, "{events:?}");
        let of = |action: &str| {
            events
                .iter()
                .find(|event| event.action == action)
                .unwrap_or_else(|| panic!("{action}: {events:?}"))
        };
        for event in &events {
            assert_eq!(event.user_id, host_user.id, "the host's");
            assert!(event.team_id.is_none() && event.agent_id.is_none());
            assert_eq!(event.details["pack"], "demo");
            assert_eq!(event.details["on_host"], true);
            assert_eq!(event.details["installed_by"], updated.installed_by.as_str());
            assert_eq!(event.details["signature"]["kind"], "unsigned");
            assert_eq!(event.details["source"]["kind"], "file");
        }
        let installed = of("pack.installed");
        assert_eq!(installed.details["version"], "0.1.0");
        assert!(installed.details.get("from").is_none());
        let update = of("pack.updated");
        assert_eq!(update.details["version"], "0.2.0");
        assert_eq!(update.details["from"], "0.1.0");
        assert_eq!(update.details["sha256"], updated.sha256.as_str());
        assert_ne!(installed.details["sha256"], update.details["sha256"]);
        let removed = of("pack.removed");
        assert_eq!(removed.details["version"], "0.2.0");
        assert_eq!(removed.details["sha256"], updated.sha256.as_str());
        assert_eq!(removed.details["removed_by"], invoker());
    }

    #[tokio::test]
    async fn an_installer_that_fails_leaves_the_pack_as_it_was() {
        let host = tempfile::tempdir().unwrap();
        let mut machine = machine_in(host.path());
        let files = tempfile::tempdir().unwrap();
        let first = file(files.path(), "demo-0.1.0.tar.gz", &demo("0.1.0", ""));

        // First installed: nothing left of it, its directory removed.
        machine.env.push(("DEMO_FAIL".into(), "1".into()));
        let err = install_file(&machine, &first, true).await.unwrap_err();
        assert!(format!("{err:#}").contains("not installed"), "{err:#}");
        assert!(machine.record("demo").unwrap().is_none());
        assert!(!machine.files_of("demo").exists());
        assert!(!host.path().join("opt/lanting/demo").exists());

        machine.env.pop();
        install_file(&machine, &first, true).await.unwrap();
        let settings = host.path().join("opt/lanting/demo/settings.conf");
        std::fs::write(&settings, "level=7\n").unwrap();

        // Updated: the files of 0.1.0 back, the record and settings kept.
        machine.env.push(("DEMO_FAIL".into(), "1".into()));
        let second = file(files.path(), "demo-0.2.0.tar.gz", &demo("0.2.0", ""));
        let err = install_file(&machine, &second, true).await.unwrap_err();
        assert!(format!("{err:#}").contains("not updated"), "{err:#}");
        let record = machine.record("demo").unwrap().unwrap();
        assert_eq!(record.manifest.version, "0.1.0");
        let unpacked = std::fs::read_to_string(machine.files_of("demo").join("pack.toml")).unwrap();
        assert!(unpacked.contains("version = \"0.1.0\""));
        assert_eq!(std::fs::read_to_string(&settings).unwrap(), "level=7\n");
        assert!(
            host.path().join("opt/lanting/demo").is_dir(),
            "not removed: it was there"
        );
    }

    #[tokio::test]
    async fn removing_a_pack_runs_its_uninstaller_and_deletes_what_it_alone_installed() {
        let host = tempfile::tempdir().unwrap();
        let machine = machine_in(host.path());
        let files = tempfile::tempdir().unwrap();
        let path = file(files.path(), "demo.tar.gz", &demo("0.1.0", ""));
        install_file(&machine, &path, true).await.unwrap();

        // Another pack has the demo's mount: the demo is not removed first.
        let other_manifest = "name = \"other\"\nversion = \"1.0.0\"\nlanting = \"0.4.0\"\n\
                              description = { en = \"Another.\" }\n\
                              [[mounts]]\npath = \"/opt/lanting/demo\"\n";
        let other = file(
            files.path(),
            "other.tar.gz",
            &archive(&[("pack.toml", other_manifest.as_bytes(), 0o644)]),
        );
        install_file(&machine, &other, true).await.unwrap();
        assert!(
            machine
                .record("other")
                .unwrap()
                .unwrap()
                .owned_mounts
                .is_empty(),
            "the demo's, not the other's"
        );
        let err = remove(&machine, "demo", true).await.unwrap_err();
        assert!(
            err.to_string().contains("other has /opt/lanting/demo too"),
            "{err}"
        );
        assert!(machine.record("demo").unwrap().is_some());

        remove(&machine, "other", true).await.unwrap();
        assert!(
            host.path().join("opt/lanting/demo").is_dir(),
            "not the other's"
        );

        // One with a mount within the demo's: the demo is not removed first;
        // that one is, its mount left, as it is within the demo's.
        let inner_manifest = "name = \"inner\"\nversion = \"1.0.0\"\nlanting = \"0.4.0\"\n\
                              description = { en = \"Within.\" }\n\
                              [[mounts]]\npath = \"/opt/lanting/demo/inner\"\n";
        let inner = file(
            files.path(),
            "inner.tar.gz",
            &archive(&[("pack.toml", inner_manifest.as_bytes(), 0o644)]),
        );
        install_file(&machine, &inner, true).await.unwrap();
        let err = remove(&machine, "demo", true).await.unwrap_err();
        assert!(
            err.to_string().contains(
                "inner has /opt/lanting/demo/inner, within /opt/lanting/demo, which demo installed"
            ),
            "{err}"
        );
        std::fs::create_dir(host.path().join("opt/lanting/demo/inner")).unwrap();
        remove(&machine, "inner", true).await.unwrap();
        assert!(
            host.path().join("opt/lanting/demo/inner").is_dir(),
            "within the demo's: not deleted with the inner pack"
        );
        remove(&machine, "lanting-pack-demo", true).await.unwrap();
        assert_eq!(log(host.path()), "installed 0.1.0\nremoved\n");
        assert!(machine.record("demo").unwrap().is_none());
        assert!(!machine.files_of("demo").exists());
        assert!(!host.path().join("opt/lanting/demo").exists());
        let err = remove(&machine, "demo", true).await.unwrap_err();
        assert!(err.to_string().contains("not installed"), "{err}");
    }

    #[tokio::test]
    async fn a_record_that_cannot_be_written_leaves_the_pack_as_it_was() {
        let host = tempfile::tempdir().unwrap();
        let machine = machine_in(host.path());
        let files = tempfile::tempdir().unwrap();
        let first = file(files.path(), "demo-0.1.0.tar.gz", &demo("0.1.0", ""));

        // First installed: its files and the directory its installer made
        // removed, as no record says they are there.
        let in_the_way = machine.registry().join(".demo.toml.part");
        std::fs::create_dir_all(&in_the_way).unwrap();
        let err = install_file(&machine, &first, true).await.unwrap_err();
        let said = format!("{err:#}");
        assert!(
            said.contains("record could not be written") && said.contains("not installed"),
            "{said}"
        );
        assert!(!machine.files_of("demo").exists());
        assert!(!host.path().join("opt/lanting/demo").exists());
        std::fs::remove_dir(&in_the_way).unwrap();

        install_file(&machine, &first, true).await.unwrap();
        let settings = host.path().join("opt/lanting/demo/settings.conf");
        std::fs::write(&settings, "level=6\n").unwrap();

        // Updated: the files of 0.1.0 back, as its record says.
        std::fs::create_dir(&in_the_way).unwrap();
        let second = file(files.path(), "demo-0.2.0.tar.gz", &demo("0.2.0", ""));
        let err = install_file(&machine, &second, true).await.unwrap_err();
        let said = format!("{err:#}");
        assert!(
            said.contains("record could not be written") && said.contains("not updated"),
            "{said}"
        );
        let record = machine.record("demo").unwrap().unwrap();
        assert_eq!(record.manifest.version, "0.1.0");
        let unpacked = std::fs::read_to_string(machine.files_of("demo").join("pack.toml")).unwrap();
        assert!(unpacked.contains("version = \"0.1.0\""));
        assert_eq!(std::fs::read_to_string(&settings).unwrap(), "level=6\n");
        let leftovers: Vec<_> = std::fs::read_dir(machine.files())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n != LOCK_FILE)
            .collect();
        assert_eq!(leftovers, ["demo"], "no stage left behind");
    }

    #[tokio::test]
    async fn the_packs_files_are_kept_only_where_root_alone_writes() {
        use std::os::unix::fs::PermissionsExt as _;

        let host = tempfile::tempdir().unwrap();
        let machine = machine_in(host.path());
        let files = tempfile::tempdir().unwrap();
        let path = file(files.path(), "demo.tar.gz", &demo("0.1.0", ""));
        let mode = |path: &Path| {
            std::fs::symlink_metadata(path)
                .unwrap()
                .permissions()
                .mode()
                & 0o7777
        };
        let within = machine.files().parent().unwrap().to_path_buf();

        drop(machine.lock().unwrap());
        assert_eq!(mode(&within), 0o755);
        assert_eq!(mode(&machine.files()), 0o755);

        let refused = async |says: &str| {
            let err = install_file(&machine, &path, true).await.unwrap_err();
            assert!(format!("{err:#}").contains(says), "{err:#}, not {says}");
            assert!(machine.record("demo").unwrap().is_none());
            assert_eq!(log(host.path()), "", "nothing ran");
        };
        set_mode(&machine.files(), 0o775).unwrap();
        refused("writable by others than root").await;
        set_mode(&machine.files(), 0o755).unwrap();
        set_mode(&within, 0o757).unwrap();
        refused("writable by others than root").await;
        set_mode(&within, 0o755).unwrap();

        let elsewhere = tempfile::tempdir().unwrap();
        std::fs::remove_dir_all(machine.files()).unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), machine.files()).unwrap();
        refused("is a link").await;
        std::fs::remove_file(machine.files()).unwrap();
        std::fs::write(machine.files(), "x").unwrap();
        refused("not a directory").await;
        std::fs::remove_file(machine.files()).unwrap();

        install_file(&machine, &path, true).await.unwrap();
    }

    /// A pack `probe`, whose installer is `setup`.
    fn probe(setup: &str) -> Vec<u8> {
        let manifest = "name = \"probe\"\nversion = \"0.1.0\"\nlanting = \"0.4.0\"\n\
                        installer = \"setup.sh\"\ndescription = { en = \"A probe.\" }\n";
        archive(&[
            ("pack.toml", manifest.as_bytes(), 0o644),
            ("setup.sh", setup.as_bytes(), 0o755),
        ])
    }

    #[tokio::test]
    async fn an_installer_runs_with_an_environment_and_umask_of_its_own() {
        let host = tempfile::tempdir().unwrap();
        let machine = machine_in(host.path());
        let files = tempfile::tempdir().unwrap();
        let path = file(
            files.path(),
            "probe.tar.gz",
            &probe("#!/bin/sh\n{ umask; env; } > \"$PACK_TEST_ROOT/probe.txt\"\n"),
        );
        install_file(&machine, &path, true).await.unwrap();
        let seen = std::fs::read_to_string(host.path().join("probe.txt")).unwrap();
        let lines: Vec<&str> = seen.lines().collect();
        assert_eq!(lines[0], "0022", "{seen}");
        for line in [
            format!("PATH={SCRIPT_PATH}"),
            "HOME=/root".to_string(),
            "LANG=C".to_string(),
        ] {
            assert!(lines.contains(&line.as_str()), "{line} not in:\n{seen}");
        }
        assert!(
            !lines.iter().any(|line| line.starts_with("CARGO")),
            "the environment of lanting pack is not passed on:\n{seen}"
        );
    }

    #[tokio::test]
    async fn an_installer_that_runs_too_long_is_stopped_and_undone() {
        let host = tempfile::tempdir().unwrap();
        let mut machine = machine_in(host.path());
        machine.script_timeout = Duration::from_secs(1);
        let files = tempfile::tempdir().unwrap();
        let path = file(
            files.path(),
            "probe.tar.gz",
            &probe("#!/bin/sh\nsleep 60 &\nsleep 60\n"),
        );
        let started = std::time::Instant::now();
        let err = install_file(&machine, &path, true).await.unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(30));
        let said = format!("{err:#}");
        assert!(
            said.contains("did not finish in a second") && said.contains("probe is not installed"),
            "{said}"
        );
        assert!(machine.record("probe").unwrap().is_none());
        assert!(!machine.files_of("probe").exists());
        assert_eq!(shown_duration(SCRIPT_TIMEOUT), "30 minutes");
    }

    #[tokio::test]
    async fn no_process_an_installer_starts_outlives_it() {
        let host = tempfile::tempdir().unwrap();
        let machine = machine_in(host.path());
        let files = tempfile::tempdir().unwrap();
        let failing = file(
            files.path(),
            "failing.tar.gz",
            &probe("#!/bin/sh\nsleep 2 && touch \"$PACK_TEST_ROOT/late-failed\" &\nexit 1\n"),
        );
        let err = install_file(&machine, &failing, true).await.unwrap_err();
        let said = format!("{err:#}");
        assert!(
            said.contains("failed (exit status: 1)") && said.contains("probe is not installed"),
            "{said}"
        );
        let working = file(
            files.path(),
            "working.tar.gz",
            &probe("#!/bin/sh\nsleep 2 && touch \"$PACK_TEST_ROOT/late-installed\" &\nexit 0\n"),
        );
        install_file(&machine, &working, true).await.unwrap();
        assert!(machine.record("probe").unwrap().is_some());
        std::thread::sleep(Duration::from_secs(4));
        assert!(
            !host.path().join("late-failed").exists(),
            "a process of an installer that failed outlived it"
        );
        assert!(
            !host.path().join("late-installed").exists(),
            "a process of an installer that finished outlived it"
        );
    }

    #[tokio::test]
    async fn a_process_that_leaves_the_installer_s_session_is_stopped_with_it() {
        let host = tempfile::tempdir().unwrap();
        let machine = machine_in(host.path());
        match machine.make_cgroup() {
            Ok((cgroup, procs)) => {
                drop(procs);
                std::fs::remove_dir(&cgroup).unwrap();
            }
            Err(e) => {
                // Not root: scripts/pack-e2e.sh checks it, as root.
                eprintln!("skipped: no cgroup can be made here ({e:#})");
                return;
            }
        }
        let files = tempfile::tempdir().unwrap();
        let escaping = |marker: &str, code: u8| {
            probe(&format!(
                "#!/bin/sh\nsetsid -f sh -c 'sleep 2; touch \"$PACK_TEST_ROOT/{marker}\"'\nexit \
                 {code}\n"
            ))
        };
        let failing = file(
            files.path(),
            "failing.tar.gz",
            &escaping("escaped-failed", 1),
        );
        let err = install_file(&machine, &failing, true).await.unwrap_err();
        assert!(
            format!("{err:#}").contains("probe is not installed"),
            "{err:#}"
        );
        let working = file(
            files.path(),
            "working.tar.gz",
            &escaping("escaped-installed", 0),
        );
        install_file(&machine, &working, true).await.unwrap();
        std::thread::sleep(Duration::from_secs(4));
        assert!(!host.path().join("escaped-failed").exists());
        assert!(!host.path().join("escaped-installed").exists());
    }

    #[tokio::test]
    async fn what_a_run_stopped_before_it_finished_left_is_seen_to() {
        let host = tempfile::tempdir().unwrap();
        let machine = machine_in(host.path());
        let files = tempfile::tempdir().unwrap();
        let path = file(files.path(), "demo.tar.gz", &demo("0.1.0", ""));
        install_file(&machine, &path, true).await.unwrap();

        // A stage and a record not yet in place: removed.
        let stage = machine.files().join(".stage-left");
        std::fs::create_dir(&stage).unwrap();
        std::fs::write(stage.join("x"), "x").unwrap();
        let part = machine.registry().join(".demo.toml.part");
        std::fs::write(&part, "x").unwrap();
        drop(machine.lock().unwrap());
        assert!(!stage.exists());
        assert!(!part.exists());
        assert!(machine.record("demo").unwrap().is_some());

        // An update stopped before the files of the version before were
        // put back: said, with how to put them back, and refused till then.
        let stage = machine.files().join(".stage-update");
        std::fs::create_dir(&stage).unwrap();
        for entry in std::fs::read_dir(machine.files_of("demo")).unwrap() {
            let entry = entry.unwrap();
            std::fs::copy(entry.path(), stage.join(entry.file_name())).unwrap();
        }
        let manifest = machine.files_of("demo").join("pack.toml");
        let newer = std::fs::read_to_string(&manifest)
            .unwrap()
            .replace("version = \"0.1.0\"", "version = \"0.2.0\"");
        std::fs::write(&manifest, newer).unwrap();
        let said = format!("{:#}", machine.lock().unwrap_err());
        assert!(
            said.contains("holds demo 0.1.0, the version its record names")
                && said.contains("holds 0.2.0: an update of demo was stopped")
                && said.contains("sudo mv -T"),
            "{said}"
        );
        assert!(stage.is_dir(), "kept");
        let err = remove(&machine, "demo", true).await.unwrap_err();
        assert!(err.to_string().contains("an update of demo"), "{err}");
        assert!(machine.record("demo").unwrap().is_some());

        std::fs::remove_dir_all(machine.files_of("demo")).unwrap();
        std::fs::rename(&stage, machine.files_of("demo")).unwrap();
        drop(machine.lock().unwrap());

        // A stage of a pack whose record cannot be read: kept, said and
        // refused, as it may hold the only good version.
        let stage = machine.files().join(".stage-unread");
        std::fs::create_dir(&stage).unwrap();
        for entry in std::fs::read_dir(machine.files_of("demo")).unwrap() {
            let entry = entry.unwrap();
            std::fs::copy(entry.path(), stage.join(entry.file_name())).unwrap();
        }
        let record = std::fs::read(machine.record_path("demo")).unwrap();
        std::fs::write(machine.record_path("demo"), "format = 1\n").unwrap();
        let said = format!("{:#}", machine.lock().unwrap_err());
        assert!(
            said.contains("the record of demo cannot be read")
                && said.contains("it may hold the only good version of demo, so it is kept"),
            "{said}"
        );
        assert!(stage.is_dir(), "kept");
        std::fs::write(machine.record_path("demo"), record).unwrap();
        drop(machine.lock().unwrap());
        assert!(!stage.exists(), "removed once the record reads");
        remove(&machine, "demo", true).await.unwrap();
    }

    #[test]
    fn a_cgroup_of_a_run_that_is_gone_is_refused_while_processes_are_in_it() {
        let host = tempfile::tempdir().unwrap();
        let mut machine = machine_in(host.path());
        let cgroups = tempfile::tempdir().unwrap();
        machine.cgroups = cgroups.path().to_path_buf();

        let me = std::process::id();
        let start = process_start(me).expect("this process's start time");
        assert_eq!(
            cgroup_maker(&format!("lanting-pack-{me}-{start}-3")),
            Some((me, start))
        );
        assert_eq!(cgroup_maker("lanting-pack-12-34"), None);
        assert_eq!(cgroup_maker("lanting-pack-12-34-5-6"), None);
        assert_eq!(cgroup_maker("system.slice"), None);

        // This run's own, with a process in it: left alone.
        let own = cgroups.path().join(format!("lanting-pack-{me}-{start}-0"));
        std::fs::create_dir(&own).unwrap();
        std::fs::write(own.join("cgroup.procs"), "4242\n").unwrap();
        drop(machine.lock().unwrap());
        assert!(own.is_dir());

        // Of a run with this pid that started at another time, so is gone:
        // refused while a process is in it, named with the ways on.
        let gone = cgroups
            .path()
            .join(format!("lanting-pack-{me}-{}-0", start + 1));
        std::fs::create_dir(&gone).unwrap();
        std::fs::write(gone.join("cgroup.procs"), "4242\n").unwrap();
        let said = format!("{:#}", machine.lock().unwrap_err());
        assert!(
            said.contains("still has pid 4242 in it")
                && said.contains("wait for it to end")
                && said.contains("/cgroup.kill)")
                && said.contains("Refusing to go on"),
            "{said}"
        );
        assert!(gone.is_dir(), "not removed while a process is in it");
        // Empty: let through (the kernel's cgroup.procs goes with the
        // directory; here it is a file, so the directory stays).
        std::fs::write(gone.join("cgroup.procs"), "").unwrap();
        drop(machine.lock().unwrap());
    }

    #[test]
    fn a_mount_is_deleted_without_following_a_link() {
        let host = tempfile::tempdir().unwrap();
        let machine = machine_in(host.path());
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("keep"), "x").unwrap();
        std::fs::create_dir_all(host.path().join("opt/lanting")).unwrap();
        std::os::unix::fs::symlink(outside.path(), host.path().join("opt/lanting/link")).unwrap();
        machine.delete_mount("/opt/lanting/link").unwrap();
        assert!(!host.path().join("opt/lanting/link").exists());
        assert!(
            outside.path().join("keep").exists(),
            "not what it points at"
        );

        std::fs::create_dir(host.path().join("usr")).unwrap();
        std::os::unix::fs::symlink(outside.path(), host.path().join("usr/share")).unwrap();
        std::fs::create_dir(outside.path().join("lanting")).unwrap();
        let err = machine
            .delete_mount("/usr/share/lanting/x")
            .unwrap_err()
            .to_string();
        assert!(err.contains("is a link"), "{err}");
        machine.delete_mount("/opt/lanting/none").unwrap();
    }

    #[test]
    fn a_settings_file_is_read_and_written_without_following_a_link() {
        let host = tempfile::tempdir().unwrap();
        let dir = host.path().join("opt/lanting/demo");
        std::fs::create_dir_all(&dir).unwrap();
        let file = "/opt/lanting/demo/settings.conf";
        assert_eq!(read_without_links(host.path(), file).unwrap(), None);
        write_without_links(host.path(), file, b"level=3\n", false).unwrap();
        assert_eq!(
            read_without_links(host.path(), file).unwrap().as_deref(),
            Some(&b"level=3\n"[..])
        );

        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("settings.conf"), "secret").unwrap();
        std::fs::remove_file(dir.join("settings.conf")).unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("settings.conf"),
            dir.join("settings.conf"),
        )
        .unwrap();
        assert!(read_without_links(host.path(), file).is_err());
        std::fs::remove_file(dir.join("settings.conf")).unwrap();
        std::fs::remove_dir(&dir).unwrap();
        std::os::unix::fs::symlink(outside.path(), &dir).unwrap();
        assert!(read_without_links(host.path(), file).is_err());
        assert!(write_without_links(host.path(), file, b"x", false).is_err());
        assert_eq!(
            std::fs::read_to_string(outside.path().join("settings.conf")).unwrap(),
            "secret"
        );
    }

    #[test]
    fn a_pack_is_asked_for_by_name_version_or_file() {
        let host = tempfile::tempdir().unwrap();
        let machine = Machine {
            root: host.path().to_path_buf(),
            ..Machine::system()
        };
        assert_eq!(
            machine.wanted("browser").unwrap(),
            Wanted::Release {
                name: "browser".into(),
                repository: "amplimit/lanting-pack-browser".into(),
                version: None,
            }
        );
        assert_eq!(
            machine.wanted("lanting-pack-video@v0.2.1").unwrap(),
            Wanted::Release {
                name: "video".into(),
                repository: "amplimit/lanting-pack-video".into(),
                version: Some("0.2.1".into()),
            }
        );
        assert_eq!(
            machine.wanted("./x.tar.gz").unwrap(),
            Wanted::File("./x.tar.gz".into())
        );
        assert_eq!(
            machine.wanted("x.tar.gz").unwrap(),
            Wanted::File("x.tar.gz".into())
        );
        let err = machine.wanted("crypto-miner").unwrap_err().to_string();
        assert!(
            err.contains("not one of amplimit's packs (browser, video, semantic)"),
            "{err}"
        );
        assert!(machine.wanted("browser@latest").is_err());
        assert!(machine.wanted("Browser").is_err());
        assert_eq!(
            asset("amplimit/lanting-pack-browser", "0.1.0"),
            "lanting-pack-browser-0.1.0.tar.gz"
        );
    }

    #[tokio::test]
    async fn an_official_pack_is_installed_from_its_release_and_updated() {
        let host = tempfile::tempdir().unwrap();
        let machine = machine_in(host.path());
        let repo = "/amplimit/lanting-pack-demo";
        let at = |tag: &str, file: &str| format!("{repo}/releases/download/{tag}/{file}");
        let first = at("v0.1.0", "lanting-pack-demo-0.1.0.tar.gz");
        let second_bytes = demo("0.2.0", "");
        let second = at("v0.2.0", "lanting-pack-demo-0.2.0.tar.gz");
        let wrong = demo("0.3.0", "");
        let third = at("v0.3.0", "lanting-pack-demo-0.3.0.tar.gz");
        let sums =
            |bytes: &[u8]| format!("{}  x.tar.gz\n", download::sha256_hex(bytes)).into_bytes();
        let routes = |latest: &str| {
            vec![
                (
                    format!("/repos{repo}/releases/latest"),
                    200,
                    format!("{{\"tag_name\":\"{latest}\"}}").into_bytes(),
                ),
                (first.clone(), 200, SIGNED.to_vec()),
                (format!("{first}.sha256"), 200, sums(SIGNED)),
                (
                    format!("{first}.minisig"),
                    200,
                    SIGNATURE.as_bytes().to_vec(),
                ),
                (second.clone(), 200, second_bytes.clone()),
                (format!("{second}.sha256"), 200, sums(&second_bytes)),
                (third.clone(), 200, wrong.clone()),
                (format!("{third}.sha256"), 200, sums(b"other")),
            ]
        };
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let base = download::serve(routes("v0.1.0")).await;
        let github = Github {
            api: base.clone(),
            downloads: base,
        };
        install(&machine, &http, &github, "demo", false, true)
            .await
            .unwrap();
        let record = machine.record("demo").unwrap().unwrap();
        assert_eq!(
            record.source,
            PackSource::Release {
                repository: "amplimit/lanting-pack-demo".into(),
                tag: "v0.1.0".into()
            }
        );
        assert_eq!(
            record.signature,
            Signature::Verified {
                key_id: signature::TEST_KEY_ID.into()
            }
        );
        let looked = installed(&machine, &http, &github).await.unwrap();
        assert_eq!(looked[0].latest, Latest::Current("v0.1.0".into()));

        // A newer release, not signed: refused, the flag or not, while
        // Lanting has a key to verify releases with.
        let base = download::serve(routes("v0.2.0")).await;
        let github = Github {
            api: base.clone(),
            downloads: base,
        };
        let looked = installed(&machine, &http, &github).await.unwrap();
        assert_eq!(
            looked,
            [Looked {
                name: "demo".into(),
                repository: Some("amplimit/lanting-pack-demo".into()),
                version: Some("0.1.0".into()),
                latest: Latest::Newer("v0.2.0".into()),
            }]
        );
        for unsigned_ok in [false, true] {
            let err = update(&machine, &http, &github, None, unsigned_ok, true)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("not updated: demo"), "{err}");
            let err = install(&machine, &http, &github, "demo@0.2.0", unsigned_ok, true)
                .await
                .unwrap_err();
            assert!(
                err.to_string()
                    .contains("installed only when its signature verifies"),
                "{err}"
            );
        }
        assert_eq!(
            machine.record("demo").unwrap().unwrap().manifest.version,
            "0.1.0"
        );
        assert_eq!(log(host.path()), "installed 0.1.0\n");

        // With no release key, as Lanting is until one ships: only with
        // the flag, and the message says it ends then.
        let host = tempfile::tempdir().unwrap();
        let mut machine = machine_in(host.path());
        machine.keys.clear();
        let err = install(&machine, &http, &github, "demo", false, true)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("--unsigned-ok")
                && err
                    .to_string()
                    .contains("until a release of Lanting ships its release key"),
            "{err}"
        );
        assert!(machine.record("demo").unwrap().is_none());
        install(&machine, &http, &github, "demo", true, true)
            .await
            .unwrap();
        let record = machine.record("demo").unwrap().unwrap();
        assert_eq!(record.manifest.version, "0.2.0");
        assert_eq!(record.signature, Signature::Unsigned);
        update(&machine, &http, &github, None, false, true)
            .await
            .unwrap();

        // A release whose checksum is not its archive's.
        let base = download::serve(routes("v0.3.0")).await;
        let github = Github {
            api: base.clone(),
            downloads: base,
        };
        let err = update(&machine, &http, &github, None, true, true)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not updated"), "{err}");
        assert_eq!(
            machine.record("demo").unwrap().unwrap().manifest.version,
            "0.2.0"
        );

        // A release whose pack.toml is not of its version is refused.
        let host = tempfile::tempdir().unwrap();
        let mut machine = machine_in(host.path());
        machine.keys.clear();
        let mislabeled = at("v0.4.0", "lanting-pack-demo-0.4.0.tar.gz");
        let bytes = demo("0.2.0", "");
        let base = download::serve(vec![
            (mislabeled.clone(), 200, bytes.clone()),
            (format!("{mislabeled}.sha256"), 200, sums(&bytes)),
        ])
        .await;
        let github = Github {
            api: base.clone(),
            downloads: base,
        };
        let err = install(&machine, &http, &github, "demo@0.4.0", true, true)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("says 0.2.0"), "{err}");
    }

    #[test]
    fn what_a_pack_asks_for_is_said_plainly() {
        let manifest = PackManifest::parse(include_str!(
            "../../lanting-core/tests/fixtures/packs/semantic.toml"
        ))
        .unwrap();
        let candidate = Candidate {
            stage: Stage(Some(tempfile::tempdir().unwrap())),
            manifest,
            fetched: Fetched {
                archive: Vec::new(),
                sha256: "a".repeat(64),
                source: PackSource::Release {
                    repository: "amplimit/lanting-pack-semantic".into(),
                    tag: "v0.1.0".into(),
                },
                checked: Checked::Unverified("it has no signature (.minisig)".into()),
                expected: None,
            },
        };
        let said = describe(
            &candidate,
            None,
            Path::new("/var/lib/lanting/packs/semantic"),
        );
        for part in [
            "From: the release v0.1.0 of amplimit/lanting-pack-semantic",
            "Signature: NOT VERIFIED: it has no signature",
            "Runs as root now: ",
            "removing the pack does not undo that",
            "MCP server semantic-chats, for an agent it is enabled for: lanting-semantic chats",
            "semantic-chats would like the owner's chats: only the agent's owner can turn that on",
        ] {
            assert!(said.contains(part), "{part:?} not in:\n{said}");
        }
        assert!(!said.contains("network access"), "{said}");
        let mut browser = PackManifest::parse(include_str!(
            "../../lanting-core/tests/fixtures/packs/browser.toml"
        ))
        .unwrap();
        browser.network = true;
        let candidate = Candidate {
            manifest: browser,
            ..candidate
        };
        let said = describe(
            &candidate,
            None,
            Path::new("/var/lib/lanting/packs/browser"),
        );
        for part in [
            "Seen read-only in every agent's sandbox: /opt/lanting/node, /opt/lanting/playwright-cli",
            "A tmpfs in every agent's sandbox: /dev/shm, up to 1024 MB",
            "An agent it is enabled for gets at least: 1536 MB of memory, 256 processes",
            "Skills, in the workspace of an agent it is enabled for: SKILL.md",
            "Settings: max_browsers (default 2), idle_minutes (default 10)",
            "Needs network access: its tools reach the internet from the agent's sandbox",
            "Runs as root when removed: uninstall.sh",
        ] {
            assert!(said.contains(part), "{part:?} not in:\n{said}");
        }
    }

    #[test]
    fn a_record_that_is_not_its_pack_s_is_not_read_as_it() {
        let host = tempfile::tempdir().unwrap();
        let machine = machine_in(host.path());
        std::fs::create_dir_all(machine.registry()).unwrap();
        std::fs::write(machine.record_path("broken"), "format = 1\n").unwrap();
        std::fs::write(machine.registry().join("notes.txt"), "x").unwrap();
        let entries = machine.records().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "broken");
        assert!(entries[0].record.is_err());
        assert!(machine.record("broken").is_err());
        assert!(machine.record("none").unwrap().is_none());
    }

    #[test]
    fn the_list_is_a_table() {
        let rows = vec![
            vec![
                "pack".to_string(),
                "version".to_string(),
                "newer".to_string(),
            ],
            vec![
                "browser".to_string(),
                "0.1.0".to_string(),
                "none".to_string(),
            ],
        ];
        assert_eq!(
            table(&rows),
            "pack     version  newer\nbrowser  0.1.0    none\n"
        );
    }
}
