//! Updating and backing up from the dashboard (issue #501). The gateway
//! starts `lanting update` or `lanting backup` in a transient systemd unit
//! of its own, as an update restarts the gateway's service and would take
//! a child of the gateway down with it. How the run goes is read from the
//! state `lanting` writes; the gateway writes nothing of it, only the audit
//! events, once for each run, and the list of runs it has audited.

use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant};

use lanting_core::UserId;
use lanting_core::backup::Kind;
use lanting_core::upgrade::{ComponentStatus, Op, Outcome, State};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use tracing::{info, warn};
use uuid::Uuid;

use crate::api::ApiError;
use crate::config::GatewayConfig;
use crate::update_check::Checks;

/// The gateway's own unit, as install.sh sets it up.
const UNIT: &str = "lanting";

/// The transient unit a run from the dashboard runs as. One name for every
/// run, so systemd itself refuses a second while one is loaded.
pub const RUN_UNIT: &str = "lanting-update";

/// The file beside the binaries that `lanting update` and `lanting backup
/// --from-dashboard` hold a `flock` on while they run.
const LOCK_FILE: &str = ".lanting-update.flock";

/// How long `systemctl`, `journalctl` and `systemd-run` may take.
const COMMAND_WITHIN: Duration = Duration::from_secs(15);

/// How long `lanting update --check --json` may take: it asks GitHub of
/// every component.
const CHECK_WITHIN: Duration = Duration::from_secs(90);

/// How long the state of a run that nothing runs any more may stay
/// unchanged before it is taken for interrupted. `lanting` writes it at
/// least every few seconds while it works.
const STALE: Duration = Duration::from_secs(30);

/// How long after starting a run its unit may be gone without the run
/// having written its state yet before that is taken for its failing:
/// what it printed then reaches the journal meanwhile.
const LAUNCH_SETTLE: Duration = Duration::from_secs(2);

/// How often a run is looked at until it ends, for its audit events.
const WATCH_EVERY: Duration = Duration::from_secs(5);

/// The runs remembered as audited: the state file holds only the last.
const AUDITED_KEPT: usize = 50;

/// The largest state or backup note read.
const STATE_MAX: u64 = 1024 * 1024;
const NOTE_MAX: u64 = 64 * 1024;

/// The most backups listed.
const BACKUPS_LISTED: usize = 200;

/// systemd from which `systemd-run --collect` is there, and from which
/// `--service-type=exec` is, which makes `systemd-run` fail when the
/// program cannot be run instead of after.
const SYSTEMD_COLLECT: u32 = 236;
const SYSTEMD_EXEC: u32 = 240;

/// The installer that puts a release back in place.
const INSTALL_SH: &str = "https://raw.githubusercontent.com/amplimit/lanting/main/install.sh";

/// Where install.sh puts the binaries unless told otherwise.
const INSTALL_PREFIX: &str = "/usr/local/bin";

/// The version this gateway runs.
const CURRENT: &str = env!("CARGO_PKG_VERSION");

/// The settings that config.toml changes while the gateway runs.
#[derive(Debug)]
pub struct Settings {
    /// `update_from_dashboard`.
    from_dashboard: AtomicBool,
    /// `backups_kept`.
    backups_kept: AtomicU32,
    /// `update_check`: the daily look, which starts with the gateway.
    pub auto_check: bool,
}

impl Settings {
    #[must_use]
    pub fn from_config(cfg: &GatewayConfig) -> Self {
        Self {
            from_dashboard: AtomicBool::new(cfg.update_from_dashboard),
            backups_kept: AtomicU32::new(cfg.backups_kept),
            auto_check: cfg.update_check,
        }
    }

    #[must_use]
    pub fn from_dashboard(&self) -> bool {
        self.from_dashboard.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn backups_kept(&self) -> u32 {
        self.backups_kept.load(Ordering::Relaxed)
    }

    /// Take the reloaded config's.
    pub fn reload(&self, cfg: &GatewayConfig) {
        self.from_dashboard
            .store(cfg.update_from_dashboard, Ordering::Relaxed);
        self.backups_kept.store(cfg.backups_kept, Ordering::Relaxed);
    }
}

/// What the gateway found of its host as it started.
#[derive(Debug, Clone)]
pub struct Host {
    /// It runs as root.
    pub root: bool,
    pub pid: u32,
    /// The directory of the gateway's binary, beside which `lanting` is.
    /// Found as it starts: once the binary is replaced, `/proc/self/exe`
    /// names it `(deleted)`.
    pub dir: Option<PathBuf>,
    pub systemd_run: Option<PathBuf>,
    /// Lanting publishes a release for this machine.
    pub release_for_arch: bool,
    /// Who must own `lanting` and the lock file: root.
    pub owner: u32,
    /// The gateway's `HOME`, where backups go.
    pub home: Option<PathBuf>,
    /// The gateway's `LANTING_CONFIG`.
    pub config: Option<PathBuf>,
    /// The directory of its database, where the state of a run is.
    pub data_dir: Option<PathBuf>,
}

impl Host {
    /// This gateway's, whose database is at `db_path`.
    #[must_use]
    pub fn detect(db_path: &Path) -> Self {
        let dir = std::env::current_exe()
            .ok()
            .filter(|exe| !exe.to_string_lossy().ends_with(" (deleted)"))
            .and_then(|exe| exe.canonicalize().ok())
            .and_then(|exe| exe.parent().map(Path::to_path_buf));
        let set = |name: &str| {
            std::env::var_os(name)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        Self {
            // SAFETY: geteuid has no preconditions and cannot fail.
            root: unsafe { libc::geteuid() } == 0,
            pid: std::process::id(),
            dir,
            systemd_run: on_path("systemd-run"),
            release_for_arch: lanting_core::release::archive_for(std::env::consts::ARCH).is_some(),
            owner: 0,
            home: set("HOME"),
            config: set("LANTING_CONFIG"),
            data_dir: db_path
                .parent()
                .filter(|dir| !dir.as_os_str().is_empty())
                .map(Path::to_path_buf),
        }
    }

    fn cli(&self) -> Cli {
        cli_at(self.dir.as_deref(), self.owner)
    }

    /// Where the state of a run is.
    fn state_path(&self) -> Option<PathBuf> {
        self.data_dir
            .as_deref()
            .map(lanting_core::upgrade::state_path)
    }

    /// Where the runs audited are listed, beside the state.
    fn audited_path(&self) -> Option<PathBuf> {
        self.data_dir
            .as_deref()
            .map(|dir| dir.join(lanting_core::upgrade::STATE_DIR).join("audited"))
    }
}

/// `name`, an executable on `PATH` (or in `/usr/bin` or `/bin`).
fn on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain([PathBuf::from("/usr/bin"), PathBuf::from("/bin")])
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|file| std::fs::metadata(file).is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0))
}

/// Runs a program: the host's, or in tests a script of what it answers.
#[async_trait::async_trait]
pub trait Launcher: Send + Sync + std::fmt::Debug {
    /// Run `program` with `args`, as they are (no shell), for at most
    /// `within`, after which it is killed.
    async fn run(
        &self,
        program: &Path,
        args: &[String],
        within: Duration,
    ) -> std::io::Result<std::process::Output>;
}

/// The host's processes.
#[derive(Debug)]
pub struct Processes;

#[async_trait::async_trait]
impl Launcher for Processes {
    async fn run(
        &self,
        program: &Path,
        args: &[String],
        within: Duration,
    ) -> std::io::Result<std::process::Output> {
        let output = tokio::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output();
        tokio::time::timeout(within, output).await.map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "{} took longer than {}s",
                    program.display(),
                    within.as_secs()
                ),
            )
        })?
    }
}

/// Why the dashboard cannot start an update or a backup here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// `update_from_dashboard = false`.
    Disabled,
    NotRoot,
    /// The gateway is not the main process of the unit `lanting`.
    NotSystemdUnit,
    NoSystemdRun,
    /// systemd older than 236, whose `systemd-run` has no `--collect`.
    OldSystemd,
    /// No `lanting` beside the gateway's binary.
    NoCli,
    /// A `lanting` there that is not root's alone to change.
    CliUnsafe,
    /// No release is published for this machine.
    NoReleaseForArch,
}

