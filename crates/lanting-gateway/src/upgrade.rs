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

/// How long `systemctl` and `journalctl` may take.
const COMMAND_WITHIN: Duration = Duration::from_secs(15);

/// How long `systemd-run` may take. With `--no-block` it answers once
/// systemd has queued the unit's start, but asking systemd may itself take
/// the 25 seconds it waits for an answer: longer than that, so that it says
/// how it went rather than being cut off.
const LAUNCH_WITHIN: Duration = Duration::from_secs(40);

/// How long after `systemd-run` gave no answer, or failed, the run's unit
/// may stay away, with no state of the run, before the run is taken for
/// never begun: longer than `systemd-run` waits for systemd.
const UNSURE_SETTLE: Duration = Duration::from_secs(30);

/// How long the run's unit may stay loaded, ended (inactive or failed) and
/// with no job, before it is taken for gone: one that something refers to
/// is not unloaded, and would otherwise hold off every run after it.
const UNIT_LINGER: Duration = Duration::from_secs(30);

/// The variables of the gateway's environment a run is given, when set: how
/// it reaches GitHub.
const PASSED_ENV: [&str; 8] = [
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
];

/// What the components say while the dashboard may not start a run.
const COMPONENTS_OFF: &str =
    "not checked: update_from_dashboard = false in config.toml, and checking runs lanting";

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

/// systemd from which `systemd-run --collect` is there (`--no-block` is from
/// 220), and from which `--service-type=exec` is, with which the unit is
/// active only once the program runs. `systemd-run --no-block` waits for
/// neither: a program that cannot be run is told by its unit going away
/// with no state of the run, and by the journal.
const SYSTEMD_COLLECT: u32 = 236;
const SYSTEMD_EXEC: u32 = 240;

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
    pub fn dashboard_may_start(&self) -> bool {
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

    /// Where the environment a run is given is, beside the state: a path
    /// systemd takes, so absolute.
    fn env_path(&self) -> Option<PathBuf> {
        self.data_dir.as_deref().and_then(|dir| {
            std::path::absolute(dir.join(lanting_core::upgrade::STATE_DIR).join("env")).ok()
        })
    }
}

/// `name`, an executable on `PATH` (or in `/usr/bin` or `/bin`).
pub(crate) fn on_path(name: &str) -> Option<PathBuf> {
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
        let mut command = tokio::process::Command::new(program);
        // Killed before the gateway when the host runs out of memory. What
        // systemd-run starts is not a child of the gateway's.
        #[cfg(target_os = "linux")]
        lanting_spawner::ns_setup::with_agent_oom_score(command.as_std_mut());
        let output = command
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
    // Passed to systemd-run as text, which it may expand.
    if !safe(&meta)
        || !dir_safe
        || meta.mode() & 0o100 == 0
        || !path.to_str().is_some_and(plain_path)
    {
        return Cli::Unsafe;
    }
    Cli::At(path)
}

/// Whether `path` holds nothing that `systemd-run` or a shell could read as
/// more than a path: no `=`, `$`, `%`, white space, quotes, backslash or
/// control characters.
fn plain_path(path: &str) -> bool {
    !path.chars().any(|c| {
        c.is_whitespace() || c.is_control() || matches!(c, '=' | '$' | '%' | '\'' | '"' | '\\')
    })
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

/// The variables of the gateway's environment a run is given, as `get`
/// reads them: [`PASSED_ENV`], and in a build with the `e2e` feature
/// `LANTING_TEST_RELEASES`. One empty, or holding a line break, is left out.
fn passed_env(get: impl Fn(&str) -> Option<String>) -> Vec<(String, String)> {
    let mut names = PASSED_ENV.to_vec();
    if cfg!(feature = "e2e") {
        names.push("LANTING_TEST_RELEASES");
    }
    names
        .into_iter()
        .filter_map(|name| {
            let value = get(name)?;
            (!value.is_empty() && !value.contains(['\n', '\r', '\0']))
                .then(|| (name.to_string(), value))
        })
        .collect()
}

/// What `systemd-run` is given to start `job` as run `run_id` for user
/// `started_by`, with `cli`, the `lanting` beside the gateway, and
/// `env_file`, root's file of what the run is given of the gateway's
/// environment, if anything is; `exec` when it takes `--service-type=exec`.
/// The values themselves are never on the command line, nor in the unit's
/// properties others can read with `systemctl show`: only the file's path.
#[must_use]
pub fn launch_args(
    cli: &Path,
    job: &Job,
    run_id: Uuid,
    started_by: Uuid,
    env_file: Option<&Path>,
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
            // Answer once the start is queued, without waiting for it: how
            // the run goes is read from its unit and its state.
            "--no-block",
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
    if let Some(file) = env_file {
        args.extend([
            "-p".into(),
            format!("EnvironmentFile={}", file.to_string_lossy()),
        ]);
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

/// How [`RUN_UNIT`] is, as `systemctl show -p LoadState -p ActiveState -p
/// Job -p StateChangeTimestampMonotonic` prints it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RunUnit {
    /// `LoadState=loaded`.
    loaded: bool,
    active: String,
    /// A job of it is queued or runs: its start, say.
    job: bool,
    /// How long ago its `ActiveState` last changed, when systemd says.
    still_for: Option<Duration>,
}

impl RunUnit {
    /// The unit as on a host without systemd: never there.
    fn none() -> Self {
        Self {
            loaded: false,
            active: "inactive".into(),
            job: false,
            still_for: None,
        }
    }

    /// Whether the unit is there: loaded, or with a job. A unit that ended
    /// is gone (`--collect` unloads it), as is one never started; so is one
    /// left loaded, ended and with no job for [`UNIT_LINGER`].
    fn there(&self) -> bool {
        let lingers = matches!(self.active.as_str(), "inactive" | "failed")
            && self.still_for.is_some_and(|still| still >= UNIT_LINGER);
        self.job || (self.loaded && !lingers)
    }

    /// Whether its process was started: with no `ExecStartPre=`, the unit
    /// leaves `inactive` only once systemd has forked it.
    fn up(&self) -> bool {
        matches!(
            self.active.as_str(),
            "active" | "activating" | "deactivating" | "reloading"
        )
    }

    /// Whether it may yet read the file of what a run is given: its start
    /// is queued and its process not forked (systemd reads the file then).
    fn may_read_env(&self) -> bool {
        self.job && !self.up()
    }
}

/// `CLOCK_MONOTONIC` now, in microseconds: the clock of systemd's
/// `*TimestampMonotonic`.
fn monotonic_now() -> Option<u64> {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `now` is a valid timespec to write to.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut now) } != 0 {
        return None;
    }
    let seconds = u64::try_from(now.tv_sec).ok()?;
    let nanos = u64::try_from(now.tv_nsec).ok()?;
    Some(
        seconds
            .saturating_mul(1_000_000)
            .saturating_add(nanos / 1000),
    )
}

/// [`RunUnit`] in what `systemctl show` printed, whatever the order of its
/// lines; `None` without a `LoadState`. `Job` is printed only, or only with
/// a value, while there is one.
fn read_unit(printed: &str) -> Option<RunUnit> {
    let mut load = None;
    let mut active = String::new();
    let mut job = false;
    let mut changed = None;
    for line in printed.lines() {
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match name.trim() {
            "LoadState" => load = Some(value.to_string()),
            "ActiveState" => active = value.to_string(),
            "Job" => job = !value.is_empty() && value != "0",
            "StateChangeTimestampMonotonic" => {
                changed = value.parse::<u64>().ok().filter(|at| *at > 0);
            }
            _ => {}
        }
    }
    let load = load.filter(|load| !load.is_empty())?;
    let still_for = changed
        .zip(monotonic_now())
        .map(|(at, now)| Duration::from_micros(now.saturating_sub(at)));
    Some(RunUnit {
        loaded: load == "loaded",
        active,
        job,
        still_for,
    })
}

/// Whether what `systemd-run` said, failing, is that asking systemd timed
/// out: systemd may have queued the start all the same.
fn timed_out(said: &str) -> bool {
    let said = said.to_ascii_lowercase();
    said.contains("timed out") || said.contains("etimedout")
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
    /// A check runs now.
    pub pending: bool,
}

/// The components as last checked, and when, for how soon to check again.
#[derive(Debug, Default)]
struct ComponentsKept {
    shown: Components,
    at: Option<tokio::time::Instant>,
}

/// The check of the components that runs: let go of, the check is no longer
/// pending, also when its task stopped half way, which is then said. A
/// panic unwinds only where it is built so (tests, a debug build): a
/// release build aborts on one (`panic = "abort"`), gateway and all.
struct ComponentsPending<'a>(&'a RwLock<ComponentsKept>);

impl Drop for ComponentsPending<'_> {
    fn drop(&mut self) {
        let mut kept = self.0.write().unwrap_or_else(PoisonError::into_inner);
        if kept.shown.pending {
            kept.shown.pending = false;
            kept.shown.error = Some("the check of the components stopped before it ended".into());
        }
    }
}

/// `text` without what a terminal or a page would take for more than text:
/// control characters (line breaks kept, tabs made spaces), terminal escape
/// sequences, and the marks that turn text around.
fn plain(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => {
                // ESC [ ... ends with a byte from @ to ~.
                if chars.next_if_eq(&'[').is_some() {
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
            }
            '\n' => out.push('\n'),
            '\t' => out.push(' '),
            '\u{061c}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}' => {}
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// The last lines of what a program printed, for an error, as plain text.
fn tail(printed: &[u8]) -> String {
    let text = plain(&String::from_utf8_lossy(printed));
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

/// Whether a run's unit was started.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Begun {
    Yes,
    /// `systemd-run` gave no answer, or failed, as this says: systemd may
    /// have queued it all the same. Until the unit or the run's state is
    /// seen, or for [`UNSURE_SETTLE`] is not, it is not known.
    Unknown(String),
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
    /// When `systemd-run` answered, or was given up on.
    at: Instant,
    begun: Begun,
    /// Its `update.started` or `backup.started` is recorded.
    started_noted: bool,
    /// It did not start, or ended before it wrote its state, and why.
    failed: Option<String>,
}

impl Launch {
    /// How long its unit may be gone, with no state of it, before that is
    /// taken for its failing.
    fn settle(&self) -> Duration {
        match self.begun {
            Begun::Unknown(_) => UNSURE_SETTLE,
            Begun::Yes => LAUNCH_SETTLE,
        }
    }

    /// Whether this launch is what there is to show rather than `state`:
    /// that is not its run's, and did not start after it.
    fn shown_over(&self, state: &State) -> bool {
        !of_run(state, self.run_id)
            && chrono::DateTime::parse_from_rfc3339(&state.started_at)
                .ok()
                .is_none_or(|at| at.to_utc() <= self.started_at)
    }

    /// `update.start_failed` or `backup.start_failed`, for a run that did not
    /// begin, as `error` says.
    fn start_failed(&self, error: &str) -> (&'static str, Value) {
        let run_id = self.run_id.to_string();
        match self.op {
            Op::Backup => (
                "backup.start_failed",
                json!({ "run_id": run_id, "error": error }),
            ),
            Op::Update | Op::Unknown => (
                "update.start_failed",
                json!({ "run_id": run_id, "from": self.from, "to": self.to, "error": error }),
            ),
        }
    }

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
        if let (Begun::Unknown(why), None) = (&self.begun, &self.failed) {
            view["start_unknown"] = json!(why);
        }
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

/// The installer of release `v{version}`, as it was tagged.
fn install_sh(version: &str) -> String {
    format!("https://raw.githubusercontent.com/amplimit/lanting/v{version}/install.sh")
}

/// The commands that restore backup `archive`, made by `made_by` as `kind`.
/// A backup made before an update, by a release other than the one that
/// runs, or made by a newer release, is restored by that release, which
/// the installer of its tag puts back first (failing rather than building
/// something else when it cannot): a release restores what it knows the
/// databases of, and a backup made before an update is how to go back. The
/// restore then runs only if `lanting --version` says it is that release.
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
    let mut installed = None;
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
            "curl -fsSL {} | sudo LANTING_VERSION=v{version} LANTING_SKIP_SETUP=1{prefix} bash",
            install_sh(version)
        ));
        installed = Some(version);
    }
    let cli = quoted(&with.cli.to_string_lossy());
    let mut env = format!("HOME={}", quoted(&with.home.to_string_lossy()));
    if let Some(config) = with.config {
        env.push_str(&format!(
            " LANTING_CONFIG={}",
            quoted(&config.to_string_lossy())
        ));
    }
    let restore = format!(
        "sudo env {env} {cli} restore --force {}",
        quoted(&archive.to_string_lossy())
    );
    commands.push(match installed {
        Some(version) => format!(
            "if [ \"$({cli} --version)\" = 'lanting {version}' ]; then {restore}; else echo \
             'not restored: that lanting is not {version}' >&2; fi"
        ),
        None => restore,
    });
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

/// What of a run is audited, in the order it goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Noted {
    /// Nothing yet: its start is not known (`systemd-run` gave no answer,
    /// or failed). Should its state turn up, also to a gateway started
    /// again, its start and its end are recorded then.
    Pending,
    /// Its `*.start_failed`, and nothing since: should its state turn up
    /// after all, its start and its end are recorded then.
    StartFailed,
    /// Its `*.started`, recorded once it was seen to have begun.
    Started,
    /// Its end: nothing more is recorded of it.
    Ended,
}

impl Noted {
    /// The word after the run in the file; an end has none.
    fn word(self) -> Option<&'static str> {
        match self {
            Self::Pending => Some("pending"),
            Self::StartFailed => Some("start_failed"),
            Self::Started => Some("started"),
            Self::Ended => None,
        }
    }

    fn read(word: Option<&str>) -> Self {
        match word {
            Some("pending") => Self::Pending,
            Some("start_failed") => Self::StartFailed,
            Some("started") => Self::Started,
            _ => Self::Ended,
        }
    }
}