impl Reason {
    /// What the dashboard says of it.
    #[must_use]
    pub fn says(self) -> &'static str {
        match self {
            Self::Disabled => {
                "update_from_dashboard = false in config.toml: update on the server, with `sudo \
                 lanting update`"
            }
            Self::NotRoot => "the gateway does not run as root",
            Self::NotSystemdUnit => "the gateway does not run as the systemd unit lanting",
            Self::NoSystemdRun => "there is no systemd-run on this server",
            Self::OldSystemd => "this server's systemd is older than 236",
            Self::NoCli => "there is no lanting beside the gateway's binary",
            Self::CliUnsafe => {
                "the lanting beside the gateway's binary, or its directory, is not root's alone \
                 to change"
            }
            Self::NoReleaseForArch => "Lanting publishes no release for this machine",
        }
    }
}

/// The `lanting` beside the gateway, as it was found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cli {
    Missing,
    Unsafe,
    At(PathBuf),
}

/// The `lanting` in `dir`, which it may run as root only if it and `dir`
/// are owned by `owner`, writable by no one else, and it is executable.
fn cli_at(dir: Option<&Path>, owner: u32) -> Cli {
    let Some(dir) = dir else {
        return Cli::Missing;
    };
    let path = dir.join("lanting");
    let Ok(meta) = std::fs::symlink_metadata(&path) else {
        return Cli::Missing;
    };
    if meta.file_type().is_symlink() {
        return Cli::Unsafe;
    }
    if !meta.is_file() {
        return Cli::Missing;
    }
    let safe = |m: &std::fs::Metadata| m.uid() == owner && m.mode() & 0o022 == 0;
    let dir_safe = std::fs::metadata(dir).is_ok_and(|m| safe(&m));
    // Passed to systemd-run as text.
    if !safe(&meta) || !dir_safe || meta.mode() & 0o100 == 0 || path.to_str().is_none() {
        return Cli::Unsafe;
    }
    Cli::At(path)
}

/// What decides whether the dashboard can start a run here.
#[derive(Debug, Clone)]
pub struct Facts {
    /// `update_from_dashboard`.
    pub enabled: bool,
    pub root: bool,
    /// This gateway's process.
    pub pid: u32,
    /// The main process of the unit `lanting`.
    pub unit_pid: Option<u32>,
    pub systemd_run: Option<PathBuf>,
    /// systemd's version, when it could be read.
    pub systemd: Option<u32>,
    pub cli: Cli,
    pub release_for_arch: bool,
}

/// What a run is started with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ready {
    pub systemd_run: PathBuf,
    pub cli: PathBuf,
    /// `systemd-run` takes `--service-type=exec`.
    pub exec: bool,
}

/// Whether the dashboard can start a run, as `facts` say.
pub fn availability(facts: &Facts) -> Result<Ready, Reason> {
    if !facts.enabled {
        return Err(Reason::Disabled);
    }
    if !facts.root {
        return Err(Reason::NotRoot);
    }
    if facts.unit_pid != Some(facts.pid) {
        return Err(Reason::NotSystemdUnit);
    }
    let Some(systemd_run) = facts.systemd_run.clone() else {
        return Err(Reason::NoSystemdRun);
    };
    if facts.systemd.is_some_and(|v| v < SYSTEMD_COLLECT) {
        return Err(Reason::OldSystemd);
    }
    let cli = match &facts.cli {
        Cli::Missing => return Err(Reason::NoCli),
        Cli::Unsafe => return Err(Reason::CliUnsafe),
        Cli::At(cli) => cli.clone(),
    };
    if !facts.release_for_arch {
        return Err(Reason::NoReleaseForArch);
    }
    Ok(Ready {
        systemd_run,
        cli,
        // A version that cannot be read is taken for an old one.
        exec: facts.systemd.is_some_and(|v| v >= SYSTEMD_EXEC),
    })
}

/// systemd's version in what `systemctl --version` prints.
fn systemd_version(printed: &str) -> Option<u32> {
    printed
        .lines()
        .next()?
        .strip_prefix("systemd ")?
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

/// A release's tag as the dashboard may pass it on: `v` and the version's
/// numbers, nothing else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tag(String);

impl Tag {
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let version = text.strip_prefix('v')?;
        let plain = version.bytes().all(|b| b.is_ascii_digit() || b == b'.');
        (plain && lanting_core::release::parse_version(version).is_some())
            .then(|| Self(text.to_string()))
    }
}

/// What a run does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Job {
    /// Back up, then install this release.
    Update(Tag),
    Backup,
}

impl Job {
    fn op(&self) -> Op {
        match self {
            Self::Update(_) => Op::Update,
            Self::Backup => Op::Backup,
        }
    }
}

/// What `systemd-run` is given to start `job` as run `run_id` for user
/// `started_by`, with `cli`, the `lanting` beside the gateway; `exec` when
/// it takes `--service-type=exec`.
#[must_use]
pub fn launch_args(
    cli: &Path,
    job: &Job,
    run_id: Uuid,
    started_by: Uuid,
    exec: bool,
) -> Vec<String> {
    let description = match job {
        Job::Update(tag) => format!("Lanting update to {}, from the dashboard", tag.0),
        Job::Backup => "Lanting backup, from the dashboard".to_string(),
    };
    let mut args = vec![
        format!("--unit={RUN_UNIT}"),
        format!("--description={description}"),
    ];
    if exec {
        args.push("--service-type=exec".into());
    }
    // No RuntimeMaxSec: a large backup takes as long as it takes, and the
    // run writes when it ends.
    args.extend(
        [
            "--collect",
            "--quiet",
            "--no-ask-password",
            "-p",
            "SyslogIdentifier=lanting-update",
            "-p",
            "TimeoutStopSec=60",
        ]
        .map(String::from),
    );
    if *job == Job::Backup {
        // Agents keep answering while it reads their files.
        args.extend(["-p", "Nice=10", "-p", "IOSchedulingClass=idle"].map(String::from));
    }
    args.push(cli.to_string_lossy().into_owned());
    match job {
        Job::Update(tag) => args.extend(["update".into(), "--version".into(), tag.0.clone()]),
        Job::Backup => args.push("backup".into()),
    }
    args.extend([
        "--from-dashboard".into(),
        run_id.to_string(),
        "--started-by".into(),
        started_by.to_string(),
    ]);
    args
}

/// Whether a unit whose `ActiveState` is `state` runs, or is starting or
/// stopping.
fn unit_up(state: &str) -> bool {
    matches!(
        state,
        "active" | "activating" | "deactivating" | "reloading"
    )
}

/// Whether `lanting` holds the update's lock in `dir`: the lock is taken and
/// let go at once, so a run starting meanwhile waits for it a moment.
fn lock_held(dir: &Path, owner: u32) -> Result<bool, String> {
    let path = dir.join(LOCK_FILE);
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
    {
        Ok(file) => file,
        // No update ever ran.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
            return Err(format!("{} is a link", path.display()));
        }
        Err(e) => return Err(format!("opening {}: {e}", path.display())),
    };
    let meta = file
        .metadata()
        .map_err(|e| format!("reading {}: {e}", path.display()))?;
    if !meta.is_file() || meta.uid() != owner {
        return Err(format!(
            "{} is not a regular file of root's",
            path.display()
        ));
    }
    match file.try_lock() {
        Ok(()) => Ok(false),
        Err(std::fs::TryLockError::WouldBlock) => Ok(true),
        Err(std::fs::TryLockError::Error(e)) => Err(format!("locking {}: {e}", path.display())),
    }
}

/// Whether process `pid` is a `lanting`.
fn lanting_runs(pid: u32) -> bool {
    pid > 0
        && std::fs::read_to_string(format!("/proc/{pid}/comm"))
            .is_ok_and(|comm| comm.trim_end_matches('\n') == "lanting")
}

/// The regular file at `path`, never through a link, if it holds at most
/// `max` bytes.
fn read_small(path: &Path, max: u64) -> Option<String> {
    use std::io::Read as _;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > max {
        return None;
    }
    let mut text = String::new();
    file.take(max).read_to_string(&mut text).ok()?;
    Some(text)
}

/// How a run is, as the dashboard shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Effective {
    Running,
    Succeeded,
    Failed,
    RolledBack,
    /// It stopped without saying how it ended: killed, or the machine
    /// stopped.
    Interrupted,
}

/// How run `state` is at `now`, given whether anything of it runs: its
/// unit, its lock or its process. One that says it runs, while nothing of it
/// does and its state has not changed for [`STALE`], was interrupted. This
/// is only shown, never written.
#[must_use]
pub fn effective(state: &State, running: bool, now: chrono::DateTime<chrono::Utc>) -> Effective {
    match state.outcome {
        Outcome::Succeeded => Effective::Succeeded,
        Outcome::Failed => Effective::Failed,
        Outcome::RolledBack => Effective::RolledBack,
        Outcome::Running | Outcome::Unknown => {
            // A time ahead of now (a clock set back) is not stale; one that
            // cannot be read is.
            let stale = chrono::DateTime::parse_from_rfc3339(&state.updated_at)
                .ok()
                .is_none_or(|at| {
                    now.signed_duration_since(at.to_utc())
                        .to_std()
                        .is_ok_and(|since| since >= STALE)
                });
            if state.interrupted(running) && stale {
                Effective::Interrupted
            } else {
                Effective::Running
            }
        }
    }
}

/// A component as `lanting update --check --json` says it would become.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ComponentCheck {
    pub component: String,
    pub installed: Option<String>,
    pub latest: Option<String>,
    pub status: ComponentStatus,
    /// What the table of `lanting update --check` says.
    pub result: String,
    pub failed: bool,
}

/// What `lanting update --check --json` printed, read.
fn parse_check(printed: &str) -> Result<Vec<ComponentCheck>, String> {
    #[derive(Deserialize)]
    struct Checked {
        format: u32,
        #[serde(default)]
        components: Vec<ComponentCheck>,
    }
    let line = printed
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .ok_or("lanting update --check --json printed nothing")?;
    let checked: Checked = serde_json::from_str(line)
        .map_err(|e| format!("lanting update --check --json printed what is not its JSON: {e}"))?;
    if checked.format != 1 {
        return Err(format!(
            "lanting update --check --json printed format {}, which this gateway does not read",
            checked.format
        ));
    }
    Ok(checked.components)
}

/// The components as the last check said they would become.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Components {
    pub rows: Vec<ComponentCheck>,
    /// When they were checked, RFC 3339.
    pub at: Option<String>,
    pub error: Option<String>,
}

/// The last lines of what a program printed, for an error.
fn tail(printed: &[u8]) -> String {
    let text = String::from_utf8_lossy(printed);
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let mut said = lines[lines.len().saturating_sub(10)..].join("\n");
    if said.len() > 2000 {
        let mut end = 2000;
        while !said.is_char_boundary(end) {
            end -= 1;
        }
        said.truncate(end);
    }
    said
}

/// A run this gateway started, until its state says more.
#[derive(Debug, Clone)]
struct Launch {
    run_id: Uuid,
    op: Op,
    started_by: UserId,
    started_at: chrono::DateTime<chrono::Utc>,
    from: Option<String>,
    to: Option<String>,
    at: Instant,
    /// It did not start, and why.
    failed: Option<String>,
}

impl Launch {
    /// This launch as the state of a run: at step `launch`.
    fn view(&self, active: bool) -> Value {
        let at = self.started_at.to_rfc3339();
        let mut state = State::new(
            &self.run_id.to_string(),
            self.op,
            Some(&self.started_by.to_string()),
            &at,
            0,
        );
        state.from.clone_from(&self.from);
        state.to.clone_from(&self.to);
        let effective = if let Some(error) = &self.failed {
            state.finish(Outcome::Failed, &at, Some(error.clone()));
            Effective::Failed
        } else {
            Effective::Running
        };
        let mut view = with_effective(&state, effective, active);
        view["step"] = json!("launch");
        view["steps"][0]["id"] = json!("launch");
        view
    }
}

/// Whether `state` is that of run `run`.
fn of_run(state: &State, run: Uuid) -> bool {
    Uuid::parse_str(&state.run_id).is_ok_and(|id| id == run)
}

/// `state` with how it is shown and whether anything of it runs.
fn with_effective(state: &State, effective: Effective, active: bool) -> Value {
    let mut view = serde_json::to_value(state).unwrap_or_else(|_| json!({}));
    view["effective"] = json!(effective);
    view["active"] = json!(active);
    view
}

/// What there is to show of the latest run.
#[derive(Debug, Clone)]
enum Seen {
    Nothing,
    /// One this gateway started whose state is not there yet: starting,
    /// or failed to.
    Launch {
        launch: Launch,
        active: bool,
    },
    Run {
        state: Box<State>,
        effective: Effective,
        active: bool,
    },
}

/// A backup in the gateway's `HOME`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BackupItem {
    pub name: String,
    pub path: String,
    pub bytes: u64,
    /// RFC 3339: from its note, else from its name.
    pub created_at: Option<String>,
    pub kind: Kind,
    /// The release `lanting update` installed after it.
    pub for_release: Option<String>,
    /// The version of the `lanting` that made it, from its note.
    pub made_by: Option<String>,
    /// What is not in it; `None` without a note to say.
    pub incomplete: Option<Vec<String>>,
    /// The commands that restore it, on the server.
    pub restore: Vec<String>,
}

/// The backups the dashboard lists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Backups {
    /// Where they are: the gateway's `HOME`.
    pub dir: Option<String>,
    /// `backups_kept`.
    pub keep: u32,
    /// The space free there, to whoever is not root.
    pub free_bytes: Option<u64>,
    /// Newest first.
    pub items: Vec<BackupItem>,
}

/// How the commands to restore a backup are written for this gateway.
#[derive(Debug, Clone)]
struct Restoring<'a> {
    cli: &'a Path,
    home: &'a Path,
    config: Option<&'a Path>,
    current: &'a str,
}

/// `text` as the shell reads it as one word.
fn quoted(text: &str) -> String {
    let plain = !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-+=:@,%".contains(&b));
    if plain {
        text.to_string()
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}

/// The commands that restore backup `archive`, made by `made_by` as `kind`.
/// A backup made before an update, by a release other than the one that
/// runs, or made by a newer release, is restored by that release, which
/// install.sh puts back first: a release restores what it knows the
/// databases of, and a backup made before an update is how to go back.
fn restore_commands(
    archive: &Path,
    made_by: Option<&str>,
    kind: Kind,
    with: &Restoring<'_>,
) -> Vec<String> {
    let mut commands = vec![format!("sudo systemctl stop {UNIT}")];
    let current = lanting_core::release::parse_version(with.current);
    let made = made_by
        .filter(|v| v.bytes().all(|b| b.is_ascii_digit() || b == b'.'))
        .and_then(|v| Some((v, lanting_core::release::parse_version(v)?)));
    if let Some((version, made)) = made
        && ((kind == Kind::BeforeUpdate && Some(made) != current)
            || current.is_some_and(|current| made > current))
    {
        let dir = with
            .cli
            .parent()
            .and_then(Path::to_str)
            .filter(|dir| !dir.is_empty())
            .unwrap_or(INSTALL_PREFIX);
        let prefix = if dir == INSTALL_PREFIX {
            String::new()
        } else {
            format!(" LANTING_PREFIX={}", quoted(dir))
        };
        commands.push(format!(
            "curl -fsSL {INSTALL_SH} | sudo LANTING_VERSION=v{version} LANTING_SKIP_SETUP=1{prefix} bash"
        ));
    }
    let mut env = format!("HOME={}", quoted(&with.home.to_string_lossy()));
    if let Some(config) = with.config {
        env.push_str(&format!(
            " LANTING_CONFIG={}",
            quoted(&config.to_string_lossy())
        ));
    }
    commands.push(format!(
        "sudo env {env} {} restore --force {}",
        quoted(&with.cli.to_string_lossy()),
        quoted(&archive.to_string_lossy())
    ));
    commands.push(format!("sudo systemctl start {UNIT}"));
    commands
}

/// The release a backup made before an update was made for, by its name.
fn release_in_name(name: &str) -> Option<String> {
    let rest = name
        .strip_prefix("lanting-backup-before-")?
        .strip_suffix(".tar.gz")?;
    // `-YYYYMMDD-HHMMSS` ends it.
    Some(rest.get(..rest.len().checked_sub(16)?)?.to_string())
}

/// The backups in `dir`, newest first: regular files named as backups,
/// with what their notes say.
fn list_backups(dir: &Path, with: &Restoring<'_>) -> Vec<BackupItem> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<(String, BackupItem)> = Vec::new();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let Some(stamp) = lanting_core::backup::stamp_of(&name).map(str::to_string) else {
            continue;
        };
        // Not a link: it would show what is elsewhere.
        let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let path = entry.path();
        let note = read_small(&lanting_core::backup::note_path(&path), NOTE_MAX)
            .and_then(|text| lanting_core::backup::read_note(&text));
        let from_name = release_in_name(&name);
        let kind = match &note {
            Some(note) => note.kind,
            None if from_name.is_some() => Kind::BeforeUpdate,
            None => Kind::Manual,
        };
        let created_at = note.as_ref().map(|n| n.created_at.clone()).or_else(|| {
            chrono::NaiveDateTime::parse_from_str(&stamp, "%Y%m%d-%H%M%S")
                .ok()
                .map(|at| at.and_utc().to_rfc3339())
        });
        let made_by = note.as_ref().map(|n| n.lanting_version.clone());
        let restore = restore_commands(&path, made_by.as_deref(), kind, with);
        found.push((
            stamp,
            BackupItem {
                path: path.to_string_lossy().into_owned(),
                bytes: meta.len(),
                created_at,
                kind,
                for_release: note
                    .as_ref()
                    .and_then(|n| n.for_release.clone())
                    .or(from_name),
                made_by,
                incomplete: note.map(|n| n.incomplete),
                restore,
                name,
            },
        ));
    }
    found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.name.cmp(&a.1.name)));
    found
        .into_iter()
        .take(BACKUPS_LISTED)
        .map(|(_, item)| item)
        .collect()
}