/// The runs audited, as kept in `path`: one a line, the run and what of it,
/// a run alone for its end.
fn read_audited(path: &Path) -> Vec<(String, Noted)> {
    read_small(path, STATE_MAX)
        .map(|text| {
            text.lines()
                .filter(|line| !line.trim().is_empty())
                .map(|line| {
                    let mut words = line.split_whitespace();
                    let run = words.next().unwrap_or_default().to_string();
                    (run, Noted::read(words.next()))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Keep `runs` in `path`, whole or not at all, as `owner`'s.
fn write_audited(path: &Path, runs: &[(String, Noted)], owner: u32) -> std::io::Result<()> {
    let text: String = runs
        .iter()
        .map(|(run, noted)| match noted.word() {
            Some(word) => format!("{run} {word}\n"),
            None => format!("{run}\n"),
        })
        .collect();
    write_whole(path, &text, owner)
}

/// `env` as systemd's `EnvironmentFile=` reads it: one `NAME="value"` a
/// line, with `"`, `\`, `` ` `` and `$` escaped, which every systemd since
/// 236 reads back as written (no value holds a line break or NUL, see
/// [`passed_env`]).
pub(crate) fn env_file_text(env: &[(String, String)]) -> String {
    env.iter()
        .map(|(name, value)| {
            let mut line = format!("{name}=\"");
            for c in value.chars() {
                if matches!(c, '"' | '\\' | '`' | '$') {
                    line.push('\\');
                }
                line.push(c);
            }
            line.push_str("\"\n");
            line
        })
        .collect()
}

/// Write `text` to `path`, root's alone (0600) and whole or not at all:
/// written to a new file in its directory and renamed over it. The
/// directory is made 0700 if it is not there; there already, it is opened
/// without following a link, must be `owner`'s (root's), and is made 0700
/// through the open directory, in which the file is then written.
pub(crate) fn write_whole(path: &Path, text: &str, owner: u32) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;
    use std::os::unix::io::AsRawFd as _;
    let dir = path
        .parent()
        .ok_or_else(|| std::io::Error::other("no directory"))?;
    let name = path
        .file_name()
        .ok_or_else(|| std::io::Error::other("no file name"))?
        .to_string_lossy();
    match std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700).create(dir)
    {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    let open = open_own_dir(dir, owner)?;
    if open.metadata()?.mode() & 0o777 != 0o700 {
        open.set_permissions(std::fs::Permissions::from_mode(0o700))?;
    }
    // The directory checked, reached through it.
    let within = PathBuf::from(format!("/proc/self/fd/{}", open.as_raw_fd()));
    let temporary = within.join(format!(".{name}.{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&temporary);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&temporary)?;
    let written = file
        .write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
        .and_then(|()| std::fs::rename(&temporary, within.join(&*name)));
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written
}

/// Directory `dir`, opened without following a link, and `owner`'s.
pub(crate) fn open_own_dir(dir: &Path, owner: u32) -> std::io::Result<std::fs::File> {
    let open = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir)
        .map_err(|e| match e.raw_os_error() {
            Some(libc::ELOOP | libc::ENOTDIR) => {
                std::io::Error::other(format!("{} is not a directory", dir.display()))
            }
            _ => e,
        })?;
    let uid = open.metadata()?.uid();
    if uid != owner {
        return Err(std::io::Error::other(format!(
            "{} is owned by uid {uid}, not root",
            dir.display()
        )));
    }
    Ok(open)
}

/// Remove `path`, if it is there, through its directory as [`write_whole`]
/// writes it: opened without following a link, and `owner`'s.
pub(crate) fn remove_whole(path: &Path, owner: u32) -> std::io::Result<()> {
    use std::os::unix::io::AsRawFd as _;
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(std::io::Error::other("no directory or no file name"));
    };
    let open = match open_own_dir(dir, owner) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    };
    let within = PathBuf::from(format!("/proc/self/fd/{}", open.as_raw_fd())).join(name);
    match std::fs::remove_file(within) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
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
    /// The last run this gateway started, until its state is there.
    launched: Mutex<Option<Launch>>,
    components: RwLock<ComponentsKept>,
    /// One look for audit events at a time.
    reconciling: tokio::sync::Mutex<()>,
    /// The runs audited, and what of each: `None` until read from their
    /// file.
    audited: Mutex<Option<Vec<(String, Noted)>>>,
    /// How often a run that goes is looked at.
    watch_every: Duration,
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
            reconciling: tokio::sync::Mutex::new(()),
            audited: Mutex::new(None),
            watch_every: WATCH_EVERY,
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

    /// How [`RUN_UNIT`] is; `None` when systemd could not be asked or did
    /// not say. A host without systemd has no such unit.
    async fn run_unit(&self) -> Option<RunUnit> {
        if self.host.systemd_run.is_none() {
            return Some(RunUnit::none());
        }
        let printed = self
            .printed(
                "systemctl",
                &[
                    "show",
                    "-p",
                    "LoadState",
                    "-p",
                    "ActiveState",
                    "-p",
                    "Job",
                    "-p",
                    "StateChangeTimestampMonotonic",
                    RUN_UNIT,
                ],
            )
            .await?;
        read_unit(&printed)
    }

    /// Whether no run may still read the file of what it is given, as far
    /// as can be told: the run this gateway started last, still to read it
    /// (`waiting`), once its unit is up (systemd reads the file before it
    /// forks the run's process); with none such, unless the unit's start
    /// is queued and its process not forked (a run a gateway before this
    /// one started, say). Nothing is taken for unneeded while systemd
    /// cannot say.
    async fn env_unneeded(&self, waiting: Option<Uuid>) -> bool {
        self.run_unit().await.is_some_and(|unit| match waiting {
            Some(_) => unit.up(),
            None => !unit.may_read_env(),
        })
    }

    /// Whether [`RUN_UNIT`] is there (loaded, or with a job queued); `None`
    /// when that cannot be told.
    async fn run_unit_there(&self) -> Option<bool> {
        self.run_unit().await.map(|unit| unit.there())
    }

    async fn facts(&self) -> Facts {
        let enabled = self.settings.dashboard_may_start();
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

    /// Refuses another run while one goes, or while that cannot be told.
    async fn idle_now(&self) -> Result<(), ApiError> {
        // Its audit events are this gateway's to record: not while another
        // run takes its place.
        let unsure = self
            .launched
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .filter(|launch| launch.failed.is_none() && launch.begun != Begun::Yes)
            .map(|launch| launch.run_id);
        if let Some(run) = unsure
            && !self.read_state().is_some_and(|s| of_run(&s, run))
        {
            return Err(ApiError::Conflict(format!(
                "whether the last update or backup from the dashboard started is not known yet; \
                 it is within {} seconds",
                UNSURE_SETTLE.as_secs()
            )));
        }
        let Some(unit) = self.run_unit().await else {
            return Err(ApiError::Unavailable(format!(
                "cannot tell whether an update or a backup from the dashboard runs: systemctl did \
                 not say how {RUN_UNIT} is"
            )));
        };
        if unit.there() {
            let how = if unit.job {
                format!("{}, with a job queued", unit.active)
            } else {
                unit.active
            };
            return Err(ApiError::Conflict(format!(
                "an update or a backup started from the dashboard runs (its unit {RUN_UNIT} is \
                 there: {how})"
            )));
        }
        match self.lock() {
            Ok(false) => Ok(()),
            Ok(true) => Err(ApiError::Conflict(
                "lanting update runs on the server".into(),
            )),
            Err(e) => Err(ApiError::Unavailable(format!(
                "cannot tell whether lanting update runs: {e}"
            ))),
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
        self.idle_now().await?;
        let run_id = Uuid::now_v7();
        let env = passed_env(|name| std::env::var(name).ok());
        let env_file = self.env_file(&env).map_err(|e| {
            ApiError::Unavailable(format!("could not write what the run is given: {e}"))
        })?;
        let args = launch_args(
            &ready.cli,
            &job,
            run_id,
            *user.as_uuid(),
            env_file.as_deref(),
            ready.exec,
        );
        let mut launch = Launch {
            run_id,
            op: job.op(),
            started_by: user,
            started_at: chrono::Utc::now(),
            from: None,
            to: None,
            at: Instant::now(),
            begun: Begun::Yes,
            started_noted: false,
            failed: None,
        };
        if let Job::Update(tag) = &job {
            launch.from = Some(CURRENT.to_string());
            launch.to = Some(tag.0.clone());
        }
        let answered = self
            .launcher
            .run(&ready.systemd_run, &args, LAUNCH_WITHIN)
            .await;
        launch.at = Instant::now();
        // What `systemd-run` said, failing other than by a timeout: the
        // request is answered so, while the run is looked for all the same.
        let mut refused = None;
        launch.begun = match answered {
            Ok(output) if output.status.success() => Begun::Yes,
            Ok(output) if output.status.code().is_some() => {
                let said = tail(&output.stderr);
                // Loaded meanwhile by another: one at a time.
                if said.contains("already") {
                    // The file written for this run is the one the other
                    // reads too: removed only when no run may still read it.
                    if self.env_unneeded(self.launch_to_read()).await {
                        self.remove_env_file();
                    }
                    return Err(ApiError::Conflict(format!(
                        "an update or a backup started from the dashboard runs: {said}"
                    )));
                }
                let why = format!("systemd-run failed: {said}");
                // Failing, systemd may have queued it all the same (asking
                // it timed out, or failed after the start was queued).
                if !timed_out(&said) {
                    refused = Some(why.clone());
                }
                Begun::Unknown(why)
            }
            Ok(output) => Begun::Unknown(format!("systemd-run ended with {}", output.status)),
            Err(e) => Begun::Unknown(format!("systemd-run gave no answer: {e}")),
        };
        if let Begun::Unknown(why) = &launch.begun {
            warn!(run = %run_id, error = %why, "not known whether a run from the dashboard started");
            // systemd may have started it all the same.
            let state_is_its = self.read_state().is_some_and(|s| of_run(&s, run_id));
            if state_is_its || self.run_unit_there().await == Some(true) {
                launch.begun = Begun::Yes;
            }
        }
        if launch.begun != Begun::Yes {
            // Noted before anything: a gateway started again records its
            // start should its state turn up, and its end.
            self.note_audited(&run_id.to_string(), Noted::Pending);
        }
        if launch.begun == Begun::Yes {
            info!(run = %run_id, op = ?launch.op, to = ?launch.to, "started from the dashboard");
            let (action, details) = self.started_event(
                launch.op,
                &run_id.to_string(),
                launch.from.as_deref(),
                launch.to.as_deref(),
            );
            crate::audit::record_user_action(db, user, action, details).await;
            launch.started_noted = true;
        }
        let pending = launch.begun != Begun::Yes;
        *self.launched.lock().unwrap_or_else(PoisonError::into_inner) = Some(launch.clone());
        // Looked at until its unit or its state is seen, or for a while is
        // not: only then is its `*.start_failed` recorded.
        self.watch(db.clone(), fallback);
        if let Some(why) = refused.filter(|_| pending) {
            warn!(run = %run_id, error = %why, "systemd-run did not start a run from the dashboard");
            return Err(ApiError::Unavailable(format!(
                "{why}; whether systemd started it all the same is looked at for {} seconds",
                UNSURE_SETTLE.as_secs()
            )));
        }
        Ok(launch.view(true))
    }

    /// Write `env` to the file the run is given, root's alone, and say where
    /// it is; nothing to pass, no file (one left from an earlier run is
    /// removed).
    fn env_file(&self, env: &[(String, String)]) -> std::io::Result<Option<PathBuf>> {
        let path = self.host.env_path();
        if env.is_empty() {
            if let Some(path) = &path {
                remove_whole(path, self.host.owner)?;
            }
            return Ok(None);
        }
        let path =
            path.ok_or_else(|| std::io::Error::other("the gateway has no data directory"))?;
        write_whole(&path, &env_file_text(env), self.host.owner)?;
        Ok(Some(path))
    }

    /// The run this gateway started last while it may still have to read
    /// the file of what it is given: not failed, and its state not there.
    fn launch_to_read(&self) -> Option<Uuid> {
        let run = self
            .launched
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .filter(|launch| launch.failed.is_none())
            .map(|launch| launch.run_id)?;
        (!self.read_state().is_some_and(|s| of_run(&s, run))).then_some(run)
    }

    /// Remove the file of what a run is given once no run is still to read
    /// it: the unit of the run this gateway started last is up (systemd
    /// reads the file before it forks the run's process, and only then is
    /// the unit activating or active), or the run has written its state,
    /// did not begin, or ended before it wrote one, or there is none (a
    /// gateway started again). A run being started meanwhile, which writes
    /// the file, leaves it be.
    async fn drop_env_file(&self) {
        let waiting = self.launch_to_read();
        let unneeded = self.env_unneeded(waiting).await;
        let Ok(_one) = self.launching.try_lock() else {
            return;
        };
        // Looked at again where no run starts: one started meanwhile is to
        // read it still.
        if !unneeded || self.launch_to_read() != waiting {
            return;
        }
        self.remove_env_file();
    }

    /// Remove the file of what a run is given, if it is there, through its
    /// directory as it is written.
    fn remove_env_file(&self) {
        if let Some(path) = self.host.env_path()
            && let Err(e) = remove_whole(&path, self.host.owner)
        {
            warn!(path = %path.display(), error = %e, "could not remove what a run was given");
        }
    }

    /// `update.started` or `backup.started`, for run `run_id` doing `op`,
    /// from release `from` to `to`.
    fn started_event(
        &self,
        op: Op,
        run_id: &str,
        from: Option<&str>,
        to: Option<&str>,
    ) -> (&'static str, Value) {
        let backup_dir = self
            .host
            .home
            .as_deref()
            .map(|h| h.to_string_lossy().into_owned());
        let keep = self.settings.backups_kept();
        match op {
            Op::Backup => (
                "backup.started",
                json!({ "run_id": run_id, "backup_dir": backup_dir, "keep": keep }),
            ),
            Op::Update | Op::Unknown => (
                "update.started",
                json!({
                    "run_id": run_id, "from": from, "to": to,
                    "backup_dir": backup_dir, "keep": keep,
                }),
            ),
        }
    }

    /// The run this gateway started last, brought up to date given whether
    /// its unit is there (`unit`): begun once its unit or its state is seen;
    /// failed once its unit has been gone a moment with no state of it. What
    /// cannot be told (`unit` is `None`) decides nothing. What is found is
    /// put in the run kept while that is still the one looked at, and only
    /// that: its `*.started` noted meanwhile stays noted.
    async fn launch_now(&self, unit: Option<bool>) -> Option<Launch> {
        let launch = self
            .launched
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()?;
        if launch.failed.is_some() {
            return Some(launch);
        }
        // Read after the unit was asked of: a run that wrote its state and
        // ended meanwhile is seen.
        let state_is_its = self.read_state().is_some_and(|s| of_run(&s, launch.run_id));
        let begun = state_is_its || unit == Some(true);
        let mut failed = None;
        if !begun && unit == Some(false) && launch.at.elapsed() >= launch.settle() {
            let said = self.journal(&launch).await;
            failed = Some(match (&launch.begun, said) {
                (Begun::Unknown(why), Some(said)) => {
                    format!("{why}, and the run did not begin: {said}")
                }
                (Begun::Unknown(why), None) => {
                    format!("{why}, and the run did not begin; see `journalctl -u {RUN_UNIT}`")
                }
                (_, Some(said)) => said,
                (_, None) => {
                    format!("it ended before it wrote how it went; see `journalctl -u {RUN_UNIT}`")
                }
            });
        }
        let mut kept = self.launched.lock().unwrap_or_else(PoisonError::into_inner);
        let now = kept.as_mut()?;
        if now.run_id == launch.run_id && now.failed.is_none() {
            if begun {
                now.begun = Begun::Yes;
            } else if failed.is_some() && now.begun == launch.begun {
                // Not if it was seen begun meanwhile: looked at again.
                now.failed = failed;
            }
        }
        Some(now.clone())
    }

    /// The latest run as it is now.
    async fn seen(&self) -> Seen {
        let unit = self.run_unit_there().await;
        let launch = self.launch_now(unit).await;
        let state = self.read_state();
        match (launch, state) {
            (Some(launch), state) if state.as_ref().is_none_or(|s| launch.shown_over(s)) => {
                Seen::Launch {
                    active: unit == Some(true) || launch.failed.is_none(),
                    launch,
                }
            }
            (_, Some(state)) => self.run_seen(state, unit),
            (_, None) => Seen::Nothing,
        }
    }

    /// Run `state`, given whether its unit is up: one whose unit cannot be
    /// told of is not taken for interrupted.
    fn run_seen(&self, state: State, unit: Option<bool>) -> Seen {
        let running =
            unit.unwrap_or(true) || self.lock().unwrap_or(false) || lanting_runs(state.pid);
        Seen::Run {
            effective: effective(&state, running, chrono::Utc::now()),
            active: running,
            state: Box::new(state),
        }
    }

    /// What run `launch`, whose unit is gone, printed, from the journal: only
    /// what its unit printed and what systemd said of it, as plain text.
    async fn journal(&self, launch: &Launch) -> Option<String> {
        let unit = format!("{RUN_UNIT}.service");
        let since = format!("--since=@{}", launch.started_at.timestamp() - 1);
        let printed = self
            .printed(
                "journalctl",
                &[
                    "-u",
                    &unit,
                    &since,
                    "-o",
                    "cat",
                    "--no-pager",
                    "--quiet",
                    "--lines=20",
                ],
            )
            .await?;
        let said = tail(printed.as_bytes());
        (!said.is_empty()).then_some(said)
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

    /// Look for the latest release, unless that was done a moment ago (the
    /// daily look included): then `true`. Meanwhile start checking what
    /// would become of each component, in the background, unless that was
    /// done a moment ago, runs already, or the dashboard may not start a run.
    /// With the look made, the newer releases of `packs`, the installed
    /// packs where the gateway looks daily, are looked for too.
    pub async fn check(
        self: &Arc<Self>,
        http: &reqwest::Client,
        packs: Option<&crate::packs::Installed>,
    ) -> bool {
        if self.settings.dashboard_may_start() {
            self.check_components_soon();
        }
        self.checks.check_now_with_packs(http, true, packs).await
    }

    /// Start checking the components, unless they were checked a moment ago
    /// or are being checked.
    fn check_components_soon(self: &Arc<Self>) {
        {
            let mut kept = self
                .components
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            let fresh = kept
                .at
                .is_some_and(|at| at.elapsed() < crate::update_check::ASKED_EVERY);
            if kept.shown.pending || fresh {
                return;
            }
            kept.shown.pending = true;
        }
        let this = Arc::clone(self);
        tokio::spawn(async move { this.check_components().await });
    }

    /// Run `lanting update --check --json` and keep what it says.
    async fn check_components(&self) {
        let _pending = ComponentsPending(&self.components);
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
                kept.shown.rows = rows;
                kept.shown.error = None;
            }
            Err(e) => kept.shown.error = Some(e),
        }
        kept.shown.at = Some(chrono::Utc::now().to_rfc3339());
        kept.shown.pending = false;
        kept.at = Some(tokio::time::Instant::now());
    }

    /// The components as last checked; none, and why, while the dashboard
    /// may not start a run.
    #[must_use]
    pub fn components(&self) -> Components {
        if !self.settings.dashboard_may_start() {
            return Components {
                error: Some(COMPONENTS_OFF.into()),
                ..Components::default()
            };
        }
        self.components
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .shown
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

    /// Note `noted` of run `run_id`: whether nothing of it as far on was
    /// noted before.
    fn note_audited(&self, run_id: &str, noted: Noted) -> bool {
        self.mark_audited(run_id, noted, |was| was.is_none_or(|was| was < noted))
            .is_some()
    }

    /// Note `noted` of run `run_id` if what was noted of it before (`None`:
    /// nothing) is as `may` says: what that was, when it was noted. It is
    /// kept in the file too, so a gateway started again does not record it
    /// again. A run whose id is not a UUID is never noted, nor recorded.
    fn mark_audited(
        &self,
        run_id: &str,
        noted: Noted,
        may: impl Fn(Option<Noted>) -> bool,
    ) -> Option<Option<Noted>> {
        if Uuid::parse_str(run_id).is_err() {
            warn!(run = %run_id.escape_debug(), "a run whose id is not a UUID is not audited");
            return None;
        }
        // The latest run keeps its line: were it dropped, its end would be
        // recorded again.
        let latest = self.read_state().map(|state| state.run_id);
        let mut audited = self.audited.lock().unwrap_or_else(PoisonError::into_inner);
        let path = self.host.audited_path();
        let runs =
            audited.get_or_insert_with(|| path.as_deref().map(read_audited).unwrap_or_default());
        let at = runs.iter().position(|(run, _)| run == run_id);
        let was = at.map(|at| runs[at].1);
        if !may(was) {
            return None;
        }
        match at {
            Some(at) => runs[at].1 = noted,
            None => runs.push((run_id.to_string(), noted)),
        }
        while runs.len() > AUDITED_KEPT {
            let Some(oldest) = runs
                .iter()
                .position(|(run, _)| Some(run) != latest.as_ref() && run != run_id)
            else {
                break;
            };
            runs.remove(oldest);
        }
        if let Some(path) = path
            && let Err(e) = write_audited(&path, runs, self.host.owner)
        {
            warn!(
                path = %path.display(),
                error = %e,
                "could not note a run audited; a restarted gateway may audit it again"
            );
        }
        Some(was)
    }

    /// Record the audit events of the latest run once it has ended, once;
    /// whether it is still going.
    pub async fn reconcile(&self, db: &SqlitePool, fallback: UserId) -> bool {
        let _one = self.reconciling.lock().await;
        let seen = self.seen().await;
        self.note_begun(db, &seen).await;
        self.drop_env_file().await;
        match seen {
            Seen::Nothing => false,
            Seen::Launch { launch, .. } => {
                let Some(error) = &launch.failed else {
                    return true;
                };
                // Not known to have begun: it did not, unless its state
                // turns up after all.
                let begun = launch.begun == Begun::Yes;
                let noted = if begun {
                    Noted::Ended
                } else {
                    Noted::StartFailed
                };
                if self.note_audited(&launch.run_id.to_string(), noted) {
                    let seconds = (chrono::Utc::now() - launch.started_at).num_seconds();
                    let (action, details) = match launch.op {
                        _ if !begun => launch.start_failed(error),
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
                // Not known to have started, or taken for not started, it
                // began all the same: its start is recorded now, once (also
                // by a gateway started again), and its end when it ends.
                let late = self.mark_audited(&state.run_id, Noted::Started, |was| {
                    matches!(was, Some(Noted::Pending | Noted::StartFailed))
                });
                if let Some(was) = late {
                    info!(run = %state.run_id, "a run not known to have started began after all");
                    let user = who(db, state.started_by.as_deref(), fallback).await;
                    let (action, mut details) = self.started_event(
                        state.op,
                        &state.run_id,
                        state.from.as_deref(),
                        state.to.as_deref(),
                    );
                    if was == Some(Noted::StartFailed) {
                        let corrects = match state.op {
                            Op::Backup => "backup.start_failed",
                            Op::Update | Op::Unknown => "update.start_failed",
                        };
                        details["corrects"] = json!(corrects);
                    }
                    crate::audit::record_user_action(db, user, action, details).await;
                }
                if effective == Effective::Running {
                    return true;
                }
                if self.note_audited(&state.run_id, Noted::Ended) {
                    let user = who(db, state.started_by.as_deref(), fallback).await;
                    for (action, details) in finished_events(&state, effective) {
                        crate::audit::record_user_action(db, user, action, details).await;
                    }
                }
                false
            }
        }
    }

    /// Record `update.started` or `backup.started` for the run this gateway
    /// started once it is known to have begun, when that was not known as it
    /// started; and let go of that run once its state is there, `seen`.
    async fn note_begun(&self, db: &SqlitePool, seen: &Seen) {
        // Read, noted and put back at once: whoever looks meanwhile sees it
        // noted, and nothing puts back that it is not.
        let begun = {
            let mut kept = self.launched.lock().unwrap_or_else(PoisonError::into_inner);
            kept.as_mut()
                .filter(|launch| launch.begun == Begun::Yes && !launch.started_noted)
                .map(|launch| {
                    launch.started_noted = true;
                    launch.clone()
                })
        };
        // Noted before it is recorded; not again if it was (from its state).
        if let Some(launch) = begun
            && self.note_audited(&launch.run_id.to_string(), Noted::Started)
        {
            info!(run = %launch.run_id, "a run from the dashboard started after all");
            let (action, details) = self.started_event(
                launch.op,
                &launch.run_id.to_string(),
                launch.from.as_deref(),
                launch.to.as_deref(),
            );
            crate::audit::record_user_action(db, launch.started_by, action, details).await;
        }
        // Its state there, the run is followed by it: a run taken for not
        // started is then recorded from its state.
        let mut kept = self.launched.lock().unwrap_or_else(PoisonError::into_inner);
        let done = kept.as_ref().is_some_and(|launch| {
            (launch.started_noted || launch.failed.is_some())
                && matches!(seen, Seen::Run { state, .. } if of_run(state, launch.run_id))
        });
        if done {
            *kept = None;
        }
    }

    /// Look at the latest run now, and every few seconds while it goes,
    /// until its audit events are recorded.
    pub fn watch(self: &Arc<Self>, db: SqlitePool, fallback: UserId) {
        let this = Arc::clone(self);
        tokio::spawn(async move {
            while this.reconcile(&db, fallback).await {
                tokio::time::sleep(this.watch_every).await;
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
    use axum::response::IntoResponse as _;
    use std::os::unix::fs::PermissionsExt as _;
    use std::os::unix::process::ExitStatusExt as _;

    /// What each program answers: `(exit code, stdout, stderr)` by the
    /// program's name and the arguments joined with spaces. A code below 0
    /// is no answer: the program took too long, with stderr as the error.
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
            if code < 0 {
                return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, stderr));
            }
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

        // A path systemd-run or a shell would read as more than a path.
        for name in [
            "a b", "a=b", "a$b", "a%b", "a'b", "a\"b", "a\\b", "a\tb", "a\u{7}b",
        ] {
            let odd = dir.path().join(name);
            std::fs::create_dir(&odd).unwrap();
            std::fs::set_permissions(&odd, std::fs::Permissions::from_mode(0o755)).unwrap();
            let cli = odd.join("lanting");
            std::fs::write(&cli, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(cli_at(Some(&odd), me), Cli::Unsafe, "{name:?}");
        }
        let fine = dir.path().join("opt-lanting_1.2+x@y,z:w");
        std::fs::create_dir(&fine).unwrap();
        std::fs::set_permissions(&fine, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cli = fine.join("lanting");
        std::fs::write(&cli, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(cli_at(Some(&fine), me), Cli::At(cli));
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
            launch_args(cli, &Job::Update(tag.clone()), run, user, None, true),
            [
                "--unit=lanting-update",
                "--description=Lanting update to v0.4.2, from the dashboard",
                "--service-type=exec",
                "--collect",
                "--no-block",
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
            launch_args(cli, &Job::Backup, run, user, None, false),
            [
                "--unit=lanting-update",
                "--description=Lanting backup, from the dashboard",
                "--collect",
                "--no-block",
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

        // How the gateway reaches GitHub reaches the run too.
        let env = passed_env(|name| match name {
            "HTTPS_PROXY" => Some("http://proxy.example:3128".into()),
            "no_proxy" => Some("localhost,127.0.0.1".into()),
            "HTTP_PROXY" => Some("http://a\nb".into()),
            "ALL_PROXY" => Some(String::new()),
            "LANTING_TEST_RELEASES" => Some("http://127.0.0.1:9000".into()),
            "LANTING_AGE_KEY" | "PATH" => Some("not passed".into()),
            _ => None,
        });
        let mut expected = vec![
            (
                "HTTPS_PROXY".to_string(),
                "http://proxy.example:3128".to_string(),
            ),
            ("no_proxy".to_string(), "localhost,127.0.0.1".to_string()),
        ];
        if cfg!(feature = "e2e") {
            expected.push((
                "LANTING_TEST_RELEASES".to_string(),
                "http://127.0.0.1:9000".to_string(),
            ));
        }
        assert_eq!(env, expected, "no line breaks, nothing empty, nothing else");
        // Only the path of root's file reaches the command line and the
        // unit's properties, never a value (a proxy may hold a password).
        let file = Path::new("/var/lib/lanting/update/env");
        let args = launch_args(cli, &Job::Update(tag), run, user, Some(file), true);
        let at = args
            .iter()
            .position(|a| a == "/usr/local/bin/lanting")
            .unwrap();
        assert_eq!(
            args[at - 4..at],
            [
                "-p",
                "TimeoutStopSec=60",
                "-p",
                "EnvironmentFile=/var/lib/lanting/update/env"
            ][..],
            "{args:?}"
        );
        assert!(
            !args
                .iter()
                .any(|a| a.contains("proxy.example") || a.contains("setenv")),
            "{args:?}"
        );
    }

    #[test]
    fn the_environment_a_run_is_given_is_root_s_file_alone() {
        // As systemd's EnvironmentFile= reads it back: in double quotes, with
        // what is special there escaped.
        let env = vec![
            (
                "HTTPS_PROXY".to_string(),
                r#"http://us$er:p'a"ss\w`d #x@proxy.example:3128"#.to_string(),
            ),
            ("no_proxy".to_string(), "localhost, 127.0.0.1 ".to_string()),
        ];
        assert_eq!(
            env_file_text(&env),
            "HTTPS_PROXY=\"http://us\\$er:p'a\\\"ss\\\\w\\`d #x@proxy.example:3128\"\n\
             no_proxy=\"localhost, 127.0.0.1 \"\n"
        );

        let dir = tempfile::tempdir().unwrap();
        let upgrade = on_host(dir.path(), Arc::new(server("inactive")));
        let path = std::path::absolute(dir.path())
            .unwrap()
            .join("data")
            .join(lanting_core::upgrade::STATE_DIR)
            .join("env");
        assert_eq!(upgrade.env_file(&env).unwrap(), Some(path.clone()));
        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!(meta.mode() & 0o777, 0o600);
        assert_eq!(
            std::fs::metadata(path.parent().unwrap()).unwrap().mode() & 0o777,
            0o700
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), env_file_text(&env));

        // Nothing to pass: no file, and none left from before.
        assert_eq!(upgrade.env_file(&[]).unwrap(), None);
        assert!(!path.exists());
        assert_eq!(upgrade.env_file(&[]).unwrap(), None);

        // A directory there already is made root's alone.
        std::fs::set_permissions(
            path.parent().unwrap(),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        assert!(upgrade.env_file(&env).unwrap().is_some());
        assert_eq!(
            std::fs::metadata(path.parent().unwrap()).unwrap().mode() & 0o777,
            0o700
        );
        // Nor is the file written through a link in its place, nor in a
        // directory of someone else's.
        let linked = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let other = on_host(linked.path(), Arc::new(server("inactive")));
        std::os::unix::fs::symlink(
            elsewhere.path(),
            linked
                .path()
                .join("data")
                .join(lanting_core::upgrade::STATE_DIR),
        )
        .unwrap();
        assert!(other.env_file(&env).is_err());
        assert!(
            std::fs::read_dir(elsewhere.path())
                .unwrap()
                .next()
                .is_none()
        );
        let foreign = Upgrade::new(
            Arc::new(Settings::from_config(&GatewayConfig::default())),
            Host {
                owner: uid_of(dir.path()) + 1,
                ..upgrade.host.clone()
            },
            Arc::new(server("inactive")),
        );
        assert!(foreign.env_file(&env).is_err());
    }

    #[test]
    fn what_a_run_printed_is_shown_as_plain_text() {
        assert_eq!(
            tail(b"ok \x1b[1;31mred\x1b[0m\r\nline\xe2\x80\xae\xd8\x9c two\x07\tend\n\n"),
            "ok red\nline two end"
        );
        let long = "x".repeat(3000);
        assert_eq!(tail(long.as_bytes()).len(), 2000);
        let many: String = (0..30).map(|i| format!("line {i}\n")).collect();
        assert_eq!(tail(many.as_bytes()).lines().count(), 10);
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
        Script::answering(move |program, args| on_server(program, args, Some(unit)))
    }

    /// What `program` answers on such a server, where `lanting-update` is
    /// `unit` (`None`: systemctl cannot say): `inactive` is a unit not
    /// there, another word one loaded in that state, and what holds `=` is
    /// what `systemctl show` prints.
    fn on_server(program: &str, args: &str, unit: Option<&str>) -> (i32, String, String) {
        match (program, args) {
            ("systemctl", "show -p MainPID --value lanting") => (0, "4242\n".into(), String::new()),
            ("systemctl", "--version") => (0, "systemd 255 (255.4)\n".into(), String::new()),
            (
                "systemctl",
                "show -p LoadState -p ActiveState -p Job -p StateChangeTimestampMonotonic lanting-update",
            ) => match unit {
                Some(printed) if printed.contains('=') => {
                    (0, format!("{printed}\n"), String::new())
                }
                Some("inactive") => (
                    0,
                    "LoadState=not-found\nActiveState=inactive\n".into(),
                    String::new(),
                ),
                Some(state) => (
                    0,
                    format!("LoadState=loaded\nActiveState={state}\n"),
                    String::new(),
                ),
                None => (1, String::new(), "Failed to connect to bus".into()),
            },
            ("systemd-run", _) => (0, String::new(), String::new()),
            ("journalctl", _) => (
                0,
                "Error: --from-dashboard runs as root\n".into(),
                String::new(),
            ),
            _ => (1, String::new(), format!("{program} {args}: not here")),
        }
    }

    /// The unit `lanting-update` as [`changing`] answers it.
    type Unit = Arc<Mutex<Option<&'static str>>>;

    /// Programs as on [`server`], where `lanting-update` is what `unit` holds
    /// as they are asked, and `systemd-run` answers `code` and `stderr`,
    /// having started the unit when `starts`.
    fn changing(unit: Unit, starts: bool, code: i32, stderr: &'static str) -> Script {
        Script::answering(move |program, args| {
            if program == "systemd-run" {
                if starts {
                    *unit.lock().unwrap() = Some("active");
                }
                return (code, String::new(), stderr.into());
            }
            let now = *unit.lock().unwrap();
            on_server(program, args, now)
        })
    }

    /// Let `upgrade`'s run have been started `seconds` ago.
    fn launched_ago(upgrade: &Upgrade, seconds: u64) {
        let mut kept = upgrade.launched.lock().unwrap();
        let launch = kept.as_mut().expect("a run started");
        launch.at = Instant::now()
            .checked_sub(Duration::from_secs(seconds))
            .unwrap();
    }

    /// The details of `action` events for run `run_id`.
    async fn audited_for(db: &SqlitePool, action: &str, run_id: &str) -> Vec<Value> {
        audited(db, action)
            .await
            .into_iter()
            .filter(|d| d["run_id"] == run_id)
            .collect()
    }

    fn update_to(tag: &str) -> Job {
        Job::Update(Tag::parse(tag).unwrap())
    }

    #[tokio::test]
    async fn a_run_systemd_run_gave_no_answer_for_but_started_is_audited() {
        let (app, bootstrap) = crate::auth::tests::state_with(false).await;
        let db = app.db.clone();
        let root = tempfile::tempdir().unwrap();
        let unit: Unit = Arc::new(Mutex::new(Some("inactive")));
        let script = changing(Arc::clone(&unit), true, -1, "took longer than 40s");
        let upgrade = Arc::new(on_host(root.path(), Arc::new(script)));

        let view = upgrade
            .start(update_to("v999.0.0"), bootstrap, &db, bootstrap)
            .await
            .expect("taken for started: its unit is up");
        let run_id = view["run_id"].as_str().unwrap().to_string();
        assert_eq!(view["effective"], "running");
        assert_eq!(view.get("start_unknown"), None);
        let started = audited_for(&db, "update.started", &run_id).await;
        assert_eq!(started.len(), 1, "{started:?}");
        assert_eq!(started[0]["to"], "v999.0.0");
        assert!(
            upgrade
                .audited
                .lock()
                .unwrap()
                .as_ref()
                .is_none_or(|runs| !runs.iter().any(|(run, _)| *run == run_id)),
            "its end is still to be audited"
        );

        let mut state = State::new(&run_id, Op::Update, Some(&bootstrap.to_string()), &at(5), 1);
        state.finish(Outcome::Succeeded, &at(0), None);
        write_state(&upgrade, &state);
        *unit.lock().unwrap() = Some("inactive");
        assert!(!upgrade.reconcile(&db, bootstrap).await);
        let finished = audited_for(&db, "update.finished", &run_id).await;
        assert_eq!(finished.len(), 1);
        assert_eq!(finished[0]["outcome"], "succeeded");
        assert!(
            upgrade.launched.lock().unwrap().is_none(),
            "let go of once its state is there"
        );

        // Its state gone, it is not taken for a start that failed.
        std::fs::remove_file(upgrade.host.state_path().unwrap()).unwrap();
        assert_eq!(upgrade.run().await, None);
        assert!(!upgrade.reconcile(&db, bootstrap).await);
        assert!(
            audited_for(&db, "update.start_failed", &run_id)
                .await
                .is_empty()
        );
        assert_eq!(audited_for(&db, "update.finished", &run_id).await.len(), 1);
        assert_eq!(audited_for(&db, "update.started", &run_id).await.len(), 1);
    }

    #[tokio::test]
    async fn a_run_systemd_run_gave_no_answer_for_is_looked_for() {
        let (app, bootstrap) = crate::auth::tests::state_with(false).await;
        let db = app.db.clone();
        let root = tempfile::tempdir().unwrap();
        let unit: Unit = Arc::new(Mutex::new(Some("inactive")));
        let script = Arc::new(changing(
            Arc::clone(&unit),
            false,
            -1,
            "took longer than 40s",
        ));
        let upgrade = Arc::new(on_host(root.path(), Arc::clone(&script)));

        // It did not begin.
        let view = upgrade
            .start(update_to("v999.0.0"), bootstrap, &db, bootstrap)
            .await
            .expect("not known to have failed");
        let run_id = view["run_id"].as_str().unwrap().to_string();
        assert_eq!(view["effective"], "running");
        assert!(
            view["start_unknown"]
                .as_str()
                .unwrap()
                .contains("took longer than 40s"),
            "{view}"
        );
        assert!(audited_for(&db, "update.started", &run_id).await.is_empty());
        assert!(upgrade.reconcile(&db, bootstrap).await, "looked for still");
        assert!(
            audited_for(&db, "update.start_failed", &run_id)
                .await
                .is_empty()
        );
        launched_ago(&upgrade, 60);
        assert!(!upgrade.reconcile(&db, bootstrap).await);
        assert!(!upgrade.reconcile(&db, bootstrap).await);
        let failed = audited_for(&db, "update.start_failed", &run_id).await;
        assert_eq!(failed.len(), 1, "{failed:?}");
        assert_eq!(failed[0]["from"], CURRENT);
        assert_eq!(failed[0]["to"], "v999.0.0");
        let error = failed[0]["error"].as_str().unwrap();
        assert!(error.contains("took longer than 40s"), "{error}");
        assert!(error.contains("--from-dashboard runs as root"), "{error}");
        assert!(audited_for(&db, "update.started", &run_id).await.is_empty());
        assert!(
            audited_for(&db, "update.finished", &run_id)
                .await
                .is_empty()
        );
        let run = upgrade.run().await.unwrap();
        assert_eq!(run["effective"], "failed");
        assert_eq!(run["step"], "launch");
        // What systemd said of its unit, never what anyone may log.
        let calls = script.calls.lock().unwrap().clone();
        let (_, journal) = calls
            .iter()
            .find(|(program, _)| program == "journalctl")
            .expect("the journal read");
        assert_eq!(journal[..2], ["-u", "lanting-update.service"]);
        assert!(journal[2].starts_with("--since=@"));
        assert_eq!(journal[3..5], ["-o", "cat"]);
        assert!(!journal.iter().any(|a| a.contains("identifier")));

        // Another that did begin, after systemd-run gave up.
        let view = upgrade
            .start(update_to("v999.0.0"), bootstrap, &db, bootstrap)
            .await
            .expect("not known to have failed");
        let run_id = view["run_id"].as_str().unwrap().to_string();
        assert!(view["start_unknown"].is_string());
        let mut state = State::new(&run_id, Op::Update, Some(&bootstrap.to_string()), &at(1), 1);
        state.updated_at = at(0);
        write_state(&upgrade, &state);
        assert!(upgrade.reconcile(&db, bootstrap).await, "it runs");
        assert_eq!(audited_for(&db, "update.started", &run_id).await.len(), 1);
        state.finish(Outcome::Failed, &at(0), Some("no space".into()));
        write_state(&upgrade, &state);
        assert!(!upgrade.reconcile(&db, bootstrap).await);
        assert!(!upgrade.reconcile(&db, bootstrap).await);
        assert_eq!(audited_for(&db, "update.started", &run_id).await.len(), 1);
        let finished = audited_for(&db, "update.finished", &run_id).await;
        assert_eq!(finished.len(), 1);
        assert_eq!(finished[0]["outcome"], "failed");
        assert!(
            audited_for(&db, "update.start_failed", &run_id)
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_run_systemd_run_refused_is_audited_as_not_started() {
        let (app, bootstrap) = crate::auth::tests::state_with(false).await;
        let db = app.db.clone();
        for (job, action) in [
            (update_to("v999.0.0"), "update.start_failed"),
            (Job::Backup, "backup.start_failed"),
        ] {
            let root = tempfile::tempdir().unwrap();
            let unit: Unit = Arc::new(Mutex::new(Some("inactive")));
            let script = changing(unit, false, 1, "Failed to start transient service unit: no");
            let upgrade = Arc::new(on_host(root.path(), Arc::new(script)));
            let refused = upgrade
                .start(job.clone(), bootstrap, &db, bootstrap)
                .await
                .expect_err("not started");
            assert_eq!(
                refused.into_response().status(),
                axum::http::StatusCode::SERVICE_UNAVAILABLE
            );
            // systemd may have queued it all the same: looked for a while,
            // and no other run starts meanwhile.
            assert!(audited(&db, action).await.is_empty(), "{action}");
            let run = upgrade.run().await.unwrap();
            assert_eq!(run["effective"], "running");
            assert!(run["start_unknown"].is_string(), "{run}");
            let meanwhile = upgrade
                .start(job, bootstrap, &db, bootstrap)
                .await
                .expect_err("its start not known yet");
            assert_eq!(
                meanwhile.into_response().status(),
                axum::http::StatusCode::CONFLICT
            );
            launched_ago(&upgrade, 60);
            assert!(!upgrade.reconcile(&db, bootstrap).await);
            let failed = audited(&db, action).await;
            assert_eq!(failed.len(), 1, "{action}: {failed:?}");
            assert!(
                failed[0]["error"]
                    .as_str()
                    .unwrap()
                    .contains("Failed to start transient service unit")
            );
            let run_id = failed[0]["run_id"].as_str().unwrap().to_string();
            let run = upgrade.run().await.unwrap();
            assert_eq!(run["run_id"], run_id.as_str());
            assert_eq!(run["effective"], "failed");
            assert!(!upgrade.reconcile(&db, bootstrap).await);
            assert_eq!(audited(&db, action).await.len(), 1, "once");
            assert!(audited(&db, "update.finished").await.is_empty());
            assert!(audited(&db, "backup.failed").await.is_empty());
        }
        let backup = audited(&db, "backup.start_failed").await;
        assert_eq!(backup[0].get("to"), None);
        let update = audited(&db, "update.start_failed").await;
        assert_eq!(update[0]["to"], "v999.0.0");
    }

    #[tokio::test]
    async fn a_unit_systemd_cannot_say_of_decides_nothing() {
        let (app, bootstrap) = crate::auth::tests::state_with(false).await;
        let db = app.db.clone();
        let root = tempfile::tempdir().unwrap();
        let unit: Unit = Arc::new(Mutex::new(Some("inactive")));
        let upgrade = Arc::new(on_host(
            root.path(),
            Arc::new(changing(Arc::clone(&unit), true, 0, "")),
        ));
        let view = upgrade
            .start(Job::Backup, bootstrap, &db, bootstrap)
            .await
            .expect("started");
        let run_id = view["run_id"].as_str().unwrap().to_string();
        *unit.lock().unwrap() = None;
        launched_ago(&upgrade, 60);
        assert!(
            upgrade.reconcile(&db, bootstrap).await,
            "not taken for failed"
        );
        let run = upgrade.run().await.unwrap();
        assert_eq!(run["effective"], "running");
        assert!(audited_for(&db, "backup.failed", &run_id).await.is_empty());

        // Nor a run that stopped writing its state.
        let mut state = State::new(&run_id, Op::Backup, None, &at(300), 1);
        state.updated_at = at(200);
        write_state(&upgrade, &state);
        assert!(upgrade.reconcile(&db, bootstrap).await);
        assert_eq!(upgrade.run().await.unwrap()["effective"], "running");
        *unit.lock().unwrap() = Some("inactive");
        assert!(!upgrade.reconcile(&db, bootstrap).await);
        assert_eq!(upgrade.run().await.unwrap()["effective"], "interrupted");
        assert_eq!(audited_for(&db, "backup.failed", &run_id).await.len(), 1);

        // And none starts while it cannot be told whether one runs.
        *unit.lock().unwrap() = None;
        let refused = upgrade
            .start(Job::Backup, bootstrap, &db, bootstrap)
            .await
            .expect_err("cannot tell");
        assert_eq!(
            refused.into_response().status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[test]
    fn the_run_s_unit_is_read_as_systemctl_shows_it() {
        let there = |printed: &str| read_unit(printed).map(|unit| unit.there());
        assert_eq!(
            there("LoadState=not-found\nActiveState=inactive"),
            Some(false)
        );
        assert_eq!(
            there("ActiveState=inactive\nLoadState=not-found\nJob="),
            Some(false)
        );
        assert_eq!(
            there("LoadState=loaded\nActiveState=inactive"),
            Some(true),
            "not unloaded yet"
        );
        assert_eq!(
            there("Job=812\nLoadState=not-found\nActiveState=inactive"),
            Some(true),
            "its start queued"
        );
        assert_eq!(there("LoadState=not-found\nJob=0"), Some(false));
        assert_eq!(there("LoadState=masked\nActiveState=inactive"), Some(false));
        assert_eq!(there(""), None);
        assert_eq!(there("ActiveState=active"), None, "no LoadState");

        assert!(timed_out(
            "Failed to start transient service unit: Connection timed out"
        ));
        assert!(timed_out(
            "Failed to start transient service unit: ETIMEDOUT"
        ));
        assert!(timed_out(
            "Activation of org.freedesktop.systemd1 timed out"
        ));
        assert!(!timed_out(
            "Failed to start transient service unit: Cannot set property TimeoutStopSec, or \
             unknown property."
        ));
    }

    #[tokio::test]
    async fn a_unit_there_is_not_taken_for_a_failed_start() {
        let (app, bootstrap) = crate::auth::tests::state_with(false).await;
        let db = app.db.clone();
        let root = tempfile::tempdir().unwrap();
        let unit: Unit = Arc::new(Mutex::new(Some("inactive")));
        let upgrade = Arc::new(on_host(
            root.path(),
            Arc::new(changing(Arc::clone(&unit), false, 0, "")),
        ));
        let view = upgrade
            .start(Job::Backup, bootstrap, &db, bootstrap)
            .await
            .expect("started");
        let run_id = view["run_id"].as_str().unwrap().to_string();
        // What the run is given stays until it has read it.
        let env = upgrade.host.env_path().unwrap();
        std::fs::create_dir_all(env.parent().unwrap()).unwrap();
        std::fs::write(&env, "HTTPS_PROXY=\"http://proxy.example:3128\"\n").unwrap();
        for there in [
            "LoadState=loaded\nActiveState=inactive\nJob=812",
            "LoadState=loaded\nActiveState=inactive",
            "LoadState=not-found\nActiveState=inactive\nJob=812",
            "activating",
        ] {
            let up = there == "activating";
            *unit.lock().unwrap() = Some(there);
            launched_ago(&upgrade, 60);
            assert!(upgrade.reconcile(&db, bootstrap).await, "{there}");
            assert_eq!(
                upgrade.run().await.unwrap()["effective"],
                "running",
                "{there}"
            );
            let refused = upgrade
                .start(Job::Backup, bootstrap, &db, bootstrap)
                .await
                .expect_err("one at a time");
            assert_eq!(
                refused.into_response().status(),
                axum::http::StatusCode::CONFLICT,
                "{there}"
            );
            // Read by systemd only as it starts the run's process.
            assert_eq!(env.exists(), !up, "{there}");
        }
        assert!(audited_for(&db, "backup.failed", &run_id).await.is_empty());

        // Gone, with no state of it: it ended before it wrote one.
        std::fs::write(&env, "HTTPS_PROXY=\"http://proxy.example:3128\"\n").unwrap();
        *unit.lock().unwrap() = Some("inactive");
        assert!(!upgrade.reconcile(&db, bootstrap).await);
        assert_eq!(audited_for(&db, "backup.started", &run_id).await.len(), 1);
        assert_eq!(audited_for(&db, "backup.failed", &run_id).await.len(), 1);
        assert!(!env.exists(), "removed once nothing is to read it");
    }

    #[tokio::test]
    async fn a_start_systemd_run_timed_out_on_is_not_known() {
        let (app, bootstrap) = crate::auth::tests::state_with(false).await;
        let db = app.db.clone();
        let root = tempfile::tempdir().unwrap();
        let unit: Unit = Arc::new(Mutex::new(Some("inactive")));
        let script = changing(
            Arc::clone(&unit),
            false,
            1,
            "Failed to start transient service unit: Connection timed out",
        );
        let upgrade = Arc::new(on_host(root.path(), Arc::new(script)));
        let view = upgrade
            .start(update_to("v999.0.0"), bootstrap, &db, bootstrap)
            .await
            .expect("not taken for refused");
        let run_id = view["run_id"].as_str().unwrap().to_string();
        assert_eq!(view["effective"], "running");
        assert!(
            view["start_unknown"]
                .as_str()
                .unwrap()
                .contains("Connection timed out"),
            "{view}"
        );
        assert!(
            audited_for(&db, "update.start_failed", &run_id)
                .await
                .is_empty()
        );
        assert!(audited_for(&db, "update.started", &run_id).await.is_empty());
        assert!(upgrade.reconcile(&db, bootstrap).await, "looked for still");

        // systemd had queued it.
        *unit.lock().unwrap() = Some("LoadState=loaded\nActiveState=inactive\nJob=97");
        assert!(upgrade.reconcile(&db, bootstrap).await);
        assert_eq!(audited_for(&db, "update.started", &run_id).await.len(), 1);
        assert_eq!(upgrade.run().await.unwrap().get("start_unknown"), None);
        assert!(
            audited_for(&db, "update.start_failed", &run_id)
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_run_taken_for_not_started_that_began_is_audited_whole() {
        let (app, bootstrap) = crate::auth::tests::state_with(false).await;
        let db = app.db.clone();
        let refusing = |root: &Path| {
            let unit: Unit = Arc::new(Mutex::new(Some("inactive")));
            let script = changing(
                Arc::clone(&unit),
                false,
                1,
                "Failed to start transient service unit: Transport endpoint is not connected",
            );
            (Arc::new(on_host(root, Arc::new(script))), unit)
        };
        let begun = |run_id: &str| {
            let mut state = State::new(run_id, Op::Update, Some(&bootstrap.to_string()), &at(5), 1);
            state.from = Some(CURRENT.into());
            state.to = Some("v999.0.0".into());
            state.updated_at = at(0);
            state
        };

        // Seen by the gateway that started it.
        let root = tempfile::tempdir().unwrap();
        let (upgrade, unit) = refusing(root.path());
        let refused = upgrade
            .start(update_to("v999.0.0"), bootstrap, &db, bootstrap)
            .await
            .expect_err("taken for not started");
        assert_eq!(
            refused.into_response().status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
        let run_id = upgrade.run().await.unwrap()["run_id"]
            .as_str()
            .unwrap()
            .to_string();
        launched_ago(&upgrade, 60);
        assert!(!upgrade.reconcile(&db, bootstrap).await);
        assert_eq!(
            audited_for(&db, "update.start_failed", &run_id).await.len(),
            1
        );
        let mut state = begun(&run_id);
        write_state(&upgrade, &state);
        *unit.lock().unwrap() = Some("active");
        assert!(upgrade.reconcile(&db, bootstrap).await, "it runs");
        assert!(upgrade.reconcile(&db, bootstrap).await);
        let started = audited_for(&db, "update.started", &run_id).await;
        assert_eq!(started.len(), 1, "{started:?}");
        assert_eq!(started[0]["corrects"], "update.start_failed");
        assert_eq!(started[0]["to"], "v999.0.0");
        assert!(
            upgrade.launched.lock().unwrap().is_none(),
            "followed by its state"
        );
        assert_eq!(upgrade.run().await.unwrap()["effective"], "running");
        state.finish(Outcome::Succeeded, &at(0), None);
        write_state(&upgrade, &state);
        *unit.lock().unwrap() = Some("inactive");
        assert!(!upgrade.reconcile(&db, bootstrap).await);
        assert!(!upgrade.reconcile(&db, bootstrap).await);
        let restarted = on_host(root.path(), Arc::new(server("inactive")));
        assert!(!restarted.reconcile(&db, bootstrap).await);
        assert_eq!(audited_for(&db, "update.started", &run_id).await.len(), 1);
        let finished = audited_for(&db, "update.finished", &run_id).await;
        assert_eq!(finished.len(), 1, "{finished:?}");
        assert_eq!(finished[0]["outcome"], "succeeded");
        assert_eq!(
            audited_for(&db, "update.start_failed", &run_id).await.len(),
            1
        );

        // Seen only by the gateway the update started again: whether the
        // one before took it for not started, or did not know yet.
        for (noted, corrects) in [
            (Noted::StartFailed, json!("update.start_failed")),
            (Noted::Pending, Value::Null),
        ] {
            let root = tempfile::tempdir().unwrap();
            let before = on_host(root.path(), Arc::new(server("inactive")));
            let run_id = Uuid::now_v7().to_string();
            assert!(before.note_audited(&run_id, noted));
            let mut state = begun(&run_id);
            state.finish(Outcome::Succeeded, &at(0), None);
            write_state(&before, &state);
            drop(before);
            let restarted = on_host(root.path(), Arc::new(server("inactive")));
            assert!(!restarted.reconcile(&db, bootstrap).await);
            assert!(!restarted.reconcile(&db, bootstrap).await);
            let again = on_host(root.path(), Arc::new(server("inactive")));
            assert!(!again.reconcile(&db, bootstrap).await);
            let started = audited_for(&db, "update.started", &run_id).await;
            assert_eq!(started.len(), 1, "{noted:?}: {started:?}");
            assert_eq!(started[0]["corrects"], corrects, "{noted:?}");
            let finished = audited_for(&db, "update.finished", &run_id).await;
            assert_eq!(finished.len(), 1, "{noted:?}: {finished:?}");
            assert_eq!(finished[0]["outcome"], "succeeded");
        }
    }

    /// The `action` events of run `run_id`, once there are some, looked for
    /// a few seconds.
    async fn audited_soon(db: &SqlitePool, action: &str, run_id: &str) -> Vec<Value> {
        for _ in 0..250 {
            let found = audited_for(db, action, run_id).await;
            if !found.is_empty() {
                return found;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Vec::new()
    }

    #[tokio::test]
    async fn a_run_systemd_run_failed_on_is_watched_until_known() {
        let (app, bootstrap) = crate::auth::tests::state_with(false).await;
        let db = app.db.clone();
        let failing = |root: &Path, starts: bool| {
            let unit: Unit = Arc::new(Mutex::new(Some("inactive")));
            let script = changing(
                Arc::clone(&unit),
                starts,
                1,
                "Failed to start transient service unit: Transport endpoint is not connected",
            );
            let mut upgrade = on_host(root, Arc::new(script));
            upgrade.watch_every = Duration::from_millis(20);
            (Arc::new(upgrade), unit)
        };

        // Its unit there as systemd-run failed: started.
        let root = tempfile::tempdir().unwrap();
        let (upgrade, _) = failing(root.path(), true);
        let view = upgrade
            .start(Job::Backup, bootstrap, &db, bootstrap)
            .await
            .expect("its unit is there");
        let run_id = view["run_id"].as_str().unwrap().to_string();
        assert_eq!(view.get("start_unknown"), None);
        assert_eq!(audited_for(&db, "backup.started", &run_id).await.len(), 1);

        // Not there yet: answered 503, and its unit, queued after all, is
        // seen by the watcher alone, as is its end.
        let root = tempfile::tempdir().unwrap();
        let (upgrade, unit) = failing(root.path(), false);
        let refused = upgrade
            .start(update_to("v999.0.0"), bootstrap, &db, bootstrap)
            .await
            .expect_err("systemd-run failed");
        assert_eq!(
            refused.into_response().status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
        let run_id = upgrade.run().await.unwrap()["run_id"]
            .as_str()
            .unwrap()
            .to_string();
        *unit.lock().unwrap() = Some("LoadState=not-found\nActiveState=inactive\nJob=41");
        let started = audited_soon(&db, "update.started", &run_id).await;
        assert_eq!(started.len(), 1, "{started:?}");
        assert_eq!(started[0].get("corrects"), None);
        let mut state = State::new(&run_id, Op::Update, Some(&bootstrap.to_string()), &at(5), 1);
        state.finish(Outcome::Succeeded, &at(0), None);
        write_state(&upgrade, &state);
        *unit.lock().unwrap() = Some("inactive");
        let finished = audited_soon(&db, "update.finished", &run_id).await;
        assert_eq!(finished.len(), 1, "{finished:?}");
        assert_eq!(finished[0]["outcome"], "succeeded");
        assert!(
            audited_for(&db, "update.start_failed", &run_id)
                .await
                .is_empty()
        );
        assert_eq!(audited_for(&db, "update.started", &run_id).await.len(), 1);

        // Never there: its start taken for failed by the watcher, once it
        // has been looked for long enough, and what it was given removed.
        let root = tempfile::tempdir().unwrap();
        let (upgrade, _) = failing(root.path(), false);
        upgrade
            .start(Job::Backup, bootstrap, &db, bootstrap)
            .await
            .expect_err("systemd-run failed");
        let run_id = upgrade.run().await.unwrap()["run_id"]
            .as_str()
            .unwrap()
            .to_string();
        let env = upgrade.host.env_path().unwrap();
        std::fs::create_dir_all(env.parent().unwrap()).unwrap();
        std::fs::write(&env, "HTTPS_PROXY=\"http://proxy.example:3128\"\n").unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(env.exists(), "kept while systemd may still start it");
        launched_ago(&upgrade, 60);
        let failed = audited_soon(&db, "backup.start_failed", &run_id).await;
        assert_eq!(failed.len(), 1, "{failed:?}");
        assert!(
            failed[0]["error"]
                .as_str()
                .unwrap()
                .contains("Transport endpoint is not connected")
        );
        for _ in 0..250 {
            if !env.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!env.exists());
        assert!(audited_for(&db, "backup.started", &run_id).await.is_empty());
    }

    #[tokio::test]
    async fn what_a_run_is_given_stays_while_a_queued_run_may_read_it() {
        let (app, bootstrap) = crate::auth::tests::state_with(false).await;
        let db = app.db.clone();
        let root = tempfile::tempdir().unwrap();
        let unit: Unit = Arc::new(Mutex::new(Some("inactive")));
        let upgrade = on_host(
            root.path(),
            Arc::new(changing(Arc::clone(&unit), false, 0, "")),
        );
        let env = upgrade.host.env_path().unwrap();
        std::fs::create_dir_all(env.parent().unwrap()).unwrap();
        let given = "HTTPS_PROXY=\"http://proxy.example:3128\"\n";

        // A gateway started again, its run queued and not forked.
        std::fs::write(&env, given).unwrap();
        for kept in [
            Some("LoadState=loaded\nActiveState=inactive\nJob=7"),
            Some("LoadState=not-found\nActiveState=inactive\nJob=7"),
            None,
        ] {
            *unit.lock().unwrap() = kept;
            assert!(!upgrade.reconcile(&db, bootstrap).await);
            assert!(env.exists(), "{kept:?}");
        }
        for gone in ["activating", "inactive"] {
            std::fs::write(&env, given).unwrap();
            *unit.lock().unwrap() = Some(gone);
            assert!(!upgrade.reconcile(&db, bootstrap).await);
            assert!(!env.exists(), "{gone}");
        }

        // systemd-run finding a run there: what that one may read is kept.
        for (there, kept) in [
            ("LoadState=loaded\nActiveState=inactive\nJob=9", true),
            ("active", false),
        ] {
            let root = tempfile::tempdir().unwrap();
            let unit: Unit = Arc::new(Mutex::new(Some("inactive")));
            let host = on_host(root.path(), Arc::new(server("inactive")));
            let env = host.host.env_path().unwrap();
            let seen = Arc::clone(&unit);
            let written = env.clone();
            let script = Script::answering(move |program, args| {
                if program == "systemd-run" {
                    std::fs::create_dir_all(written.parent().unwrap()).unwrap();
                    std::fs::write(&written, "HTTPS_PROXY=\"http://proxy.example:3128\"\n")
                        .unwrap();
                    *seen.lock().unwrap() = Some(there);
                    return (
                        1,
                        String::new(),
                        "Failed to start transient service unit: Unit lanting-update.service \
                         was already loaded or has a fragment file."
                            .into(),
                    );
                }
                let now = *seen.lock().unwrap();
                on_server(program, args, now)
            });
            let upgrade = Arc::new(on_host(root.path(), Arc::new(script)));
            let refused = upgrade
                .start(Job::Backup, bootstrap, &db, bootstrap)
                .await
                .expect_err("one at a time");
            assert_eq!(
                refused.into_response().status(),
                axum::http::StatusCode::CONFLICT
            );
            assert_eq!(env.exists(), kept, "{there}");
        }
    }

    #[test]
    fn a_unit_left_loaded_once_ended_is_taken_for_gone() {
        let there = |printed: &str| read_unit(printed).unwrap().there();
        for (printed, is) in [
            (
                "LoadState=loaded\nActiveState=inactive\nStateChangeTimestampMonotonic=1",
                false,
            ),
            (
                "LoadState=loaded\nActiveState=failed\nStateChangeTimestampMonotonic=1",
                false,
            ),
            (
                "LoadState=loaded\nActiveState=inactive\nStateChangeTimestampMonotonic=1\nJob=3",
                true,
            ),
            (
                "LoadState=loaded\nActiveState=active\nStateChangeTimestampMonotonic=1",
                true,
            ),
            // Ended a moment ago, or when is not said.
            (
                "LoadState=loaded\nActiveState=failed\n\
                 StateChangeTimestampMonotonic=18446744073709551615",
                true,
            ),
            (
                "LoadState=loaded\nActiveState=inactive\nStateChangeTimestampMonotonic=0",
                true,
            ),
            ("LoadState=loaded\nActiveState=inactive", true),
        ] {
            assert_eq!(there(printed), is, "{printed}");
        }
    }

    #[test]
    fn the_runs_audited_keep_the_latest_and_only_uuids() {
        let root = tempfile::tempdir().unwrap();
        let upgrade = on_host(root.path(), Arc::new(server("inactive")));
        let latest = Uuid::now_v7().to_string();
        assert!(upgrade.note_audited(&latest, Noted::Ended));
        write_state(&upgrade, &State::new(&latest, Op::Backup, None, &at(5), 1));
        for _ in 0..AUDITED_KEPT + 10 {
            assert!(upgrade.note_audited(&Uuid::now_v7().to_string(), Noted::Ended));
        }
        let path = upgrade.host.audited_path().unwrap();
        let runs = read_audited(&path);
        assert_eq!(runs.len(), AUDITED_KEPT);
        assert!(runs.iter().any(|(run, _)| *run == latest), "{runs:?}");
        assert!(!upgrade.note_audited(&latest, Noted::Ended), "noted once");

        assert!(!upgrade.note_audited("x\ny", Noted::Ended));
        assert!(!upgrade.note_audited("not a run", Noted::Pending));
        assert!(
            !std::fs::read_to_string(&path)
                .unwrap()
                .contains("not a run")
        );
    }

    #[tokio::test]
    async fn a_check_of_the_components_that_stops_half_way_is_not_pending() {
        let root = tempfile::tempdir().unwrap();
        let script = Arc::new(Script::answering(|program, _| {
            if program == "lanting" {
                panic!("the check stops half way");
            }
            (1, String::new(), String::new())
        }));
        let upgrade = Arc::new(on_host(root.path(), script));
        upgrade.checks.note(Ok(crate::update_check::Latest {
            tag: "v0.4.2".into(),
            notes: String::new(),
            url: None,
            published_at: None,
        }));
        upgrade.check(&reqwest::Client::new(), None).await;
        for _ in 0..200 {
            if !upgrade.components().pending {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let components = upgrade.components();
        assert!(!components.pending);
        assert!(
            components
                .error
                .as_deref()
                .is_some_and(|e| e.contains("stopped before it ended")),
            "{components:?}"
        );
    }

    #[tokio::test]
    async fn components_are_checked_apart_from_the_release_and_meanwhile() {
        let root = tempfile::tempdir().unwrap();
        let printed = r#"{"format": 1, "components": [{"component": "gateway", "installed": "0.4.1", "latest": "v0.4.2", "status": "newer", "result": "newer release out", "failed": false}]}"#;
        let script = Arc::new(Script::answering(move |program, args| {
            match (program, args) {
                ("lanting", "update --check --json") => (0, format!("{printed}\n"), String::new()),
                _ => (1, String::new(), String::new()),
            }
        }));
        let upgrade = Arc::new(on_host(root.path(), Arc::clone(&script)));
        let checked = || {
            script
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(program, _)| program.ends_with("/lanting"))
                .count()
        };
        // The daily look, a moment ago.
        upgrade.checks.note(Ok(crate::update_check::Latest {
            tag: "v0.4.2".into(),
            notes: String::new(),
            url: None,
            published_at: None,
        }));
        let http = reqwest::Client::new();
        assert!(
            upgrade.check(&http, None).await,
            "the release as the daily look found it"
        );
        assert!(upgrade.components().pending, "the components all the same");
        for _ in 0..200 {
            if !upgrade.components().pending {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let components = upgrade.components();
        assert!(!components.pending);
        assert_eq!(components.rows.len(), 1);
        assert_eq!(components.rows[0].component, "gateway");
        assert!(components.at.is_some());
        assert_eq!(checked(), 1);
        assert!(upgrade.check(&http, None).await);
        assert!(!upgrade.components().pending, "checked a moment ago");
        assert_eq!(checked(), 1);

        // Not while the dashboard may not start a run.
        let off = Arc::new(on_host(root.path(), Arc::clone(&script)));
        off.settings
            .reload(&GatewayConfig::from_toml("update_from_dashboard = false").unwrap());
        off.checks.note(Ok(crate::update_check::Latest {
            tag: "v0.4.2".into(),
            notes: String::new(),
            url: None,
            published_at: None,
        }));
        assert!(off.check(&http, None).await);
        let components = off.components();
        assert!(!components.pending);
        assert!(components.rows.is_empty());
        assert_eq!(components.error.as_deref(), Some(COMPONENTS_OFF));
        tokio::task::yield_now().await;
        assert_eq!(checked(), 1, "lanting not run");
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
        const R1: &str = "0193d2a4-0000-7000-8000-0000000000b1";
        const R2: &str = "0193d2a4-0000-7000-8000-0000000000b2";
        let (app, bootstrap) = crate::auth::tests::state_with(false).await;
        let db = app.db.clone();
        let root = tempfile::tempdir().unwrap();
        let upgrade = on_host(root.path(), Arc::new(server("inactive")));
        assert!(!upgrade.reconcile(&db, bootstrap).await, "no run yet");

        let mut state = State::new(R1, Op::Update, Some(&bootstrap.to_string()), &at(90), 1);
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
        assert_eq!(finished[0]["run_id"], R1);
        assert_eq!(finished[0]["outcome"], "succeeded");
        assert_eq!(finished[0]["to"], "v0.4.2");
        assert_eq!(finished[0]["gateway_updated"], true);
        assert_eq!(finished[0]["running"], CURRENT);
        let made = audited(&db, "backup.made").await;
        assert_eq!(made.len(), 1);
        assert_eq!(made[0]["trigger"], "update");
        assert_eq!(made[0]["bytes"], 2048);

        // A run killed half way is audited as interrupted, once.
        let mut killed = State::new(R2, Op::Backup, None, &at(300), 1);
        killed.updated_at = at(200);
        write_state(&upgrade, &killed);
        assert!(!upgrade.reconcile(&db, bootstrap).await);
        assert!(!upgrade.reconcile(&db, bootstrap).await);
        let failed = audited(&db, "backup.failed").await;
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0]["outcome"], "interrupted");
        let audited_file = std::fs::read_to_string(upgrade.host.audited_path().unwrap()).unwrap();
        assert_eq!(audited_file, format!("{R1}\n{R2}\n"));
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
                    "curl -fsSL https://raw.githubusercontent.com/amplimit/lanting/v0.0.1/install.sh \
                     | sudo LANTING_VERSION=v0.0.1 LANTING_SKIP_SETUP=1 LANTING_PREFIX={prefix} bash"
                ),
                format!(
                    "if [ \"$({} --version)\" = 'lanting 0.0.1' ]; then {}; else echo 'not \
                     restored: that lanting is not 0.0.1' >&2; fi",
                    cli.display(),
                    restore(&noted)
                ),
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
                "curl -fsSL https://raw.githubusercontent.com/amplimit/lanting/v0.4.1/install.sh | \
                 sudo LANTING_VERSION=v0.4.1 LANTING_SKIP_SETUP=1 bash"
            ),
            "the installer of that release's tag"
        );
        // Restored only by the release put back.
        assert_eq!(
            restore_commands(archive, Some("0.4.1"), Kind::BeforeUpdate, &with),
            [
                "sudo systemctl stop lanting",
                "curl -fsSL https://raw.githubusercontent.com/amplimit/lanting/v0.4.1/install.sh | \
                 sudo LANTING_VERSION=v0.4.1 LANTING_SKIP_SETUP=1 bash",
                "if [ \"$(/usr/local/bin/lanting --version)\" = 'lanting 0.4.1' ]; then sudo env \
                 HOME=/root /usr/local/bin/lanting restore --force \
                 /root/lanting-backup-20261219-101500.tar.gz; else echo 'not restored: that \
                 lanting is not 0.4.1' >&2; fi",
                "sudo systemctl start lanting",
            ]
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