/// The bytes free on the filesystem of `path`, to a process that is not
/// root's.
fn free_space(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt as _;
    let name = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `name` is NUL-terminated and `stat` is as large as statvfs
    // writes.
    if unsafe { libc::statvfs(name.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: statvfs returned 0, having written `stat`.
    let stat = unsafe { stat.assume_init() };
    Some(stat.f_bavail.saturating_mul(stat.f_frsize))
}

/// The runs audited, as kept in `path`.
fn read_audited(path: &Path) -> Vec<String> {
    read_small(path, STATE_MAX)
        .map(|text| text.lines().map(str::to_string).collect())
        .unwrap_or_default()
}

/// Keep `runs` in `path`, whole or not at all: written to a new file in its
/// directory (made 0700 if it is not there) and renamed over it.
fn write_audited(path: &Path, runs: &[String]) -> std::io::Result<()> {
    use std::io::Write as _;
    let dir = path
        .parent()
        .ok_or_else(|| std::io::Error::other("no directory"))?;
    if !dir.exists() {
        std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
            .create(dir)?;
    }
    let temporary = dir.join(format!(".audited.{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&temporary);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&temporary)?;
    let mut text = runs.join("\n");
    text.push('\n');
    let written = file
        .write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
        .and_then(|()| std::fs::rename(&temporary, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written
}

/// Updates and backups from the dashboard: the settings, what the gateway
/// found of its host, the looks for a release and what they found, and the
/// runs it started.
#[derive(Debug)]
pub struct Upgrade {
    pub settings: Arc<Settings>,
    pub checks: Arc<Checks>,
    host: Host,
    launcher: Arc<dyn Launcher>,
    /// systemd's version, read once.
    systemd: tokio::sync::OnceCell<Option<u32>>,
    /// Held while one run is checked for and started.
    launching: tokio::sync::Mutex<()>,
    /// The last run this gateway started.
    launched: Mutex<Option<Launch>>,
    components: RwLock<Components>,
    /// One check of the components at a time.
    checking: tokio::sync::Mutex<()>,
    /// One look for audit events at a time.
    reconciling: tokio::sync::Mutex<()>,
    /// The runs audited: `None` until read from their file.
    audited: Mutex<Option<Vec<String>>>,
}

impl Upgrade {
    #[must_use]
    pub fn new(settings: Arc<Settings>, host: Host, launcher: Arc<dyn Launcher>) -> Self {
        Self {
            settings,
            checks: Arc::new(Checks::new()),
            host,
            launcher,
            systemd: tokio::sync::OnceCell::new(),
            launching: tokio::sync::Mutex::new(()),
            launched: Mutex::new(None),
            components: RwLock::default(),
            checking: tokio::sync::Mutex::new(()),
            reconciling: tokio::sync::Mutex::new(()),
            audited: Mutex::new(None),
        }
    }

    /// What `program` with `args` printed, when it succeeded.
    async fn printed(&self, program: &str, args: &[&str]) -> Option<String> {
        let args: Vec<String> = args.iter().map(|a| (*a).to_string()).collect();
        let output = self
            .launcher
            .run(Path::new(program), &args, COMMAND_WITHIN)
            .await
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    /// The `ActiveState` of `unit`; empty when it cannot be told.
    async fn unit_state(&self, unit: &str) -> String {
        self.printed("systemctl", &["show", "-p", "ActiveState", "--value", unit])
            .await
            .unwrap_or_default()
    }

    async fn facts(&self) -> Facts {
        let enabled = self.settings.from_dashboard();
        let root = self.host.root;
        // Nothing is asked of systemd when it would not matter.
        let (unit_pid, systemd) = if enabled && root {
            let unit_pid = self
                .printed("systemctl", &["show", "-p", "MainPID", "--value", UNIT])
                .await
                .and_then(|pid| pid.parse().ok())
                .filter(|pid| *pid > 0);
            let systemd = *self
                .systemd
                .get_or_init(|| async {
                    self.printed("systemctl", &["--version"])
                        .await
                        .as_deref()
                        .and_then(systemd_version)
                })
                .await;
            (unit_pid, systemd)
        } else {
            (None, None)
        };
        Facts {
            enabled,
            root,
            pid: self.host.pid,
            unit_pid,
            systemd_run: self.host.systemd_run.clone(),
            systemd,
            cli: self.host.cli(),
            release_for_arch: self.host.release_for_arch,
        }
    }

    /// Whether the dashboard can start a run now.
    pub async fn availability(&self) -> Result<Ready, Reason> {
        availability(&self.facts().await)
    }

    /// Whether `lanting` holds the update's lock.
    fn lock(&self) -> Result<bool, String> {
        match &self.host.dir {
            Some(dir) => lock_held(dir, self.host.owner),
            None => Ok(false),
        }
    }

    /// The state of the latest run, if there is one this release reads.
    fn read_state(&self) -> Option<State> {
        let text = read_small(&self.host.state_path()?, STATE_MAX)?;
        lanting_core::upgrade::read_state(&text)
    }

    /// What runs now, if anything does: why another cannot start.
    async fn busy(&self) -> Option<String> {
        let state = self.unit_state(RUN_UNIT).await;
        if unit_up(&state) {
            return Some(format!(
                "an update or a backup started from the dashboard runs (its unit {RUN_UNIT} is \
                 {state})"
            ));
        }
        match self.lock() {
            Ok(false) => None,
            Ok(true) => Some("lanting update runs on the server".into()),
            Err(e) => Some(format!("cannot tell whether lanting update runs: {e}")),
        }
    }

    /// The release the dashboard may install when the operator saw
    /// `asked`: the latest the gateway knows of, if it is that, and newer
    /// than this gateway.
    pub fn release_for(&self, asked: &str) -> Result<Tag, ApiError> {
        let latest = self.checks.looked().latest.ok_or_else(|| {
            ApiError::Conflict("the gateway knows of no release yet: check for one first".into())
        })?;
        if latest.tag != asked {
            return Err(ApiError::Conflict(format!(
                "{asked} is not the latest release the gateway knows of, {}: check again",
                latest.tag
            )));
        }
        let tag = Tag::parse(&latest.tag).ok_or_else(|| {
            ApiError::Conflict(format!(
                "{} is not a release this gateway installs",
                latest.tag
            ))
        })?;
        if !lanting_core::release::newer(&tag.0, CURRENT) {
            return Err(ApiError::Conflict(format!(
                "{} is not newer than {CURRENT}, which runs",
                tag.0
            )));
        }
        Ok(tag)
    }

    /// Start `job` for `user`, if the dashboard can and nothing else runs;
    /// what the run is then. `db` and `fallback` (who its audit events are
    /// recorded for when its user is gone) are for watching it.
    pub async fn start(
        self: &Arc<Self>,
        job: Job,
        user: UserId,
        db: &SqlitePool,
        fallback: UserId,
    ) -> Result<Value, ApiError> {
        let ready = self
            .availability()
            .await
            .map_err(|reason| ApiError::Forbidden(reason.says().into()))?;
        let _one = self.launching.lock().await;
        if let Some(why) = self.busy().await {
            return Err(ApiError::Conflict(why));
        }
        let run_id = Uuid::now_v7();
        let args = launch_args(&ready.cli, &job, run_id, *user.as_uuid(), ready.exec);
        let mut launch = Launch {
            run_id,
            op: job.op(),
            started_by: user,
            started_at: chrono::Utc::now(),
            from: None,
            to: None,
            at: Instant::now(),
            failed: None,
        };
        if let Job::Update(tag) = &job {
            launch.from = Some(CURRENT.to_string());
            launch.to = Some(tag.0.clone());
        }
        let failed = match self
            .launcher
            .run(&ready.systemd_run, &args, COMMAND_WITHIN)
            .await
        {
            Ok(output) if output.status.success() => None,
            Ok(output) => {
                let said = tail(&output.stderr);
                // Loaded meanwhile by another: one at a time.
                if said.contains("already") {
                    return Err(ApiError::Conflict(format!(
                        "an update or a backup started from the dashboard runs: {said}"
                    )));
                }
                Some(format!("systemd-run failed: {said}"))
            }
            Err(e) => Some(format!("could not run systemd-run: {e}")),
        };
        if let Some(why) = failed {
            warn!(error = %why, "could not start a run from the dashboard");
            launch.failed = Some(why.clone());
            // Nothing started: no audit event, now or when it is looked at.
            self.note_audited(&run_id.to_string(), false);
            *self.launched.lock().unwrap_or_else(PoisonError::into_inner) = Some(launch);
            return Err(ApiError::Unavailable(why));
        }
        info!(run = %run_id, op = ?launch.op, to = ?launch.to, "started from the dashboard");
        *self.launched.lock().unwrap_or_else(PoisonError::into_inner) = Some(launch.clone());
        let backup_dir = self
            .host
            .home
            .as_deref()
            .map(|h| h.to_string_lossy().into_owned());
        let keep = self.settings.backups_kept();
        let (action, details) = match &job {
            Job::Update(tag) => (
                "update.started",
                json!({
                    "run_id": run_id.to_string(), "from": CURRENT, "to": tag.0,
                    "backup_dir": backup_dir, "keep": keep,
                }),
            ),
            Job::Backup => (
                "backup.started",
                json!({ "run_id": run_id.to_string(), "backup_dir": backup_dir, "keep": keep }),
            ),
        };
        crate::audit::record_user_action(db, user, action, details).await;
        self.watch(db.clone(), fallback);
        Ok(launch.view(true))
    }

    /// The latest run as it is now.
    async fn seen(&self) -> Seen {
        let state = self.read_state();
        let unit = unit_up(&self.unit_state(RUN_UNIT).await);
        let launched = self
            .launched
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let ours = launched.filter(|l| state.as_ref().is_none_or(|s| !of_run(s, l.run_id)));
        if let Some(mut launch) = ours {
            if launch.failed.is_none() && !unit && launch.at.elapsed() >= LAUNCH_SETTLE {
                // It may have written its state since it was read.
                if let Some(state) = self.read_state().filter(|s| of_run(s, launch.run_id)) {
                    return self.run_seen(state, unit);
                }
                launch.failed = Some(self.journal(&launch).await);
                let mut kept = self.launched.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(kept) = kept.as_mut().filter(|k| k.run_id == launch.run_id) {
                    kept.failed.clone_from(&launch.failed);
                }
            }
            return Seen::Launch {
                active: unit || launch.failed.is_none(),
                launch,
            };
        }
        match state {
            Some(state) => self.run_seen(state, unit),
            None => Seen::Nothing,
        }
    }

    fn run_seen(&self, state: State, unit: bool) -> Seen {
        let running = unit || self.lock().unwrap_or(false) || lanting_runs(state.pid);
        Seen::Run {
            effective: effective(&state, running, chrono::Utc::now()),
            active: running,
            state: Box::new(state),
        }
    }

    /// Why run `launch`, whose unit is gone, wrote no state: what it
    /// printed, from the journal.
    async fn journal(&self, launch: &Launch) -> String {
        let since = format!("--since=@{}", launch.started_at.timestamp() - 1);
        let printed = self
            .printed(
                "journalctl",
                &[
                    "--no-pager",
                    "--quiet",
                    "--output=cat",
                    "--identifier=lanting-update",
                    &since,
                    "--lines=20",
                ],
            )
            .await
            .map(|text| tail(text.as_bytes()))
            .unwrap_or_default();
        if printed.is_empty() {
            "it ended before it wrote how it went; see `journalctl -t lanting-update`".into()
        } else {
            printed
        }
    }

    /// The latest run, as the dashboard shows it.
    pub async fn run(&self) -> Option<Value> {
        match self.seen().await {
            Seen::Nothing => None,
            Seen::Launch { launch, active } => Some(launch.view(active)),
            Seen::Run {
                state,
                effective,
                active,
            } => Some(with_effective(&state, effective, active)),
        }
    }

    /// Look for the latest release and check what would become of each
    /// component, unless that was done a moment ago: then `true`.
    pub async fn check(&self, http: &reqwest::Client) -> bool {
        let _one = self.checking.lock().await;
        if self.checks.fresh() {
            return true;
        }
        let (cached, ()) = tokio::join!(self.checks.check_now(http, true), self.check_components());
        cached
    }

    /// Run `lanting update --check --json` and keep what it says.
    async fn check_components(&self) {
        let found = match self.host.cli() {
            Cli::At(cli) => {
                let args = ["update", "--check", "--json"].map(String::from);
                match self.launcher.run(&cli, &args, CHECK_WITHIN).await {
                    Ok(output) if output.status.success() => {
                        parse_check(&String::from_utf8_lossy(&output.stdout))
                    }
                    Ok(output) => Err(format!(
                        "lanting update --check failed: {}",
                        tail(&output.stderr)
                    )),
                    Err(e) => Err(format!("could not run lanting update --check: {e}")),
                }
            }
            Cli::Missing => Err(Reason::NoCli.says().to_string()),
            Cli::Unsafe => Err(Reason::CliUnsafe.says().to_string()),
        };
        let mut kept = self
            .components
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        match found {
            Ok(rows) => {
                kept.rows = rows;
                kept.error = None;
            }
            Err(e) => kept.error = Some(e),
        }
        kept.at = Some(chrono::Utc::now().to_rfc3339());
    }

    /// The components as last checked.
    #[must_use]
    pub fn components(&self) -> Components {
        self.components
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The backups in the gateway's `HOME`.
    #[must_use]
    pub fn backups(&self) -> Backups {
        let keep = self.settings.backups_kept();
        let Some(home) = self.host.home.as_deref() else {
            return Backups {
                dir: None,
                keep,
                free_bytes: None,
                items: Vec::new(),
            };
        };
        let cli = self
            .host
            .dir
            .as_deref()
            .map_or_else(|| PathBuf::from("lanting"), |dir| dir.join("lanting"));
        let with = Restoring {
            cli: &cli,
            home,
            config: self.host.config.as_deref(),
            current: CURRENT,
        };
        Backups {
            dir: Some(home.to_string_lossy().into_owned()),
            keep,
            free_bytes: free_space(home),
            items: list_backups(home, &with),
        }
    }

    /// Note `run_id` audited: whether it was not before. `persist` keeps it
    /// in the file too, so a restarted gateway does not audit it again.
    fn note_audited(&self, run_id: &str, persist: bool) -> bool {
        let mut audited = self.audited.lock().unwrap_or_else(PoisonError::into_inner);
        let path = self.host.audited_path();
        let runs =
            audited.get_or_insert_with(|| path.as_deref().map(read_audited).unwrap_or_default());
        if runs.iter().any(|r| r == run_id) {
            return false;
        }
        runs.push(run_id.to_string());
        if runs.len() > AUDITED_KEPT {
            let over = runs.len() - AUDITED_KEPT;
            runs.drain(..over);
        }
        if persist
            && let Some(path) = path
            && let Err(e) = write_audited(&path, runs)
        {
            warn!(
                path = %path.display(),
                error = %e,
                "could not note a run audited; a restarted gateway may audit it again"
            );
        }
        true
    }

    /// Record the audit events of the latest run once it has ended, once;
    /// whether it is still going.
    pub async fn reconcile(&self, db: &SqlitePool, fallback: UserId) -> bool {
        let _one = self.reconciling.lock().await;
        match self.seen().await {
            Seen::Nothing => false,
            Seen::Launch { launch, .. } => {
                let Some(error) = &launch.failed else {
                    return true;
                };
                if self.note_audited(&launch.run_id.to_string(), true) {
                    let seconds = (chrono::Utc::now() - launch.started_at).num_seconds();
                    let (action, details) = match launch.op {
                        Op::Backup => (
                            "backup.failed",
                            json!({
                                "run_id": launch.run_id.to_string(), "step": "launch",
                                "error": error, "seconds": seconds,
                            }),
                        ),
                        _ => (
                            "update.finished",
                            json!({
                                "run_id": launch.run_id.to_string(), "from": launch.from,
                                "to": launch.to, "outcome": Effective::Failed, "step": "launch",
                                "gateway_updated": false, "running": CURRENT, "backup": null,
                                "components": [], "error": error, "seconds": seconds,
                            }),
                        ),
                    };
                    crate::audit::record_user_action(db, launch.started_by, action, details).await;
                }
                false
            }
            Seen::Run {
                state, effective, ..
            } => {
                if effective == Effective::Running {
                    return true;
                }
                if self.note_audited(&state.run_id, true) {
                    let user = who(db, state.started_by.as_deref(), fallback).await;
                    for (action, details) in finished_events(&state, effective) {
                        crate::audit::record_user_action(db, user, action, details).await;
                    }
                }
                false
            }
        }
    }

    /// Look at the latest run now, and every few seconds while it goes,
    /// until its audit events are recorded.
    pub fn watch(self: &Arc<Self>, db: SqlitePool, fallback: UserId) {
        let this = Arc::clone(self);
        tokio::spawn(async move {
            while this.reconcile(&db, fallback).await {
                tokio::time::sleep(WATCH_EVERY).await;
            }
        });
    }
}

/// The user a run's events are recorded for: who started it, if they are
/// there still, else `fallback`.
async fn who(db: &SqlitePool, started_by: Option<&str>, fallback: UserId) -> UserId {
    let Some(id) = started_by.and_then(|s| s.parse::<UserId>().ok()) else {
        return fallback;
    };
    match lanting_db::repo::users::find_by_id(db, id).await {
        Ok(Some(_)) => id,
        _ => fallback,
    }
}

/// The audit events of run `state`, ended as `effective`.
fn finished_events(state: &State, effective: Effective) -> Vec<(&'static str, Value)> {
    let seconds = match (
        chrono::DateTime::parse_from_rfc3339(&state.started_at),
        chrono::DateTime::parse_from_rfc3339(&state.updated_at),
    ) {
        (Ok(start), Ok(end)) => Some((end - start).num_seconds()),
        _ => None,
    };
    let made = |trigger: &str| {
        state.backup.as_ref().map(|backup| {
            json!({
                "run_id": state.run_id, "trigger": trigger, "path": backup.path,
                "bytes": backup.bytes, "agents": backup.agents,
                "incomplete": backup.incomplete, "pruned": backup.pruned,
            })
        })
    };
    let mut events = Vec::new();
    match state.op {
        Op::Backup => match made("dashboard") {
            Some(details) => events.push(("backup.made", details)),
            None => events.push((
                "backup.failed",
                json!({
                    "run_id": state.run_id, "outcome": effective, "step": state.step,
                    "error": state.error, "seconds": seconds,
                }),
            )),
        },
        Op::Update | Op::Unknown => {
            let components: Vec<Value> = state
                .components
                .iter()
                .map(|c| {
                    json!({
                        "component": c.component, "from": c.from, "to": c.to, "status": c.status,
                    })
                })
                .collect();
            events.push((
                "update.finished",
                json!({
                    "run_id": state.run_id, "from": state.from, "to": state.to,
                    "outcome": effective, "step": state.step,
                    "gateway_updated": state.gateway_updated, "running": CURRENT,
                    "backup": state.backup.as_ref().map(|b| &b.path),
                    "components": components, "error": state.error, "seconds": seconds,
                }),
            ));
            if let Some(details) = made("update") {
                events.push(("backup.made", details));
            }
        }
    }
    events
}

#[cfg(test)]
impl Upgrade {
    /// One that can start nothing, for tests that do not look at it.
    pub(crate) fn idle() -> Self {
        Self::new(
            Arc::new(Settings::from_config(&GatewayConfig::default())),
            Host {
                root: false,
                pid: std::process::id(),
                dir: None,
                systemd_run: None,
                release_for_arch: true,
                owner: 0,
                home: None,
                config: None,
                data_dir: None,
            },
            Arc::new(tests::Script::default()),
        )
    }
}

#[cfg(test)]
pub(crate) mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    use std::os::unix::process::ExitStatusExt as _;

    /// What each program answers: `(exit code, stdout, stderr)` by the
    /// program's name and the arguments joined with spaces.
    type Answer = Box<dyn Fn(&str, &str) -> (i32, String, String) + Send + Sync>;

    /// A host whose programs answer as told, and the calls made.
    #[derive(Default)]
    pub(crate) struct Script {
        answer: Option<Answer>,
        pub(crate) calls: Mutex<Vec<(String, Vec<String>)>>,
    }

    impl std::fmt::Debug for Script {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("Script").finish_non_exhaustive()
        }
    }

    impl Script {
        pub(crate) fn answering(
            answer: impl Fn(&str, &str) -> (i32, String, String) + Send + Sync + 'static,
        ) -> Self {
            Self {
                answer: Some(Box::new(answer)),
                calls: Mutex::default(),
            }
        }
    }

    #[async_trait::async_trait]
    impl Launcher for Script {
        async fn run(
            &self,
            program: &Path,
            args: &[String],
            _within: Duration,
        ) -> std::io::Result<std::process::Output> {
            let name = program
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            self.calls
                .lock()
                .unwrap()
                .push((program.to_string_lossy().into_owned(), args.to_vec()));
            let Some(answer) = &self.answer else {
                return Err(std::io::Error::other("no such program here"));
            };
            let (code, stdout, stderr) = answer(&name, &args.join(" "));
            Ok(std::process::Output {
                status: std::process::ExitStatus::from_raw(code << 8),
                stdout: stdout.into_bytes(),
                stderr: stderr.into_bytes(),
            })
        }
    }

    fn uid_of(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().uid()
    }

    fn facts() -> Facts {
        Facts {
            enabled: true,
            root: true,
            pid: 42,
            unit_pid: Some(42),
            systemd_run: Some("/usr/bin/systemd-run".into()),
            systemd: Some(252),
            cli: Cli::At("/usr/local/bin/lanting".into()),
            release_for_arch: true,
        }
    }

    #[test]
    fn the_dashboard_starts_a_run_only_where_it_can() {
        let ready = availability(&facts()).expect("ready");
        assert_eq!(
            ready,
            Ready {
                systemd_run: "/usr/bin/systemd-run".into(),
                cli: "/usr/local/bin/lanting".into(),
                exec: true,
            }
        );
        let not = |change: fn(&mut Facts)| {
            let mut facts = facts();
            change(&mut facts);
            availability(&facts).expect_err("not ready")
        };
        assert_eq!(not(|f| f.enabled = false), Reason::Disabled);
        assert_eq!(not(|f| f.root = false), Reason::NotRoot);
        assert_eq!(not(|f| f.unit_pid = None), Reason::NotSystemdUnit);
        assert_eq!(not(|f| f.unit_pid = Some(7)), Reason::NotSystemdUnit);
        assert_eq!(not(|f| f.systemd_run = None), Reason::NoSystemdRun);
        assert_eq!(not(|f| f.systemd = Some(235)), Reason::OldSystemd);
        assert_eq!(not(|f| f.cli = Cli::Missing), Reason::NoCli);
        assert_eq!(not(|f| f.cli = Cli::Unsafe), Reason::CliUnsafe);
        assert_eq!(
            not(|f| f.release_for_arch = false),
            Reason::NoReleaseForArch
        );
        // Switched off says so first, whatever else.
        let mut off = facts();
        off.enabled = false;
        off.root = false;
        assert_eq!(availability(&off), Err(Reason::Disabled));

        let older = |systemd: Option<u32>| {
            let mut facts = facts();
            facts.systemd = systemd;
            availability(&facts).expect("ready").exec
        };
        assert!(older(Some(240)));
        assert!(!older(Some(239)), "no --service-type=exec");
        assert!(!older(Some(236)));
        assert!(!older(None), "a version not read is taken for an old one");
        assert_eq!(
            serde_json::to_value(Reason::NoReleaseForArch).unwrap(),
            "no_release_for_arch"
        );
        assert_eq!(
            serde_json::to_value(Reason::NotSystemdUnit).unwrap(),
            "not_systemd_unit"
        );

        assert_eq!(
            systemd_version("systemd 252 (252.22-1~deb12u1)\n+PAM +AUDIT"),
            Some(252)
        );
        assert_eq!(systemd_version("systemd 239\n"), Some(239));
        assert_eq!(systemd_version("something else"), None);
    }

    #[test]
    fn only_lanting_of_root_s_alone_is_run() {
        let dir = tempfile::tempdir().unwrap();
        let me = uid_of(dir.path());
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(cli_at(None, me), Cli::Missing);
        assert_eq!(cli_at(Some(dir.path()), me), Cli::Missing);
        let cli = dir.path().join("lanting");
        std::fs::write(&cli, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(cli_at(Some(dir.path()), me), Cli::At(cli.clone()));
        assert_eq!(cli_at(Some(dir.path()), me + 1), Cli::Unsafe, "not root's");
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o775)).unwrap();
        assert_eq!(cli_at(Some(dir.path()), me), Cli::Unsafe, "group writes");
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(cli_at(Some(dir.path()), me), Cli::Unsafe, "not executable");
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
        assert_eq!(
            cli_at(Some(dir.path()), me),
            Cli::Unsafe,
            "anyone may replace it"
        );
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::remove_file(&cli).unwrap();
        std::os::unix::fs::symlink("/bin/true", &cli).unwrap();
        assert_eq!(cli_at(Some(dir.path()), me), Cli::Unsafe, "a link");
    }

    #[test]
    fn only_a_checked_tag_and_ids_reach_systemd_run() {
        for bad in [
            "0.4.2",
            "v0.4",
            "v0.4.2-rc1",
            "v0.4.2 --no-backup",
            "v 0.4.2",
            "v0.4.2\n",
            "v+1.2.3",
            "",
        ] {
            assert_eq!(Tag::parse(bad), None, "{bad:?}");
        }
        let tag = Tag::parse("v0.4.2").expect("a tag");
        let run = Uuid::parse_str("0193d2a4-0000-7000-8000-000000000001").unwrap();
        let user = Uuid::parse_str("0193d2a4-0000-7000-8000-0000000000aa").unwrap();
        let cli = Path::new("/usr/local/bin/lanting");
        assert_eq!(
            launch_args(cli, &Job::Update(tag), run, user, true),
            [
                "--unit=lanting-update",
                "--description=Lanting update to v0.4.2, from the dashboard",
                "--service-type=exec",
                "--collect",
                "--quiet",
                "--no-ask-password",
                "-p",
                "SyslogIdentifier=lanting-update",
                "-p",
                "TimeoutStopSec=60",
                "/usr/local/bin/lanting",
                "update",
                "--version",
                "v0.4.2",
                "--from-dashboard",
                "0193d2a4-0000-7000-8000-000000000001",
                "--started-by",
                "0193d2a4-0000-7000-8000-0000000000aa",
            ]
        );
        assert_eq!(
            launch_args(cli, &Job::Backup, run, user, false),
            [
                "--unit=lanting-update",
                "--description=Lanting backup, from the dashboard",
                "--collect",
                "--quiet",
                "--no-ask-password",
                "-p",
                "SyslogIdentifier=lanting-update",
                "-p",
                "TimeoutStopSec=60",
                "-p",
                "Nice=10",
                "-p",
                "IOSchedulingClass=idle",
                "/usr/local/bin/lanting",
                "backup",
                "--from-dashboard",
                "0193d2a4-0000-7000-8000-000000000001",
                "--started-by",
                "0193d2a4-0000-7000-8000-0000000000aa",
            ]
        );
    }

    fn at(seconds_ago: i64) -> String {
        (chrono::Utc::now() - chrono::Duration::seconds(seconds_ago)).to_rfc3339()
    }

    #[test]
    fn a_run_nothing_runs_of_any_more_was_interrupted() {
        let now = chrono::Utc::now();
        let mut state = State::new("r1", Op::Update, None, &at(120), 7);
        state.updated_at = at(60);
        assert_eq!(effective(&state, false, now), Effective::Interrupted);
        assert_eq!(
            effective(&state, true, now),
            Effective::Running,
            "its lock is held"
        );
        state.updated_at = at(5);
        assert_eq!(
            effective(&state, false, now),
            Effective::Running,
            "written a moment ago"
        );
        state.updated_at = (now + chrono::Duration::seconds(300)).to_rfc3339();
        assert_eq!(
            effective(&state, false, now),
            Effective::Running,
            "a clock set back"
        );
        state.updated_at = "not a time".into();
        assert_eq!(effective(&state, false, now), Effective::Interrupted);
        state.outcome = Outcome::Unknown;
        assert_eq!(effective(&state, false, now), Effective::Interrupted);
        for (outcome, shown) in [
            (Outcome::Succeeded, Effective::Succeeded),
            (Outcome::Failed, Effective::Failed),
            (Outcome::RolledBack, Effective::RolledBack),
        ] {
            state.outcome = outcome;
            assert_eq!(effective(&state, false, now), shown);
            assert_eq!(effective(&state, true, now), shown);
        }
        assert_eq!(
            serde_json::to_value(Effective::RolledBack).unwrap(),
            "rolled_back"
        );
    }

    #[test]
    fn the_check_of_the_components_is_read_by_its_format() {
        let printed = r#"{"format": 1,
            "gateway": {"installed": "0.4.1", "latest": "v0.4.2", "newer": true, "status": "newer"},
            "components": [
              {"component": "gateway", "installed": "0.4.1", "latest": "v0.4.2", "status": "newer", "result": "newer release out", "failed": false},
              {"component": "lanting-channel-lark", "installed": "0.2.9", "latest": null, "status": "failed", "result": "failed: x", "failed": true},
              {"component": "later", "status": "renamed"}
            ]}"#
        .replace('\n', " ");
        let rows = parse_check(&format!("\n{printed}\n")).expect("read");
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].status, ComponentStatus::Newer);
        assert_eq!(rows[1].latest, None);
        assert!(rows[1].failed);
        assert_eq!(rows[2].status, ComponentStatus::Unknown);
        assert!(parse_check(r#"{"format": 2, "components": []}"#).is_err());
        assert!(parse_check("").is_err());
        assert!(parse_check("Lanting 0.4.1 is the latest release.").is_err());
    }

    /// An `Upgrade` on a host made in `root`: `lanting` in `bin`, data in
    /// `data`, backups in `home`, programs answering as `script` does.
    pub(crate) fn on_host(root: &Path, script: Arc<Script>) -> Upgrade {
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cli = bin.join("lanting");
        std::fs::write(&cli, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        let data = root.join("data");
        let home = root.join("home");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        Upgrade::new(
            Arc::new(Settings::from_config(&GatewayConfig::default())),
            Host {
                root: true,
                pid: 4242,
                owner: uid_of(&bin),
                dir: Some(bin),
                systemd_run: Some("/usr/bin/systemd-run".into()),
                release_for_arch: true,
                home: Some(home),
                config: Some(root.join("config.toml")),
                data_dir: Some(data),
            },
            script,
        )
    }

    /// Programs as on a server whose gateway runs as the unit, with pid
    /// 4242, and where `lanting-update` is `unit`.
    pub(crate) fn server(unit: &'static str) -> Script {
        Script::answering(move |program, args| match (program, args) {
            ("systemctl", "show -p MainPID --value lanting") => (0, "4242\n".into(), String::new()),
            ("systemctl", "--version") => (0, "systemd 255 (255.4)\n".into(), String::new()),
            ("systemctl", "show -p ActiveState --value lanting-update") => {
                (0, format!("{unit}\n"), String::new())
            }
            ("systemd-run", _) => (0, String::new(), String::new()),
            ("journalctl", _) => (
                0,
                "Error: --from-dashboard runs as root\n".into(),
                String::new(),
            ),
            _ => (1, String::new(), format!("{program} {args}: not here")),
        })
    }

    fn write_state(upgrade: &Upgrade, state: &State) {
        let path = upgrade.host.state_path().unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, serde_json::to_string(state).unwrap()).unwrap();
    }

    async fn audited(db: &SqlitePool, action: &str) -> Vec<Value> {
        lanting_db::repo::audit::list(
            db,
            lanting_db::repo::audit::ListFilter {
                limit: 100,
                action_prefix: Some(action.into()),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.action == action)
        .map(|e| e.details)
        .collect()
    }

    #[tokio::test]
    async fn each_run_s_end_is_audited_once() {
        let (app, bootstrap) = crate::auth::tests::state_with(false).await;
        let db = app.db.clone();
        let root = tempfile::tempdir().unwrap();
        let upgrade = on_host(root.path(), Arc::new(server("inactive")));
        assert!(!upgrade.reconcile(&db, bootstrap).await, "no run yet");

        let mut state = State::new("r1", Op::Update, Some(&bootstrap.to_string()), &at(90), 1);
        state.from = Some("0.4.1".into());
        state.to = Some("v0.4.2".into());
        state.updated_at = at(1);
        write_state(&upgrade, &state);
        assert!(upgrade.reconcile(&db, bootstrap).await, "it runs");
        assert!(audited(&db, "update.finished").await.is_empty());

        state.backup = Some(lanting_core::upgrade::Backup {
            path: "/root/lanting-backup-before-v0.4.2-20261219-101500.tar.gz".into(),
            bytes: 2048,
            agents: 2,
            ..Default::default()
        });
        state.gateway_updated = true;
        state.finish(Outcome::Succeeded, &at(0), None);
        write_state(&upgrade, &state);
        assert!(!upgrade.reconcile(&db, bootstrap).await);
        assert!(!upgrade.reconcile(&db, bootstrap).await);
        // A gateway started again reads which it audited.
        let restarted = on_host(root.path(), Arc::new(server("inactive")));
        assert!(!restarted.reconcile(&db, bootstrap).await);
        let finished = audited(&db, "update.finished").await;
        assert_eq!(finished.len(), 1, "{finished:?}");
        assert_eq!(finished[0]["run_id"], "r1");
        assert_eq!(finished[0]["outcome"], "succeeded");
        assert_eq!(finished[0]["to"], "v0.4.2");
        assert_eq!(finished[0]["gateway_updated"], true);
        assert_eq!(finished[0]["running"], CURRENT);
        let made = audited(&db, "backup.made").await;
        assert_eq!(made.len(), 1);
        assert_eq!(made[0]["trigger"], "update");
        assert_eq!(made[0]["bytes"], 2048);

        // A run killed half way is audited as interrupted, once.
        let mut killed = State::new("r2", Op::Backup, None, &at(300), 1);
        killed.updated_at = at(200);
        write_state(&upgrade, &killed);
        assert!(!upgrade.reconcile(&db, bootstrap).await);
        assert!(!upgrade.reconcile(&db, bootstrap).await);
        let failed = audited(&db, "backup.failed").await;
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0]["outcome"], "interrupted");
        let audited_file = std::fs::read_to_string(upgrade.host.audited_path().unwrap()).unwrap();
        assert_eq!(audited_file, "r1\nr2\n");
    }

    #[test]
    fn backups_are_listed_with_how_to_restore_them() {
        let root = tempfile::tempdir().unwrap();
        let upgrade = on_host(root.path(), Arc::new(Script::default()));
        let home = upgrade.host.home.clone().unwrap();
        let cli = upgrade.host.dir.clone().unwrap().join("lanting");
        let noted = home.join("lanting-backup-before-v0.4.2-20261219-101500.tar.gz");
        std::fs::write(&noted, vec![0; 10]).unwrap();
        let note = lanting_core::backup::Note {
            format: 1,
            lanting_version: "0.0.1".into(),
            created_at: "2026-12-19T10:15:00+00:00".into(),
            agents: 3,
            incomplete: vec!["agent x: busy".into()],
            kind: Kind::BeforeUpdate,
            for_release: Some("v0.4.2".into()),
        };
        std::fs::write(
            lanting_core::backup::note_path(&noted),
            serde_json::to_string(&note).unwrap(),
        )
        .unwrap();
        let plain = home.join("lanting-backup-20261201-000000.tar.gz");
        std::fs::write(&plain, vec![0; 5]).unwrap();
        // Not backups, or not to be followed.
        std::fs::write(
            home.join("lanting-backup-20261202-000000.tar.gz.partial"),
            "x",
        )
        .unwrap();
        std::fs::write(home.join("notes.txt"), "x").unwrap();
        std::fs::create_dir(home.join("lanting-backup-20261203-000000.tar.gz")).unwrap();
        std::os::unix::fs::symlink(&plain, home.join("lanting-backup-20261204-000000.tar.gz"))
            .unwrap();

        let backups = upgrade.backups();
        assert_eq!(backups.dir.as_deref(), Some(home.to_str().unwrap()));
        assert_eq!(backups.keep, 5);
        assert!(backups.free_bytes.is_some());
        let names: Vec<&str> = backups.items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "lanting-backup-before-v0.4.2-20261219-101500.tar.gz",
                "lanting-backup-20261201-000000.tar.gz",
            ]
        );
        let first = &backups.items[0];
        assert_eq!(first.bytes, 10);
        assert_eq!(first.kind, Kind::BeforeUpdate);
        assert_eq!(first.made_by.as_deref(), Some("0.0.1"));
        assert_eq!(first.for_release.as_deref(), Some("v0.4.2"));
        assert_eq!(
            first.created_at.as_deref(),
            Some("2026-12-19T10:15:00+00:00")
        );
        assert_eq!(
            first.incomplete.as_deref(),
            Some(&["agent x: busy".to_string()][..])
        );
        let config = root.path().join("config.toml");
        let restore = |archive: &Path| {
            format!(
                "sudo env HOME={} LANTING_CONFIG={} {} restore --force {}",
                home.display(),
                config.display(),
                cli.display(),
                archive.display()
            )
        };
        let prefix = cli.parent().unwrap().display();
        assert_eq!(
            first.restore,
            [
                "sudo systemctl stop lanting".to_string(),
                format!(
                    "curl -fsSL {INSTALL_SH} | sudo LANTING_VERSION=v0.0.1 \
                     LANTING_SKIP_SETUP=1 LANTING_PREFIX={prefix} bash"
                ),
                restore(&noted),
                "sudo systemctl start lanting".to_string(),
            ]
        );
        let second = &backups.items[1];
        assert_eq!(second.kind, Kind::Manual);
        assert_eq!(second.made_by, None);
        assert_eq!(second.incomplete, None, "no note to say");
        assert_eq!(second.for_release, None);
        assert_eq!(
            second.created_at.as_deref(),
            Some("2026-12-01T00:00:00+00:00")
        );
        assert_eq!(
            second.restore,
            [
                "sudo systemctl stop lanting".to_string(),
                restore(&plain),
                "sudo systemctl start lanting".to_string(),
            ]
        );
    }

    #[test]
    fn restoring_puts_back_the_release_a_backup_needs() {
        let with = Restoring {
            cli: Path::new("/usr/local/bin/lanting"),
            home: Path::new("/root"),
            config: None,
            current: "0.4.2",
        };
        let archive = Path::new("/root/lanting-backup-20261219-101500.tar.gz");
        let installs = |made_by: Option<&str>, kind: Kind| {
            restore_commands(archive, made_by, kind, &with)
                .iter()
                .find(|c| c.starts_with("curl "))
                .cloned()
        };
        assert_eq!(
            installs(Some("0.4.1"), Kind::BeforeUpdate).as_deref(),
            Some(
                "curl -fsSL https://raw.githubusercontent.com/amplimit/lanting/main/install.sh | \
                 sudo LANTING_VERSION=v0.4.1 LANTING_SKIP_SETUP=1 bash"
            )
        );
        assert_eq!(installs(Some("0.4.2"), Kind::BeforeUpdate), None, "it runs");
        assert_eq!(
            installs(Some("0.4.1"), Kind::Manual),
            None,
            "older, restored by this"
        );
        assert!(installs(Some("0.4.3"), Kind::Manual).is_some(), "newer");
        assert_eq!(installs(None, Kind::BeforeUpdate), None, "unknown");
        assert_eq!(installs(Some("0.4.1; rm -rf /"), Kind::BeforeUpdate), None);
        assert_eq!(
            restore_commands(archive, None, Kind::Manual, &with)[1],
            "sudo env HOME=/root /usr/local/bin/lanting restore --force \
             /root/lanting-backup-20261219-101500.tar.gz"
        );
        assert_eq!(quoted("/a b/it's"), r"'/a b/it'\''s'");
        assert_eq!(quoted(""), "''");
        assert_eq!(quoted("/root/x-1.tar.gz"), "/root/x-1.tar.gz");
        assert_eq!(
            release_in_name("lanting-backup-before-v0.4.2-20261219-101500.tar.gz").as_deref(),
            Some("v0.4.2")
        );
        assert_eq!(
            release_in_name("lanting-backup-20261219-101500.tar.gz"),
            None
        );
    }

    #[test]
    fn the_update_lock_is_seen_held() {
        let dir = tempfile::tempdir().unwrap();
        let me = uid_of(dir.path());
        assert_eq!(lock_held(dir.path(), me), Ok(false), "no file");
        let path = dir.path().join(LOCK_FILE);
        std::fs::write(&path, "1\n").unwrap();
        assert_eq!(lock_held(dir.path(), me), Ok(false));
        let holder = std::fs::File::open(&path).unwrap();
        holder.lock().unwrap();
        assert_eq!(lock_held(dir.path(), me), Ok(true));
        drop(holder);
        assert_eq!(lock_held(dir.path(), me), Ok(false), "let go");
        assert!(lock_held(dir.path(), me + 1).is_err(), "not root's");
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", &path).unwrap();
        assert!(lock_held(dir.path(), me).is_err(), "a link");
    }
}
