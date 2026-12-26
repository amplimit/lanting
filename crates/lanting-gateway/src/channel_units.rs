//! The adapters of the chat apps the gateway keeps (issue #519), run by the
//! gateway as instances of a systemd template unit:
//! `lanting-channel-<kind>@<account>.service`, one process per account,
//! each as a user of its own (`DynamicUser=yes`). The template and the
//! adapter's binary are installed by root on the command line
//! (`lanting channel install <kind>`); the gateway only starts, restarts and
//! stops instances of it, and only those it started.
//!
//! What an instance is given is written by the gateway, as root, to
//! `/run/lanting/channels/<kind>/<account>.env` (0600, in a directory only
//! root reads), which systemd reads as root before it starts the adapter as
//! its own user: the gateway's addresses, the chat app's channel and account,
//! and its adapter token. An instance whose file is there is one the gateway
//! started; it never stops, restarts or starts one whose file is not, nor any
//! unit of config.toml's accounts.
//!
//! Each time it writes an instance's file anew (the first time, after a
//! pause, after a reboot) it first gives the chat app a new adapter token,
//! so no token shown or used before lets anything in once the gateway runs
//! the adapter. One made so whose file cannot be written yet is kept, and
//! given at the next try, which waits longer after each that fails. An
//! instance it stops because it cannot run its kind any more (its binary
//! gone, or no longer root's alone) has its token made anew too: what ran as
//! it could have kept the one it had.
//!
//! The adapters connect over the Unix socket `/run/lanting/channel.sock`,
//! which the gateway listens on beside its TCP port. Where the gateway runs
//! a chat app's adapter, only a process of that instance gets in, managed or
//! not, on every route of the channel protocol: the peer's credentials
//! (`SO_PEERCRED`, and `SO_PEERPIDFD` where the kernel has it) say which
//! process it is, its cgroup must be that unit's, as systemd says, its user
//! the one that connected, and the kind's binary still root's alone. Over
//! TCP it is refused: a forwarder on this host can make the network look
//! like loopback there. While the kind's binary is gone or not root's alone,
//! nothing gets in for its chat apps. What systemd said of the unit is kept
//! from the last look, and asked again only when it does not take the peer
//! in; when systemd does not answer, the connection is turned away as for
//! now (503), not refused.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde::Serialize;
use tracing::{info, warn};

use crate::AppState;
use crate::channel_router::AccountKey;
use crate::upgrade::Launcher;

pub use lanting_core::channel_units::{ENV_DIR, RUNTIME_DIR, template_name, unit_name};

/// Below [`RUNTIME_DIR`]: the socket the adapters connect to.
const SOCKET_NAME: &str = "channel.sock";
/// The gateway's own unit, as install.sh sets it up.
const GATEWAY_UNIT: &str = "lanting.service";
/// How long one `systemctl` call may take: a stop waits for the adapter to
/// exit (the template gives it 10 seconds).
const SYSTEMCTL_WITHIN: Duration = Duration::from_secs(30);
/// How long systemd is waited for as a connection to the socket is checked.
const PEER_WITHIN: Duration = Duration::from_secs(5);
/// How long systemd is waited for as the API shows how the instances are:
/// what it has not said by then is told as it was last seen.
const LOOK_WITHIN: Duration = Duration::from_secs(5);
/// How long what systemd said of the kinds is kept for the API before it is
/// asked again: a kind installed since shows within this.
const KINDS_KEPT: Duration = Duration::from_secs(30);
/// How often it is logged that systemd did not answer as connections were
/// checked.
const UNANSWERED_SAID_EVERY: Duration = Duration::from_secs(60);
/// How long the gateway waits to write an instance's file again once it
/// could not; doubled each time it cannot, up to [`RETRY_MOST`].
const RETRY_FIRST: Duration = Duration::from_secs(5);
const RETRY_MOST: Duration = Duration::from_secs(300);
/// How often the instances are looked at though nothing changed: a kind
/// installed since is started within this.
pub const RECONCILE_EVERY: Duration = Duration::from_secs(60);
/// The longest unit name systemd takes.
pub const UNIT_NAME_MAX: usize = 255;

/// What shows the last lines of `unit`'s log, quoted for a shell: as root,
/// who reads the system journal.
#[must_use]
pub fn logs_command(unit: &str) -> String {
    format!("sudo journalctl -u '{unit}' -n 50")
}

/// What `sudo` installs `kind`'s adapter with.
fn install_command(kind: &str) -> String {
    format!("sudo lanting channel install {kind}")
}

/// Why the gateway does not run an adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// The gateway does not run as root.
    NotRoot,
    /// The gateway is not the main process of the unit `lanting`.
    NotSystemdUnit,
    /// No template unit `lanting-channel-<kind>@.service`.
    NotInstalled,
    /// The template's binary is not there.
    NoBinary,
    /// The template's binary, or its directory, is not root's alone.
    BinaryUnsafe,
    /// An instance runs that the gateway did not start.
    Foreign,
}

/// Why the gateway does not run a chat app's adapter, and what to do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CannotRun {
    pub reason: Reason,
    pub says: String,
    /// The command that lets the gateway run it, when there is one.
    pub run: Option<String>,
}

impl CannotRun {
    fn of_host(reason: Reason) -> Self {
        let what = match reason {
            Reason::NotRoot => "the gateway does not run as root",
            _ => "the gateway does not run as the systemd unit lanting",
        };
        Self {
            reason,
            says: format!(
                "{what}, so it starts no adapter: run the adapter yourself in managed mode, with \
                 the adapter token (POST /settings/chat-apps/<kind>/<id>/token?show_token=true), \
                 as Managed adapters in channels.md says"
            ),
            run: None,
        }
    }

    fn not_installed(kind: &str) -> Self {
        Self {
            reason: Reason::NotInstalled,
            says: format!(
                "the {kind} adapter is not installed on this server (there is no unit {})",
                template_name(kind)
            ),
            run: Some(install_command(kind)),
        }
    }
}

/// How systemd says a unit is, as `systemctl show` prints it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Shown {
    pub id: String,
    pub load: String,
    pub active: String,
    pub sub: String,
    pub restarts: Option<u32>,
    /// The binary of its first `ExecStart=`.
    pub exec: Option<PathBuf>,
    /// The cgroup it runs in; empty when it does not run.
    pub cgroup: String,
}

impl Shown {
    /// Its process may run: started, starting, waiting to be restarted or
    /// stopping.
    fn up(&self) -> bool {
        matches!(
            self.active.as_str(),
            "active" | "activating" | "deactivating" | "reloading" | "refreshing"
        )
    }

    fn loaded(&self) -> bool {
        self.load == "loaded"
    }
}

/// The properties [`parse_shown`] reads.
const SHOWN: &[&str] = &[
    "Id",
    "LoadState",
    "ActiveState",
    "SubState",
    "NRestarts",
    "ExecStart",
    "ControlGroup",
];

/// The units in what `systemctl show` printed for several, one block each,
/// blocks apart by an empty line, by `Id`.
#[must_use]
pub fn parse_shown(printed: &str) -> HashMap<String, Shown> {
    let mut units = HashMap::new();
    for block in printed.split("\n\n") {
        let mut shown = Shown::default();
        for line in block.lines() {
            let Some((name, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim();
            match name.trim() {
                "Id" => shown.id = value.to_string(),
                "LoadState" => shown.load = value.to_string(),
                "ActiveState" => shown.active = value.to_string(),
                "SubState" => shown.sub = value.to_string(),
                "NRestarts" => shown.restarts = value.parse().ok(),
                "ControlGroup" => shown.cgroup = value.to_string(),
                "ExecStart" => {
                    shown.exec = value
                        .split("{ path=")
                        .nth(1)
                        .and_then(|rest| rest.split([' ', ';']).next())
                        .map(PathBuf::from)
                        .filter(|path| path.is_absolute());
                }
                _ => {}
            }
        }
        if !shown.id.is_empty() {
            units.insert(shown.id.clone(), shown);
        }
    }
    units
}

/// Whether the binary at `path` may be run as an adapter: a file, not a
/// link, executable, and it and its directory `owner`'s (root's), writable
/// by no one else. Why not, when not.
fn binary_check(path: &Path, owner: u32) -> Result<(), CannotRun> {
    let unsafe_binary = || CannotRun {
        reason: Reason::BinaryUnsafe,
        says: format!(
            "{} or its directory is not root's alone to change, so the gateway does not run it",
            path.display()
        ),
        run: None,
    };
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return Err(CannotRun {
            reason: Reason::NoBinary,
            says: format!("the adapter's binary {} is not there", path.display()),
            run: None,
        });
    };
    let safe = |m: &std::fs::Metadata| m.uid() == owner && m.mode() & 0o022 == 0;
    let dir_safe = path
        .parent()
        .and_then(|dir| std::fs::metadata(dir).ok())
        .is_some_and(|m| safe(&m));
    if meta.file_type().is_symlink() || !meta.is_file() || meta.mode() & 0o111 == 0 {
        return Err(unsafe_binary());
    }
    if !safe(&meta) || !dir_safe {
        return Err(unsafe_binary());
    }
    Ok(())
}

/// What the gateway reads of a process in `/proc`: on another host, in
/// tests, what they say.
pub trait Procs: Send + Sync + std::fmt::Debug {
    /// `/proc/<pid>/cgroup`.
    fn cgroup(&self, pid: i32) -> Option<String>;
    /// The effective user of `pid`, from `/proc/<pid>/status`.
    fn euid(&self, pid: i32) -> Option<u32>;
    /// Whether the process `pidfd` refers to has not been reaped: so its pid
    /// is still its own.
    fn alive(&self, pidfd: &OwnedFd) -> bool {
        pidfd_alive(pidfd)
    }
}

/// `pidfd_send_signal(pidfd, 0)`: the process is there (a zombie too, whose
/// pid no other process can have).
#[must_use]
pub fn pidfd_alive(pidfd: &OwnedFd) -> bool {
    // SAFETY: `pidfd` is an open file descriptor; signal 0 sends nothing,
    // and a null siginfo is allowed.
    let sent = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd.as_raw_fd(),
            0,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        )
    };
    sent == 0
}

/// `SO_PEERPIDFD` (Linux 6.5): a pidfd of the process that connected.
const SO_PEERPIDFD: libc::c_int = 77;

/// A pidfd of the process at the other end of `socket`, where the kernel
/// gives one.
fn peer_pidfd(socket: std::os::fd::RawFd) -> Option<OwnedFd> {
    let mut pidfd: libc::c_int = -1;
    let mut len = libc::socklen_t::try_from(std::mem::size_of::<libc::c_int>()).ok()?;
    // SAFETY: `socket` is an open socket; `pidfd` and `len` are valid for
    // writes of the sizes said.
    let got = unsafe {
        libc::getsockopt(
            socket,
            libc::SOL_SOCKET,
            SO_PEERPIDFD,
            (&raw mut pidfd).cast(),
            &raw mut len,
        )
    };
    // SAFETY: the kernel opened `pidfd` for this process, which owns it.
    (got == 0 && pidfd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(pidfd) })
}

/// This host's `/proc`.
#[derive(Debug)]
pub struct ProcFs;

impl Procs for ProcFs {
    fn cgroup(&self, pid: i32) -> Option<String> {
        std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()
    }

    fn euid(&self, pid: i32) -> Option<u32> {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        status
            .lines()
            .find_map(|line| line.strip_prefix("Uid:"))?
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok()
    }
}

/// The cgroup systemd keeps a process in, in what `/proc/<pid>/cgroup`
/// says: the unified hierarchy's (`0::`), or else the `name=systemd` one.
#[must_use]
pub fn cgroup_path(text: &str) -> Option<&str> {
    let unified = text.lines().find_map(|line| line.strip_prefix("0::"));
    let named = || {
        text.lines().find_map(|line| {
            let mut parts = line.splitn(3, ':');
            let (_, controllers, path) = (parts.next()?, parts.next()?, parts.next()?);
            (controllers == "name=systemd").then_some(path)
        })
    };
    unified
        .or_else(named)
        .map(str::trim)
        .filter(|path| path.starts_with('/'))
}

/// Who is at the other end of a connection to the gateway's socket, as the
/// kernel said when it connected (`SO_PEERCRED`), with a pidfd of that very
/// process (`SO_PEERPIDFD`) where the kernel gives one.
#[derive(Debug, Clone)]
pub struct Peer {
    pub pid: Option<i32>,
    pub uid: u32,
    pub pidfd: Option<Arc<OwnedFd>>,
}

impl Peer {
    /// Of `stream`; nobody known when the kernel does not say.
    #[must_use]
    pub fn of(stream: &tokio::net::UnixStream) -> Self {
        let pidfd = peer_pidfd(stream.as_raw_fd()).map(Arc::new);
        match stream.peer_cred() {
            Ok(cred) => Self {
                pid: cred.pid(),
                uid: cred.uid(),
                pidfd,
            },
            Err(_) => Self {
                pid: None,
                uid: u32::MAX,
                pidfd: None,
            },
        }
    }
}

impl
    axum::extract::connect_info::Connected<
        axum::serve::IncomingStream<'_, tokio::net::UnixListener>,
    > for Peer
{
    fn connect_info(stream: axum::serve::IncomingStream<'_, tokio::net::UnixListener>) -> Self {
        Self::of(stream.io())
    }
}

/// Whether `peer` is a process of `unit`, which runs in `cgroup` as systemd
/// says: its cgroup is that, or one below it, and its user is still the one
/// that connected; and, with a pidfd of it, that process is still there
/// once its `/proc` was read, so what was read is its own and not that of
/// another process given its pid since. Why not, when not.
pub fn check_peer(unit: &str, cgroup: &str, peer: &Peer, procs: &dyn Procs) -> Result<(), String> {
    let Some(pid) = peer.pid.filter(|pid| *pid > 0) else {
        return Err(
            "the kernel did not say which process is at the other end of the socket".into(),
        );
    };
    if cgroup.is_empty() || !cgroup.starts_with('/') {
        return Err(format!("{unit} does not run"));
    }
    let not_of = || {
        format!(
            "the process at the other end of the socket (pid {pid}) is not of {unit}, which the \
             gateway runs for this chat app"
        )
    };
    let text = procs.cgroup(pid).ok_or_else(not_of)?;
    let of = cgroup_path(&text).ok_or_else(not_of)?;
    let within = of == cgroup
        || of
            .strip_prefix(cgroup)
            .is_some_and(|rest| rest.starts_with('/'));
    if !within {
        return Err(not_of());
    }
    if procs.euid(pid) != Some(peer.uid) {
        return Err(not_of());
    }
    if peer.pidfd.as_deref().is_some_and(|fd| !procs.alive(fd)) {
        return Err(format!(
            "the process at the other end of the socket (pid {pid}) ended as it was looked at"
        ));
    }
    Ok(())
}

/// Why a connection to the gateway's socket is not let in as the instance
/// of a chat app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    /// It is not a process of that instance, or the gateway does not run it.
    Not(String),
    /// systemd did not say how the instance is, so it could not be told.
    Unanswered(String),
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Not(why) | Self::Unanswered(why) => f.write_str(why),
        }
    }
}

/// Where the adapter tokens of the chat apps come from.
#[async_trait::async_trait]
pub trait Tokens: Send + Sync {
    /// A new adapter token for the chat app `key`, kept in place of the one
    /// it had, so that none given before lets anything in; `None` when it
    /// cannot be made.
    async fn renew(&self, key: &AccountKey) -> Option<String>;
}

/// A chat app whose adapter the gateway is to run, with its adapter token
/// (`None` when it cannot be opened).
#[derive(Debug, Clone)]
pub struct Want {
    pub key: AccountKey,
    pub token: Option<String>,
}

/// What the last look at the instances found.
#[derive(Debug, Default)]
struct Seen {
    /// Kinds whose adapter cannot be run, and why.
    kinds: HashMap<String, CannotRun>,
    /// Chat apps whose instance runs, started by someone else.
    foreign: HashSet<AccountKey>,
    /// What systemctl said, failing, for a chat app's instance.
    errors: HashMap<AccountKey, String>,
    /// How systemd said each unit is, by name: at the last look, or as a
    /// connection to the socket was checked, or the API asked, since.
    shown: HashMap<String, Shown>,
}

/// What one look at the instances leaves to the next.
#[derive(Debug, Default)]
struct Held {
    /// Adapter tokens made anew for instances whose file could not be
    /// written yet: given at the next try, so none is made for each.
    tokens: HashMap<AccountKey, String>,
    /// Instances whose file could not be written: when it is tried again.
    retry: HashMap<AccountKey, Retry>,
    /// Chat apps whose instance the gateway stopped as it could not run its
    /// kind: whether their adapter token was made anew since.
    retiring: HashMap<AccountKey, bool>,
}

/// When an instance's file that could not be written is tried again.
#[derive(Debug, Clone)]
struct Retry {
    at: Instant,
    /// How long was waited for this try; the next waits twice as long.
    wait: Duration,
    /// Why it could not be written.
    error: String,
}

/// One chat app's instance, as the API shows it.
#[derive(Debug, Clone, Serialize)]
pub struct UnitView {
    /// The unit the gateway runs it as.
    pub unit: String,
    /// The gateway runs it.
    pub runs: bool,
    /// As systemd says: `ActiveState`, `SubState`, `NRestarts`.
    pub active_state: Option<String>,
    pub sub_state: Option<String>,
    pub restarts: Option<u32>,
    /// The command that shows its log.
    pub logs: String,
    /// What systemctl said when the gateway last started, restarted or
    /// stopped it, failing.
    pub error: Option<String>,
    pub cannot_run: Option<CannotRun>,
}

/// Whether the gateway can run a kind's adapters, as the API shows it: so
/// the operator knows before connecting a chat app of the kind.
#[derive(Debug, Clone, Serialize)]
pub struct KindView {
    pub kind: String,
    /// systemd said how the kind is; when it did not, nothing is told of it.
    pub known: bool,
    /// Why the gateway cannot run its adapters, and what to do.
    pub cannot_run: Option<CannotRun>,
}

/// How the instances of some chat apps are, and whether the gateway can run
/// the adapters of some kinds, as the API shows them.
#[derive(Debug, Default)]
pub struct Look {
    pub units: HashMap<AccountKey, UnitView>,
    pub kinds: Vec<KindView>,
}

/// The account of the instance asked of to tell how a kind is: no chat
/// app's, as an id starts with a letter or a digit.
const PROBE: &str = "_";

/// The adapters the gateway runs.
#[derive(Debug)]
pub struct Units {
    /// Why this gateway runs none, when it does not.
    host: Option<Reason>,
    launcher: Arc<dyn Launcher>,
    procs: Arc<dyn Procs>,
    /// What each instance is given: `<env_dir>/<kind>/<account>.env`.
    env_dir: PathBuf,
    socket: PathBuf,
    /// The gateway's TCP address, as a WebSocket URL.
    gateway: String,
    /// Who must own what the gateway writes and the binaries it runs: root.
    owner: u32,
    reconciling: tokio::sync::Mutex<Held>,
    seen: Mutex<Seen>,
    /// When it was last logged that systemd did not answer as a connection
    /// was checked.
    unanswered_said: Mutex<Option<Instant>>,
    /// What systemd last said of the kinds' instances no chat app has, by
    /// unit, and when.
    kinds_seen: Mutex<Option<(Instant, HashMap<String, Shown>)>>,
}

impl Units {
    /// This gateway's: it runs adapters as root and the main process of the
    /// unit `lanting`, which it asks systemd through `launcher`. `listen` is
    /// its TCP address.
    pub async fn detect(launcher: Arc<dyn Launcher>, listen: &str) -> Self {
        // SAFETY: geteuid has no preconditions and cannot fail.
        let root = unsafe { libc::geteuid() } == 0;
        let host = if !root {
            Some(Reason::NotRoot)
        } else if !Path::new("/run/systemd/system").is_dir() {
            Some(Reason::NotSystemdUnit)
        } else {
            let args = ["show", "-p", "MainPID", "--value", GATEWAY_UNIT].map(String::from);
            let main = launcher
                .run(Path::new("systemctl"), &args, SYSTEMCTL_WITHIN)
                .await
                .ok()
                .filter(|out| out.status.success())
                .and_then(|out| {
                    String::from_utf8_lossy(&out.stdout)
                        .trim()
                        .parse::<u32>()
                        .ok()
                });
            (main != Some(std::process::id())).then_some(Reason::NotSystemdUnit)
        };
        let runtime = Path::new(RUNTIME_DIR);
        Self::new(
            host,
            launcher,
            Arc::new(ProcFs),
            (runtime.join(ENV_DIR), runtime.join(SOCKET_NAME)),
            gateway_url(listen),
            0,
        )
    }

    /// Units run with `launcher` and `procs`, the files at `paths` (the
    /// directory of what instances are given, the socket), owned by `owner`;
    /// none when `host` says why not.
    #[must_use]
    pub fn new(
        host: Option<Reason>,
        launcher: Arc<dyn Launcher>,
        procs: Arc<dyn Procs>,
        (env_dir, socket): (PathBuf, PathBuf),
        gateway: String,
        owner: u32,
    ) -> Self {
        Self {
            host,
            launcher,
            procs,
            env_dir,
            socket,
            gateway,
            owner,
            reconciling: tokio::sync::Mutex::default(),
            seen: Mutex::default(),
            unanswered_said: Mutex::default(),
            kinds_seen: Mutex::default(),
        }
    }

    /// Why this gateway runs no adapter, when it does not.
    #[must_use]
    pub fn host_reason(&self) -> Option<Reason> {
        self.host
    }

    /// The socket the adapters connect to.
    #[must_use]
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    fn seen(&self) -> std::sync::MutexGuard<'_, Seen> {
        self.seen.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the gateway runs, or is about to run, the adapter of the chat
    /// app `key` (one it keeps and runs now): so its secrets go to nothing
    /// but that instance. A kind not looked at yet is taken as installed;
    /// one installed whose binary is gone or not root's alone is taken as
    /// run, so that nothing gets in for it until that is mended.
    #[must_use]
    pub fn runs(&self, key: &AccountKey) -> bool {
        if self.host.is_some() {
            return false;
        }
        let seen = self.seen();
        let not_installed = seen
            .kinds
            .get(&key.channel)
            .is_some_and(|why| why.reason == Reason::NotInstalled);
        !not_installed && !seen.foreign.contains(key)
    }

    /// Whether the gateway would run the adapter of `key`, as systemd says
    /// now of its kind: it runs adapters, and the kind is installed. Taken
    /// as so when systemd cannot be asked.
    pub async fn may_run(&self, key: &AccountKey) -> bool {
        if self.host.is_some() {
            return false;
        }
        let unit = unit_name(&key.channel, &key.account_id);
        match self.show(std::slice::from_ref(&unit)).await {
            Some(shown) => self.kind_check(&key.channel, shown.get(&unit)).is_none(),
            None => true,
        }
    }

    /// Where what the instance of `key` is given is written.
    fn env_path(&self, key: &AccountKey) -> PathBuf {
        self.env_dir
            .join(&key.channel)
            .join(format!("{}.env", key.account_id))
    }

    /// What the instance of `key` is given, with `token`.
    fn env_text(&self, key: &AccountKey, token: &str) -> String {
        crate::upgrade::env_file_text(&[
            ("LANTING_MANAGED".into(), "1".into()),
            ("LANTING_CHANNEL_ID".into(), key.channel.clone()),
            ("LANTING_ACCOUNT_ID".into(), key.account_id.clone()),
            (
                "LANTING_GATEWAY_SOCKET".into(),
                self.socket.to_string_lossy().into_owned(),
            ),
            ("LANTING_GATEWAY".into(), self.gateway.clone()),
            ("LANTING_ADAPTER_TOKEN".into(), token.to_string()),
        ])
    }

    /// The chat apps an instance was started for: those whose file is in
    /// the gateway's directory, of a kind and id the gateway could have
    /// written.
    fn ours(&self) -> Vec<AccountKey> {
        let mut ours = Vec::new();
        let Ok(kinds) = std::fs::read_dir(&self.env_dir) else {
            return ours;
        };
        for kind in kinds.flatten() {
            let Some(channel) = kind.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if !plain_name(&channel) || !kind.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let Ok(files) = std::fs::read_dir(kind.path()) else {
                continue;
            };
            for file in files.flatten() {
                let name = file.file_name();
                let Some(account) = name.to_str().and_then(|n| n.strip_suffix(".env")) else {
                    continue;
                };
                if plain_name(account) {
                    ours.push(AccountKey::new(&channel, account));
                }
            }
        }
        ours.sort_by(|a, b| (&a.channel, &a.account_id).cmp(&(&b.channel, &b.account_id)));
        ours
    }

    /// Write `text` for `key`'s instance; whether it changed what was
    /// there. The directories are made as they must be: the gateway's
    /// runtime directory open to all (the socket is in it), the rest root's
    /// alone.
    fn write_env(&self, key: &AccountKey, text: &str) -> std::io::Result<bool> {
        let path = self.env_path(key);
        if std::fs::read_to_string(&path).is_ok_and(|was| was == text) {
            return Ok(false);
        }
        if let Some(runtime) = self.env_dir.parent() {
            own_dir(runtime, 0o755, self.owner)?;
        }
        own_dir(&self.env_dir, 0o700, self.owner)?;
        crate::upgrade::write_whole(&path, text, self.owner)?;
        Ok(true)
    }

    async fn systemctl(&self, args: &[&str]) -> Result<String, String> {
        self.systemctl_within(args, SYSTEMCTL_WITHIN).await
    }

    async fn systemctl_within(&self, args: &[&str], within: Duration) -> Result<String, String> {
        let args: Vec<String> = args.iter().map(|a| (*a).to_string()).collect();
        match self
            .launcher
            .run(Path::new("systemctl"), &args, within)
            .await
        {
            Ok(out) if out.status.success() => {
                Ok(String::from_utf8_lossy(&out.stdout).into_owned())
            }
            Ok(out) => {
                let said = String::from_utf8_lossy(&out.stderr).trim().to_string();
                Err(if said.is_empty() {
                    format!("systemctl {} ended with {}", args.join(" "), out.status)
                } else {
                    said
                })
            }
            Err(e) => Err(format!("systemctl {} gave no answer: {e}", args.join(" "))),
        }
    }

    /// How systemd says `units` are, waited for `within`; what went wrong
    /// when it cannot be asked.
    async fn ask(
        &self,
        units: &[String],
        within: Duration,
    ) -> Result<HashMap<String, Shown>, String> {
        if units.is_empty() {
            return Ok(HashMap::new());
        }
        let mut args = vec!["show"];
        for property in SHOWN {
            args.extend(["-p", property]);
        }
        args.extend(units.iter().map(String::as_str));
        self.systemctl_within(&args, within)
            .await
            .map(|printed| parse_shown(&printed))
    }

    /// How systemd says `units` are; `None`, logged, when it cannot be asked.
    async fn show(&self, units: &[String]) -> Option<HashMap<String, Shown>> {
        match self.ask(units, SYSTEMCTL_WITHIN).await {
            Ok(shown) => Some(shown),
            Err(e) => {
                warn!(error = %e, "could not ask systemd how the chat apps' adapters are");
                None
            }
        }
    }

    /// Why `kind`'s adapter cannot be run, as systemd shows its instance.
    fn kind_check(&self, kind: &str, shown: Option<&Shown>) -> Option<CannotRun> {
        let Some(shown) = shown.filter(|s| s.loaded()) else {
            return Some(CannotRun::not_installed(kind));
        };
        let Some(binary) = &shown.exec else {
            return Some(CannotRun::not_installed(kind));
        };
        binary_check(binary, self.owner).err().map(|mut why| {
            why.run = Some(install_command(kind));
            why
        })
    }

    /// How systemd says `units` are: asked of all at once, or, when that
    /// fails, of each; one it did not say of is left out.
    async fn show_each(&self, units: &[String]) -> HashMap<String, Shown> {
        if let Some(all) = self.show(units).await {
            return all;
        }
        let mut each = HashMap::new();
        for unit in units {
            if let Some(one) = self.show(std::slice::from_ref(unit)).await {
                each.extend(one);
            }
        }
        each
    }

    /// Run the adapters of `wants` and only those: of each, the instance is
    /// given what it needs and started, or restarted when what it is given
    /// changed (a new adapter token). Written anew, it is given a new
    /// adapter token from `tokens` first: one made so whose file cannot be
    /// written is given at the next try, which waits twice as long as the
    /// one before. An instance the gateway started for a chat app not
    /// wanted (paused, removed, config.toml's now), or whose kind it cannot
    /// run any more (its binary gone, or no longer root's alone), is stopped
    /// and its file removed; of the latter, the chat app is given a new
    /// adapter token, once. Units the gateway did not start are left alone.
    pub async fn reconcile_with(&self, wants: &[Want], tokens: &dyn Tokens) {
        if self.host.is_some() {
            return;
        }
        let mut held = self.reconciling.lock().await;
        let ours = self.ours();
        let wanted: HashSet<&AccountKey> = wants.iter().map(|w| &w.key).collect();
        let mut names: Vec<String> = wants
            .iter()
            .map(|w| &w.key)
            .chain(ours.iter())
            .map(|k| unit_name(&k.channel, &k.account_id))
            .filter(|unit| unit.len() <= UNIT_NAME_MAX)
            .collect();
        names.sort();
        names.dedup();
        let shown = self.show_each(&names).await;
        let mut kinds: BTreeMap<String, Option<CannotRun>> = BTreeMap::new();
        let mut foreign = HashSet::new();
        let mut errors = HashMap::new();
        let mut stop: Vec<&AccountKey> = ours.iter().filter(|k| !wanted.contains(k)).collect();
        for want in wants {
            let key = &want.key;
            let unit = unit_name(&key.channel, &key.account_id);
            let is_ours = ours.contains(key);
            if unit.len() > UNIT_NAME_MAX {
                errors.insert(
                    key.clone(),
                    format!("its unit name is longer than systemd takes ({UNIT_NAME_MAX} bytes)"),
                );
                continue;
            }
            let Some(now) = shown.get(&unit) else {
                errors.insert(key.clone(), format!("systemd did not say how {unit} is"));
                continue;
            };
            let cannot = kinds
                .entry(key.channel.clone())
                .or_insert_with(|| self.kind_check(&key.channel, Some(now)))
                .clone();
            if let Some(why) = cannot {
                warn!(channel = %key.channel, account = %key.account_id, reason = %why.says, "not running a chat app's adapter");
                // A token made for a file not written was given to no one.
                held.tokens.remove(key);
                // One it started stops: what it would run again is not to be
                // trusted, nor the adapter token it had, which what ran as it
                // could have kept.
                if is_ours {
                    stop.push(key);
                    held.retiring.entry(key.clone()).or_insert(false);
                }
                if held.retiring.get(key) == Some(&false) {
                    info!(channel = %key.channel, account = %key.account_id, %unit, "giving a chat app a new adapter token as the gateway stops its adapter");
                    if tokens.renew(key).await.is_some() {
                        held.retiring.insert(key.clone(), true);
                    }
                }
                continue;
            }
            let up = now.up();
            if up && !is_ours {
                warn!(channel = %key.channel, account = %key.account_id, %unit, "a chat app's adapter runs, started by someone else; the gateway leaves it alone");
                foreign.insert(key.clone());
                continue;
            }
            if let Some(retry) = held.retry.get(key)
                && Instant::now() < retry.at
            {
                errors.insert(key.clone(), retry.error.clone());
                continue;
            }
            let token = if is_ours {
                want.token.clone()
            } else {
                match held.tokens.get(key) {
                    // Made anew at a try before, and still the chat app's.
                    Some(made) if want.token.as_ref() == Some(made) => Some(made.clone()),
                    _ => {
                        info!(channel = %key.channel, account = %key.account_id, %unit, "giving a chat app a new adapter token as the gateway takes its adapter on");
                        let made = tokens.renew(key).await;
                        if let Some(made) = &made {
                            held.tokens.insert(key.clone(), made.clone());
                        }
                        made
                    }
                }
            };
            let Some(token) = token else {
                errors.insert(
                    key.clone(),
                    "the chat app's adapter token could not be opened or made".to_string(),
                );
                continue;
            };
            let changed = match self.write_env(key, &self.env_text(key, &token)) {
                Ok(changed) => {
                    held.tokens.remove(key);
                    held.retry.remove(key);
                    held.retiring.remove(key);
                    changed
                }
                Err(e) => {
                    let error = format!("could not write its environment: {e}");
                    let wait = held
                        .retry
                        .get(key)
                        .map_or(RETRY_FIRST, |before| (before.wait * 2).min(RETRY_MOST));
                    warn!(channel = %key.channel, account = %key.account_id, error = %e, retry_in = ?wait, "could not write what a chat app's adapter is given");
                    held.retry.insert(
                        key.clone(),
                        Retry {
                            at: Instant::now() + wait,
                            wait,
                            error: error.clone(),
                        },
                    );
                    errors.insert(key.clone(), error);
                    continue;
                }
            };
            let done = if up && changed {
                info!(channel = %key.channel, account = %key.account_id, %unit, "restarting a chat app's adapter with what it is given now");
                self.systemctl(&["restart", unit.as_str()]).await
            } else if up {
                Ok(String::new())
            } else {
                if now.active == "failed" {
                    let _ = self.systemctl(&["reset-failed", unit.as_str()]).await;
                }
                info!(channel = %key.channel, account = %key.account_id, %unit, "starting a chat app's adapter");
                self.systemctl(&["start", unit.as_str()]).await
            };
            if let Err(e) = done {
                warn!(channel = %key.channel, account = %key.account_id, %unit, error = %e, "systemd did not start a chat app's adapter");
                errors.insert(key.clone(), e);
            }
        }
        for key in stop {
            let unit = unit_name(&key.channel, &key.account_id);
            // A unit systemd has not loaded, and that does not run, has
            // nothing to stop (its template gone, say).
            let gone = shown.get(&unit).is_some_and(|s| !s.loaded() && !s.up());
            info!(channel = %key.channel, account = %key.account_id, %unit, "stopping a chat app's adapter the gateway no longer runs");
            let stopped = if gone {
                Ok(String::new())
            } else {
                self.systemctl(&["stop", unit.as_str()]).await
            };
            match stopped {
                Ok(_) => {
                    if let Err(e) = crate::upgrade::remove_whole(&self.env_path(key), self.owner) {
                        warn!(channel = %key.channel, account = %key.account_id, error = %e, "could not remove what a stopped adapter was given");
                    }
                }
                // Its file stays, so it is stopped at the next look.
                Err(e) => {
                    warn!(channel = %key.channel, account = %key.account_id, %unit, error = %e, "systemd did not stop a chat app's adapter");
                    errors.insert(key.clone(), e);
                }
            }
        }
        held.tokens.retain(|key, _| wanted.contains(key));
        held.retry.retain(|key, _| wanted.contains(key));
        held.retiring.retain(|key, _| wanted.contains(key));
        *self.seen() = Seen {
            kinds: kinds
                .into_iter()
                .filter_map(|(kind, why)| why.map(|why| (kind, why)))
                .collect(),
            foreign,
            errors,
            shown,
        };
    }

    /// How systemd says `units` and the kinds' `probes` are, asked in one
    /// call waited for [`LOOK_WITHIN`]; the probes only once what it said of
    /// them is older than [`KINDS_KEPT`]. When it does not answer, what it
    /// said of each when last asked.
    async fn shown_now(&self, units: &[String], probes: &[String]) -> HashMap<String, Shown> {
        let kept = {
            let seen = self
                .kinds_seen
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            seen.as_ref()
                .filter(|(at, said)| {
                    at.elapsed() < KINDS_KEPT && probes.iter().all(|p| said.contains_key(p))
                })
                .map(|(_, said)| said.clone())
        };
        let mut asked: Vec<String> = units
            .iter()
            .filter(|unit| unit.len() <= UNIT_NAME_MAX)
            .cloned()
            .collect();
        if kept.is_none() {
            asked.extend(probes.iter().cloned());
        }
        asked.sort();
        asked.dedup();
        match self.ask(&asked, LOOK_WITHIN).await {
            Ok(mut shown) => {
                {
                    let mut seen = self.seen();
                    for unit in units {
                        if let Some(now) = shown.get(unit) {
                            seen.shown.insert(unit.clone(), now.clone());
                        }
                    }
                }
                match kept {
                    Some(kept) => shown.extend(kept),
                    None if !probes.is_empty() => {
                        let said = probes
                            .iter()
                            .filter_map(|p| shown.get(p).map(|s| (p.clone(), s.clone())))
                            .collect();
                        *self
                            .kinds_seen
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner) = Some((Instant::now(), said));
                    }
                    None => {}
                }
                shown
            }
            Err(e) => {
                warn!(error = %e, "systemd did not say how the chat apps' adapters are: told as last seen");
                let seen = self.seen();
                let mut known: HashMap<String, Shown> = units
                    .iter()
                    .filter_map(|u| seen.shown.get(u).map(|s| (u.clone(), s.clone())))
                    .collect();
                drop(seen);
                if let Some((_, said)) = self
                    .kinds_seen
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .as_ref()
                {
                    known.extend(
                        probes
                            .iter()
                            .filter_map(|p| said.get(p).map(|s| (p.clone(), s.clone()))),
                    );
                }
                known
            }
        }
    }

    /// How the instances of `keys` are now, and whether the gateway can run
    /// the adapters of `kinds` (as systemd says of an instance of each that
    /// no chat app has), as the API shows them; `wanted` says of each key
    /// whether the gateway is to run it (it is not paused, nor
    /// config.toml's). systemd is asked once, for at most [`LOOK_WITHIN`].
    pub async fn look(&self, keys: &[(AccountKey, bool)], kinds: &[&str]) -> Look {
        let names: Vec<String> = keys
            .iter()
            .map(|(k, _)| unit_name(&k.channel, &k.account_id))
            .collect();
        let probes: Vec<String> = kinds.iter().map(|kind| unit_name(kind, PROBE)).collect();
        let shown = match self.host {
            Some(_) => None,
            None => Some(self.shown_now(&names, &probes).await),
        };
        let ours: HashSet<AccountKey> = self.ours().into_iter().collect();
        let seen = self.seen();
        let units = keys
            .iter()
            .zip(names)
            .map(|((key, wanted), unit)| {
                let now = shown.as_ref().and_then(|s| s.get(&unit));
                let cannot_run = match (self.host, now) {
                    (Some(reason), _) => Some(CannotRun::of_host(reason)),
                    // systemd did not say: nothing is told of it.
                    (None, None) => None,
                    (None, Some(now)) => self.kind_check(&key.channel, Some(now)).or_else(|| {
                        (now.up() && !ours.contains(key)).then(|| CannotRun {
                            reason: Reason::Foreign,
                            says: format!(
                                "{unit} runs, but the gateway did not start it, so it leaves it \
                                 alone; stop it to have the gateway run the adapter"
                            ),
                            run: Some(format!("sudo systemctl stop '{unit}'")),
                        })
                    }),
                };
                let view = UnitView {
                    runs: *wanted && cannot_run.is_none() && self.host.is_none() && now.is_some(),
                    active_state: now.map(|s| s.active.clone()),
                    sub_state: now.map(|s| s.sub.clone()),
                    restarts: now.and_then(|s| s.restarts),
                    logs: logs_command(&unit),
                    error: seen.errors.get(key).cloned(),
                    cannot_run: cannot_run.filter(|_| *wanted),
                    unit,
                };
                (key.clone(), view)
            })
            .collect();
        let kinds = kinds
            .iter()
            .zip(&probes)
            .map(|(kind, probe)| match self.host {
                Some(reason) => KindView {
                    kind: (*kind).to_string(),
                    known: true,
                    cannot_run: Some(CannotRun::of_host(reason)),
                },
                None => {
                    let now = shown.as_ref().and_then(|s| s.get(probe));
                    KindView {
                        kind: (*kind).to_string(),
                        known: now.is_some(),
                        cannot_run: now.and_then(|now| self.kind_check(kind, Some(now))),
                    }
                }
            })
            .collect();
        Look { units, kinds }
    }

    /// How the instances of `keys` are now, as [`Units::look`] tells.
    pub async fn views(&self, keys: &[(AccountKey, bool)]) -> HashMap<AccountKey, UnitView> {
        self.look(keys, &[]).await.units
    }

    /// Whether `peer`, connected to the gateway's socket, is a process of the
    /// instance the gateway runs for `key`, as [`check_peer`] tells, while
    /// the gateway can run its kind (its binary still root's alone); why
    /// not, when not. The unit's cgroup is the one systemd said last; it is
    /// asked again, for at most [`PEER_WITHIN`], only when that does not
    /// take `peer` in. That systemd did not answer is logged at most once
    /// every [`UNANSWERED_SAID_EVERY`].
    pub async fn instance_peer(&self, key: &AccountKey, peer: &Peer) -> Result<(), Refused> {
        let unit = unit_name(&key.channel, &key.account_id);
        if self.host.is_some() {
            return Err(Refused::Not("the gateway runs no adapter here".into()));
        }
        let procs = self.procs.as_ref();
        let known = self.seen().shown.get(&unit).cloned();
        if let Some(known) = known
            && check_peer(&unit, &known.cgroup, peer, procs).is_ok()
        {
            return self.kind_runs(key, &unit, &known);
        }
        let now = match self.ask(std::slice::from_ref(&unit), PEER_WITHIN).await {
            Ok(mut shown) => shown.remove(&unit),
            Err(e) => {
                let mut said = self
                    .unanswered_said
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if said.is_none_or(|at| at.elapsed() >= UNANSWERED_SAID_EVERY) {
                    *said = Some(Instant::now());
                    warn!(%unit, error = %e, "systemd did not say how a chat app's adapter is, so connections for it over the socket are turned away for now (said at most once a minute)");
                }
                None
            }
        };
        let Some(now) = now else {
            return Err(Refused::Unanswered(format!(
                "systemd did not say how {unit} is; try again"
            )));
        };
        self.seen().shown.insert(unit.clone(), now.clone());
        self.kind_runs(key, &unit, &now)?;
        check_peer(&unit, &now.cgroup, peer, procs).map_err(Refused::Not)
    }

    /// Whether the gateway can run `key`'s kind as `shown` says of its unit
    /// `unit`.
    fn kind_runs(&self, key: &AccountKey, unit: &str, shown: &Shown) -> Result<(), Refused> {
        match self.kind_check(&key.channel, Some(shown)) {
            Some(why) => Err(Refused::Not(format!(
                "the gateway does not run {unit}: {}",
                why.says
            ))),
            None => Ok(()),
        }
    }

    /// The socket the adapters connect to, listened on: made anew, in the
    /// gateway's runtime directory (root's, open to all), anyone may
    /// connect (what lets an adapter in is its token).
    ///
    /// # Errors
    ///
    /// The directory is not root's, or the socket cannot be made.
    pub fn listen(&self) -> std::io::Result<tokio::net::UnixListener> {
        if let Some(dir) = self.socket.parent() {
            own_dir(dir, 0o755, self.owner)?;
        }
        match std::fs::symlink_metadata(&self.socket) {
            Ok(meta) if std::os::unix::fs::FileTypeExt::is_socket(&meta.file_type()) => {
                std::fs::remove_file(&self.socket)?;
            }
            Ok(_) => {
                return Err(std::io::Error::other(format!(
                    "{} is there and is not a socket",
                    self.socket.display()
                )));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let listener = tokio::net::UnixListener::bind(&self.socket)?;
        std::fs::set_permissions(&self.socket, std::fs::Permissions::from_mode(0o666))?;
        Ok(listener)
    }
}

/// `dir`, made with `mode` if it is not there; there, it must be a
/// directory (not a link) of `owner`'s, and is given `mode`.
fn own_dir(dir: &Path, mode: u32, owner: u32) -> std::io::Result<()> {
    match std::fs::DirBuilder::new().mode(mode).create(dir) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    let open = crate::upgrade::open_own_dir(dir, owner)?;
    if open.metadata()?.mode() & 0o7777 != mode {
        open.set_permissions(std::fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

/// A kind or an account id as the gateway names files after: lowercase
/// letters, digits, `-` and `_`, not starting with `-`.
fn plain_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
}

/// The gateway's TCP address `listen` as the WebSocket URL an adapter on
/// this host reaches it at: an unspecified address is loopback.
#[must_use]
pub fn gateway_url(listen: &str) -> String {
    match listen.parse::<std::net::SocketAddr>() {
        Ok(mut addr) => {
            if addr.ip().is_unspecified() {
                addr.set_ip(match addr {
                    std::net::SocketAddr::V4(_) => std::net::Ipv4Addr::LOCALHOST.into(),
                    std::net::SocketAddr::V6(_) => std::net::Ipv6Addr::LOCALHOST.into(),
                });
            }
            format!("ws://{addr}")
        }
        Err(_) => format!("ws://{listen}"),
    }
}

/// Run the adapters of the chat apps the gateway keeps as the tables say
/// now ([`Units::reconcile_with`]).
pub async fn reconcile(state: &AppState) {
    let units = &state.channel_units;
    if units.host_reason().is_some() {
        return;
    }
    let tables = state.channel_router.tables();
    let mut keys: Vec<&AccountKey> = tables
        .from_dashboard
        .keys()
        .filter(|k| crate::api::chat_apps::is_kind(&k.channel))
        .collect();
    keys.sort_by(|a, b| (&a.channel, &a.account_id).cmp(&(&b.channel, &b.account_id)));
    let mut wants = Vec::with_capacity(keys.len());
    for key in keys {
        wants.push(Want {
            key: key.clone(),
            token: crate::api::chat_apps::adapter_token(state, key).await,
        });
    }
    units.reconcile_with(&wants, &Kept(state)).await;
}

/// The adapter tokens the gateway keeps for its chat apps.
struct Kept<'a>(&'a AppState);

#[async_trait::async_trait]
impl Tokens for Kept<'_> {
    async fn renew(&self, key: &AccountKey) -> Option<String> {
        crate::api::chat_apps::renew_token(self.0, key).await
    }
}

/// Look at the instances at once, then whenever the tables change, and
/// every [`RECONCILE_EVERY`] though they do not.
pub fn spawn(state: AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        if let Some(reason) = state.channel_units.host_reason() {
            info!(
                ?reason,
                "the gateway runs no chat app's adapter: {}",
                CannotRun::of_host(reason).says
            );
            return;
        }
        let changes = state.channel_router.changes();
        loop {
            reconcile(&state).await;
            tokio::select! {
                () = changes.notified() => {}
                () = tokio::time::sleep(RECONCILE_EVERY) => {}
            }
        }
    })
}

#[cfg(test)]
impl Units {
    /// Units that run nothing, for tests that do not look at them.
    pub(crate) fn idle() -> Self {
        Self::new(
            Some(Reason::NotRoot),
            Arc::new(crate::upgrade::tests::Script::default()),
            Arc::new(ProcFs),
            (
                PathBuf::from("/nonexistent/lanting/channels"),
                PathBuf::from("/nonexistent/lanting/channel.sock"),
            ),
            "ws://127.0.0.1:8080".into(),
            0,
        )
    }
}

#[cfg(test)]
pub(crate) mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;
    use crate::upgrade::tests::Script;
    use lanting_core::channel_units::escape;

    /// systemd as tests see it: the units there, with how each is, changed
    /// by start, restart and stop as systemd would; a template is there for
    /// the kinds in `installed`, its binary `binary`.
    #[derive(Debug, Default)]
    pub(crate) struct Systemd {
        pub(crate) installed: Vec<String>,
        pub(crate) binary: PathBuf,
        /// By unit: ActiveState, and how often it was started.
        pub(crate) units: HashMap<String, (String, u32)>,
        /// Units whose start fails.
        pub(crate) failing: HashSet<String>,
        pub(crate) cgroup: HashMap<String, String>,
        /// Units a `show` naming them gets no answer for.
        pub(crate) unanswered: HashSet<String>,
    }

    impl Systemd {
        fn kind_of(unit: &str) -> Option<&str> {
            unit.strip_prefix("lanting-channel-")?.split('@').next()
        }

        fn answer(&mut self, args: &str) -> (i32, String, String) {
            let words: Vec<&str> = args.split(' ').collect();
            match words.first().copied() {
                Some("show") if self.unanswered.iter().any(|u| words.contains(&u.as_str())) => (
                    1,
                    String::new(),
                    "Failed to get properties: timed out".into(),
                ),
                Some("show") => {
                    let units = words.iter().skip(1).filter(|w| w.ends_with(".service"));
                    let blocks: Vec<String> = units
                        .map(|unit| {
                            let installed = Self::kind_of(unit)
                                .is_some_and(|k| self.installed.iter().any(|i| i == k));
                            let (active, starts) = self
                                .units
                                .get(*unit)
                                .cloned()
                                .unwrap_or_else(|| ("inactive".into(), 0));
                            let sub = if active == "active" {
                                "running"
                            } else {
                                "dead"
                            };
                            let load = if installed { "loaded" } else { "not-found" };
                            let exec = if installed {
                                format!(
                                    "{{ path={} ; argv[]={} ; ignore_errors=no }}",
                                    self.binary.display(),
                                    self.binary.display()
                                )
                            } else {
                                String::new()
                            };
                            let cgroup = self.cgroup.get(*unit).cloned().unwrap_or_default();
                            format!(
                                "Id={unit}\nLoadState={load}\nActiveState={active}\n\
                                 SubState={sub}\nNRestarts={starts}\nExecStart={exec}\n\
                                 ControlGroup={cgroup}\n"
                            )
                        })
                        .collect();
                    (0, blocks.join("\n"), String::new())
                }
                Some(verb @ ("start" | "restart")) => {
                    let unit = words[1];
                    let installed =
                        Self::kind_of(unit).is_some_and(|k| self.installed.iter().any(|i| i == k));
                    if !installed {
                        return (5, String::new(), format!("Unit {unit} not found."));
                    }
                    if self.failing.contains(unit) {
                        self.units.insert(unit.into(), ("failed".into(), 0));
                        return (1, String::new(), format!("Job for {unit} failed."));
                    }
                    let entry = self
                        .units
                        .entry(unit.into())
                        .or_insert_with(|| ("inactive".into(), 0));
                    if verb == "restart" || entry.0 != "active" {
                        entry.1 += 1;
                    }
                    entry.0 = "active".into();
                    (0, String::new(), String::new())
                }
                Some("stop") => {
                    if let Some(entry) = self.units.get_mut(words[1]) {
                        entry.0 = "inactive".into();
                    }
                    (0, String::new(), String::new())
                }
                Some("reset-failed") => {
                    if let Some(entry) = self.units.get_mut(words[1]) {
                        entry.0 = "inactive".into();
                    }
                    (0, String::new(), String::new())
                }
                _ => (1, String::new(), format!("unexpected systemctl {args}")),
            }
        }
    }

    /// A launcher answering as `systemd` says, and the calls made.
    pub(crate) fn scripted(systemd: Arc<Mutex<Systemd>>) -> Arc<Script> {
        Arc::new(Script::answering(move |program, args| {
            if program != "systemctl" {
                return (1, String::new(), format!("no {program} here"));
            }
            systemd.lock().unwrap().answer(args)
        }))
    }

    /// A binary root would install, owned by whoever runs the test, in a
    /// directory only they write.
    pub(crate) fn adapter_binary(dir: &Path) -> PathBuf {
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = bin.join("lanting-channel-telegram");
        std::fs::write(&path, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    pub(crate) fn me() -> u32 {
        // SAFETY: getuid has no preconditions and cannot fail.
        unsafe { libc::getuid() }
    }

    /// Units that run adapters with `launcher`, writing below `dir`.
    pub(crate) fn running(launcher: Arc<Script>, procs: Arc<dyn Procs>, dir: &Path) -> Units {
        let runtime = dir.join("run");
        Units::new(
            None,
            launcher,
            procs,
            (runtime.join("channels"), runtime.join("channel.sock")),
            gateway_url("0.0.0.0:8080"),
            me(),
        )
    }

    /// Adapter tokens made anew: `renewed-<n>`, and for whom.
    #[derive(Debug, Default)]
    pub(crate) struct Renewed(pub(crate) Mutex<Vec<AccountKey>>);

    #[async_trait::async_trait]
    impl Tokens for Renewed {
        async fn renew(&self, key: &AccountKey) -> Option<String> {
            let mut made = self.0.lock().unwrap();
            made.push(key.clone());
            Some(format!("renewed-{}", made.len()))
        }
    }

    impl Renewed {
        fn count(&self) -> usize {
            self.0.lock().unwrap().len()
        }
    }

    fn want(channel: &str, account: &str, token: &str) -> Want {
        Want {
            key: AccountKey::new(channel, account),
            token: Some(token.into()),
        }
    }

    fn verbs(script: &Script) -> Vec<String> {
        script
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, args)| args.first().is_some_and(|a| a != "show"))
            .map(|(_, args)| args.join(" "))
            .collect()
    }

    fn forget_calls(script: &Script) {
        script.calls.lock().unwrap().clear();
    }

    #[test]
    fn names_are_as_systemd_escapes_them() {
        assert_eq!(
            unit_name("telegram", "sales"),
            "lanting-channel-telegram@sales.service"
        );
        assert_eq!(
            unit_name("lark", "eu-bot_2"),
            "lanting-channel-lark@eu\\x2dbot_2.service"
        );
        assert_eq!(escape("a/b.c:d"), "a-b.c:d");
        assert_eq!(escape(".x y"), "\\x2ex\\x20y");
        assert_eq!(
            logs_command(&unit_name("lark", "eu-bot")),
            "sudo journalctl -u 'lanting-channel-lark@eu\\x2dbot.service' -n 50"
        );
        assert_eq!(template_name("discord"), "lanting-channel-discord@.service");
        assert_eq!(gateway_url("0.0.0.0:8080"), "ws://127.0.0.1:8080");
        assert_eq!(gateway_url("[::]:9"), "ws://[::1]:9");
        assert_eq!(gateway_url("127.0.0.1:18080"), "ws://127.0.0.1:18080");
    }

    #[test]
    fn several_units_are_read_from_one_show() {
        let printed = "Id=lanting-channel-lark@a.service\nLoadState=loaded\nActiveState=active\n\
                       SubState=running\nNRestarts=3\nExecStart={ path=/usr/local/bin/lanting-channel-lark ; \
                       argv[]=/usr/local/bin/lanting-channel-lark ; ignore_errors=no }\n\n\
                       Id=lanting-channel-lark@b.service\nLoadState=not-found\nActiveState=inactive\n\
                       SubState=dead\nNRestarts=0\nExecStart=\n";
        let shown = parse_shown(printed);
        let a = &shown["lanting-channel-lark@a.service"];
        assert!(a.loaded() && a.up());
        assert_eq!(a.restarts, Some(3));
        assert_eq!(
            a.exec.as_deref(),
            Some(Path::new("/usr/local/bin/lanting-channel-lark"))
        );
        let b = &shown["lanting-channel-lark@b.service"];
        assert!(!b.loaded() && !b.up());
        assert_eq!(b.exec, None);
    }

    #[tokio::test]
    async fn the_gateway_runs_the_chat_apps_it_wants_and_only_the_units_it_started() {
        let dir = tempfile::tempdir().unwrap();
        let tokens = Renewed::default();
        let systemd = Arc::new(Mutex::new(Systemd {
            installed: vec!["telegram".into()],
            binary: adapter_binary(dir.path()),
            ..Systemd::default()
        }));
        // Someone else's instance, of an account the gateway does not keep.
        systemd
            .lock()
            .unwrap()
            .units
            .insert(unit_name("telegram", "by-hand"), ("active".into(), 1));
        let script = scripted(Arc::clone(&systemd));
        let units = running(Arc::clone(&script), Arc::new(ProcFs), dir.path());
        let sales = AccountKey::new("telegram", "sales");
        let sales_unit = unit_name("telegram", "sales");

        // Started, with a new adapter token, and what it needs written
        // root's alone.
        units
            .reconcile_with(&[want("telegram", "sales", "shown-before")], &tokens)
            .await;
        assert_eq!(verbs(&script), [format!("start {sales_unit}")]);
        assert_eq!(
            tokens.0.lock().unwrap().as_slice(),
            std::slice::from_ref(&sales)
        );
        let env = units.env_path(&sales);
        assert_eq!(env, dir.path().join("run/channels/telegram/sales.env"));
        let text = std::fs::read_to_string(&env).unwrap();
        let socket = dir.path().join("run/channel.sock");
        assert_eq!(
            text,
            format!(
                "LANTING_MANAGED=\"1\"\nLANTING_CHANNEL_ID=\"telegram\"\n\
                 LANTING_ACCOUNT_ID=\"sales\"\nLANTING_GATEWAY_SOCKET=\"{}\"\n\
                 LANTING_GATEWAY=\"ws://127.0.0.1:8080\"\nLANTING_ADAPTER_TOKEN=\"renewed-1\"\n",
                socket.display()
            )
        );
        let mode = |p: &Path| std::fs::metadata(p).unwrap().mode() & 0o7777;
        assert_eq!(mode(&env), 0o600);
        assert_eq!(mode(env.parent().unwrap()), 0o700);
        assert_eq!(mode(&dir.path().join("run/channels")), 0o700);
        assert_eq!(mode(&dir.path().join("run")), 0o755);
        assert!(units.runs(&sales));

        // Nothing changed: nothing done, and the token kept.
        forget_calls(&script);
        units
            .reconcile_with(&[want("telegram", "sales", "renewed-1")], &tokens)
            .await;
        assert!(verbs(&script).is_empty(), "{:?}", verbs(&script));
        assert_eq!(tokens.count(), 1);

        // A new adapter token: written and restarted.
        units
            .reconcile_with(&[want("telegram", "sales", "token-two")], &tokens)
            .await;
        assert_eq!(verbs(&script), [format!("restart {sales_unit}")]);
        assert!(
            std::fs::read_to_string(&env)
                .unwrap()
                .contains("LANTING_ADAPTER_TOKEN=\"token-two\"")
        );

        // Stopped by hand: started again at the next look.
        systemd
            .lock()
            .unwrap()
            .units
            .insert(sales_unit.clone(), ("failed".into(), 2));
        forget_calls(&script);
        units
            .reconcile_with(&[want("telegram", "sales", "token-two")], &tokens)
            .await;
        assert_eq!(
            verbs(&script),
            [
                format!("reset-failed {sales_unit}"),
                format!("start {sales_unit}")
            ]
        );

        // No longer wanted (paused, removed): stopped, its file removed.
        // The instance someone else started is never touched.
        forget_calls(&script);
        units.reconcile_with(&[], &tokens).await;
        assert_eq!(verbs(&script), [format!("stop {sales_unit}")]);
        assert!(!env.exists());
        assert_eq!(
            systemd.lock().unwrap().units[&unit_name("telegram", "by-hand")].0,
            "active"
        );
        forget_calls(&script);
        units.reconcile_with(&[], &tokens).await;
        assert!(verbs(&script).is_empty(), "{:?}", verbs(&script));
        // Wanted again: its file written anew, with a token made anew.
        units
            .reconcile_with(&[want("telegram", "sales", "token-two")], &tokens)
            .await;
        assert_eq!(tokens.count(), 2);
        assert!(
            std::fs::read_to_string(&env)
                .unwrap()
                .contains("LANTING_ADAPTER_TOKEN=\"renewed-2\"")
        );
        let all = script.calls.lock().unwrap().clone();
        assert!(
            all.iter()
                .all(|(_, args)| !args.join(" ").contains("by\\x2dhand")),
            "{all:?}"
        );
    }

    #[tokio::test]
    async fn an_instance_someone_else_started_is_left_alone_and_said() {
        let dir = tempfile::tempdir().unwrap();
        let tokens = Renewed::default();
        let systemd = Arc::new(Mutex::new(Systemd {
            installed: vec!["telegram".into()],
            binary: adapter_binary(dir.path()),
            ..Systemd::default()
        }));
        let unit = unit_name("telegram", "shared");
        systemd
            .lock()
            .unwrap()
            .units
            .insert(unit.clone(), ("active".into(), 1));
        let script = scripted(Arc::clone(&systemd));
        let units = running(Arc::clone(&script), Arc::new(ProcFs), dir.path());
        let key = AccountKey::new("telegram", "shared");

        units
            .reconcile_with(&[want("telegram", "shared", "t")], &tokens)
            .await;
        assert!(verbs(&script).is_empty(), "{:?}", verbs(&script));
        assert!(!units.env_path(&key).exists());
        assert!(!units.runs(&key), "its secrets are not held back for it");
        let views = units.views(&[(key.clone(), true)]).await;
        let view = &views[&key];
        assert!(!view.runs);
        assert_eq!(view.active_state.as_deref(), Some("active"));
        let why = view.cannot_run.as_ref().expect("said");
        assert_eq!(why.reason, Reason::Foreign);
        assert_eq!(
            why.run.as_deref(),
            Some(format!("sudo systemctl stop '{unit}'").as_str())
        );

        // Once it is stopped, the gateway runs it.
        systemd
            .lock()
            .unwrap()
            .units
            .insert(unit.clone(), ("inactive".into(), 1));
        units
            .reconcile_with(&[want("telegram", "shared", "t")], &tokens)
            .await;
        assert_eq!(verbs(&script), [format!("start {unit}")]);
        assert!(units.runs(&key));
    }

    #[tokio::test]
    async fn each_kind_says_whether_its_adapter_can_run_before_any_chat_app_is_made() {
        let dir = tempfile::tempdir().unwrap();
        let binary = adapter_binary(dir.path());
        let systemd = Arc::new(Mutex::new(Systemd {
            installed: vec!["telegram".into()],
            binary: binary.clone(),
            ..Systemd::default()
        }));
        let script = scripted(Arc::clone(&systemd));
        let units = running(Arc::clone(&script), Arc::new(ProcFs), dir.path());
        let kinds = units.look(&[], &["telegram", "lark"]).await.kinds;
        assert_eq!(kinds.len(), 2);
        assert_eq!(kinds[0].kind, "telegram");
        assert!(kinds[0].known && kinds[0].cannot_run.is_none(), "{kinds:?}");
        assert_eq!(kinds[1].kind, "lark");
        let why = kinds[1].cannot_run.clone().expect("not installed");
        assert_eq!(why.reason, Reason::NotInstalled);
        assert_eq!(
            why.run.as_deref(),
            Some("sudo lanting channel install lark")
        );
        // Asked of an instance no chat app can have, and nothing started.
        assert!(verbs(&script).is_empty(), "{:?}", verbs(&script));
        let asked: Vec<String> = script
            .calls
            .lock()
            .unwrap()
            .iter()
            .flat_map(|(_, args)| args.clone())
            .filter(|a| a.ends_with(".service"))
            .collect();
        assert_eq!(
            asked,
            [unit_name("lark", PROBE), unit_name("telegram", PROBE)]
        );

        // Its binary anyone's to change: the command that installs it again.
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o777)).unwrap();
        let kinds = units.look(&[], &["telegram"]).await.kinds;
        let why = kinds[0].cannot_run.clone().expect("unsafe");
        assert_eq!(why.reason, Reason::BinaryUnsafe);
        assert_eq!(
            why.run.as_deref(),
            Some("sudo lanting channel install telegram")
        );

        // systemd says nothing, and has said nothing before: nothing is told
        // of it.
        let probe = unit_name("telegram", PROBE);
        systemd.lock().unwrap().unanswered.insert(probe);
        let units = running(Arc::clone(&script), Arc::new(ProcFs), dir.path());
        let kinds = units.look(&[], &["telegram"]).await.kinds;
        assert!(
            !kinds[0].known && kinds[0].cannot_run.is_none(),
            "{kinds:?}"
        );

        // A gateway that runs no adapter says why, for every kind.
        let idle = Units::idle();
        for view in idle.look(&[], &["telegram", "discord"]).await.kinds {
            assert!(view.known);
            assert_eq!(view.cannot_run.map(|why| why.reason), Some(Reason::NotRoot));
        }
    }

    /// A launcher that keeps how long each call may take, then answers as
    /// `script` does.
    #[derive(Debug)]
    struct Timed {
        script: Arc<Script>,
        within: Mutex<Vec<Duration>>,
    }

    #[async_trait::async_trait]
    impl Launcher for Timed {
        async fn run(
            &self,
            program: &Path,
            args: &[String],
            within: Duration,
        ) -> std::io::Result<std::process::Output> {
            self.within.lock().unwrap().push(within);
            self.script.run(program, args, within).await
        }
    }

    #[tokio::test]
    async fn the_page_s_look_asks_systemd_once_briefly_and_keeps_the_kinds_a_while() {
        let dir = tempfile::tempdir().unwrap();
        let tokens = Renewed::default();
        let systemd = Arc::new(Mutex::new(Systemd {
            installed: vec!["telegram".into()],
            binary: adapter_binary(dir.path()),
            ..Systemd::default()
        }));
        let script = scripted(Arc::clone(&systemd));
        let timed = Arc::new(Timed {
            script: Arc::clone(&script),
            within: Mutex::default(),
        });
        let runtime = dir.path().join("run");
        let units = Units::new(
            None,
            timed.clone(),
            Arc::new(ProcFs),
            (runtime.join("channels"), runtime.join("channel.sock")),
            gateway_url("0.0.0.0:8080"),
            me(),
        );
        let key = AccountKey::new("telegram", "sales");
        let unit = unit_name("telegram", "sales");
        let (telegram, lark) = (unit_name("telegram", PROBE), unit_name("lark", PROBE));
        units
            .reconcile_with(&[want("telegram", "sales", "t")], &tokens)
            .await;
        let units_asked = || -> Vec<Vec<String>> {
            script
                .calls
                .lock()
                .unwrap()
                .iter()
                .map(|(_, args)| {
                    args.iter()
                        .filter(|a| a.ends_with(".service"))
                        .cloned()
                        .collect()
                })
                .collect()
        };
        let asked_within = || timed.within.lock().unwrap().clone();

        // The chat apps' units and the kinds' at once, waited for briefly.
        forget_calls(&script);
        timed.within.lock().unwrap().clear();
        let look = units
            .look(&[(key.clone(), true)], &["telegram", "lark"])
            .await;
        assert_eq!(
            units_asked(),
            [vec![lark.clone(), telegram.clone(), unit.clone()]]
        );
        assert_eq!(asked_within(), [LOOK_WITHIN]);
        assert_eq!(look.units[&key].active_state.as_deref(), Some("active"));
        assert!(look.kinds[0].known && look.kinds[0].cannot_run.is_none());
        assert_eq!(
            look.kinds[1].cannot_run.as_ref().map(|why| why.reason),
            Some(Reason::NotInstalled)
        );

        // Asked again soon: the kinds are as systemd said a moment ago.
        forget_calls(&script);
        let look = units
            .look(&[(key.clone(), true)], &["telegram", "lark"])
            .await;
        assert_eq!(units_asked(), [vec![unit.clone()]]);
        assert!(look.kinds[0].known && look.kinds[1].known);

        // systemd does not answer: asked once all the same, and what it said
        // last is told.
        systemd.lock().unwrap().unanswered.insert(unit.clone());
        forget_calls(&script);
        let look = units
            .look(&[(key.clone(), true)], &["telegram", "lark"])
            .await;
        assert_eq!(units_asked(), [vec![unit.clone()]]);
        let view = &look.units[&key];
        assert_eq!(view.active_state.as_deref(), Some("active"));
        assert!(view.runs && view.cannot_run.is_none(), "{view:?}");
        assert!(look.kinds[0].known && look.kinds[0].cannot_run.is_none());

        // What it said of the kinds is old: asked again with the units.
        systemd.lock().unwrap().unanswered.clear();
        units.kinds_seen.lock().unwrap().as_mut().expect("kept").0 =
            Instant::now().checked_sub(KINDS_KEPT).expect("a while ago");
        forget_calls(&script);
        units
            .look(&[(key.clone(), true)], &["telegram", "lark"])
            .await;
        assert_eq!(units_asked(), [vec![lark, telegram, unit]]);
    }

    #[tokio::test]
    async fn nothing_is_started_where_the_adapter_is_not_installed_and_the_command_is_said() {
        let dir = tempfile::tempdir().unwrap();
        let tokens = Renewed::default();
        let binary = adapter_binary(dir.path());
        let systemd = Arc::new(Mutex::new(Systemd {
            installed: Vec::new(),
            binary: binary.clone(),
            ..Systemd::default()
        }));
        let script = scripted(Arc::clone(&systemd));
        let units = running(Arc::clone(&script), Arc::new(ProcFs), dir.path());
        let key = AccountKey::new("telegram", "sales");
        assert!(units.runs(&key), "taken as installed until looked at");
        assert!(!units.may_run(&key).await, "systemd says it is not");

        units
            .reconcile_with(&[want("telegram", "sales", "t")], &tokens)
            .await;
        assert!(verbs(&script).is_empty(), "{:?}", verbs(&script));
        assert!(!units.env_path(&key).exists());
        assert!(!units.runs(&key));
        let views = units.views(&[(key.clone(), true)]).await;
        let why = views[&key].cannot_run.clone().expect("said");
        assert_eq!(why.reason, Reason::NotInstalled);
        assert_eq!(
            why.run.as_deref(),
            Some("sudo lanting channel install telegram")
        );
        assert!(
            why.says.contains("lanting-channel-telegram@.service"),
            "{}",
            why.says
        );

        // Installed, but its binary is anyone's to change: not run.
        systemd.lock().unwrap().installed = vec!["telegram".into()];
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o777)).unwrap();
        units
            .reconcile_with(&[want("telegram", "sales", "t")], &tokens)
            .await;
        assert!(verbs(&script).is_empty(), "{:?}", verbs(&script));
        let views = units.views(&[(key.clone(), true)]).await;
        let why = views[&key].cannot_run.clone().expect("said");
        assert_eq!(why.reason, Reason::BinaryUnsafe);
        assert_eq!(
            why.run.as_deref(),
            Some("sudo lanting channel install telegram")
        );

        // Its binary gone.
        std::fs::remove_file(&binary).unwrap();
        units
            .reconcile_with(&[want("telegram", "sales", "t")], &tokens)
            .await;
        let views = units.views(&[(key.clone(), true)]).await;
        assert_eq!(
            views[&key].cannot_run.clone().unwrap().reason,
            Reason::NoBinary
        );

        // Installed as root would: started.
        adapter_binary(dir.path());
        units
            .reconcile_with(&[want("telegram", "sales", "t")], &tokens)
            .await;
        assert_eq!(
            verbs(&script),
            [format!("start {}", unit_name("telegram", "sales"))]
        );
        let views = units.views(&[(key.clone(), true)]).await;
        let view = &views[&key];
        assert!(view.runs && view.cannot_run.is_none());
        assert!(units.runs(&key) && units.may_run(&key).await);
        assert_eq!(view.active_state.as_deref(), Some("active"));
        assert_eq!(view.sub_state.as_deref(), Some("running"));
        assert_eq!(view.restarts, Some(1));
        // A paused one is not said to be runnable or not.
        let views = units.views(&[(key.clone(), false)]).await;
        assert!(!views[&key].runs && views[&key].cannot_run.is_none());
    }

    #[tokio::test]
    async fn a_start_systemd_refuses_is_shown_and_tried_again() {
        let dir = tempfile::tempdir().unwrap();
        let tokens = Renewed::default();
        let systemd = Arc::new(Mutex::new(Systemd {
            installed: vec!["telegram".into()],
            binary: adapter_binary(dir.path()),
            ..Systemd::default()
        }));
        let unit = unit_name("telegram", "sales");
        systemd.lock().unwrap().failing.insert(unit.clone());
        let script = scripted(Arc::clone(&systemd));
        let units = running(Arc::clone(&script), Arc::new(ProcFs), dir.path());
        let key = AccountKey::new("telegram", "sales");

        units
            .reconcile_with(&[want("telegram", "sales", "t")], &tokens)
            .await;
        let views = units.views(&[(key.clone(), true)]).await;
        assert_eq!(
            views[&key].error.as_deref(),
            Some(format!("Job for {unit} failed.").as_str())
        );
        assert_eq!(views[&key].active_state.as_deref(), Some("failed"));

        systemd.lock().unwrap().failing.clear();
        forget_calls(&script);
        units
            .reconcile_with(&[want("telegram", "sales", "t")], &tokens)
            .await;
        assert_eq!(
            verbs(&script),
            [format!("reset-failed {unit}"), format!("start {unit}")]
        );
        let views = units.views(&[(key.clone(), true)]).await;
        assert_eq!(views[&key].error, None);
    }

    #[tokio::test]
    async fn a_gateway_not_root_runs_nothing_and_says_what_to_do() {
        let dir = tempfile::tempdir().unwrap();
        let tokens = Renewed::default();
        let systemd = Arc::new(Mutex::new(Systemd {
            installed: vec!["telegram".into()],
            binary: adapter_binary(dir.path()),
            ..Systemd::default()
        }));
        let script = scripted(Arc::clone(&systemd));
        let runtime = dir.path().join("run");
        for reason in [Reason::NotRoot, Reason::NotSystemdUnit] {
            let units = Units::new(
                Some(reason),
                script.clone(),
                Arc::new(ProcFs),
                (runtime.join("channels"), runtime.join("channel.sock")),
                gateway_url("127.0.0.1:8080"),
                me(),
            );
            let key = AccountKey::new("telegram", "sales");
            units
                .reconcile_with(&[want("telegram", "sales", "t")], &tokens)
                .await;
            assert!(script.calls.lock().unwrap().is_empty());
            assert!(!runtime.exists());
            assert!(!units.runs(&key) && !units.may_run(&key).await);
            let views = units.views(&[(key.clone(), true)]).await;
            let why = views[&key].cannot_run.clone().expect("said");
            assert_eq!(why.reason, reason);
            assert!(why.says.contains("show_token=true"), "{}", why.says);
            assert!(!views[&key].runs);
            assert!(
                units
                    .instance_peer(
                        &key,
                        &Peer {
                            pid: Some(1),
                            uid: 0,
                            pidfd: None,
                        }
                    )
                    .await
                    .is_err()
            );
        }
    }

    /// `/proc` as told: each pid's cgroup file and user.
    #[derive(Debug, Default)]
    pub(crate) struct Told(pub(crate) HashMap<i32, (String, u32)>);

    impl Procs for Told {
        fn cgroup(&self, pid: i32) -> Option<String> {
            self.0.get(&pid).map(|(c, _)| c.clone())
        }

        fn euid(&self, pid: i32) -> Option<u32> {
            self.0.get(&pid).map(|(_, u)| *u)
        }
    }

    pub(crate) const CGROUP: &str = "/system.slice/system-lanting\\x2dchannel\\x2dtelegram.slice/\
                          lanting-channel-telegram@sales.service";

    #[tokio::test]
    async fn secrets_go_only_to_a_process_of_the_instance_the_gateway_runs() {
        // Who is at the other end, as the kernel says: this test's process.
        let (ours, theirs) = tokio::net::UnixStream::pair().unwrap();
        let peer = Peer::of(&ours);
        let me_pid = i32::try_from(std::process::id()).unwrap();
        assert_eq!((peer.pid, peer.uid), (Some(me_pid), me()));
        assert_eq!(
            (Peer::of(&theirs).pid, Peer::of(&theirs).uid),
            (Some(me_pid), me())
        );
        // Linux 6.5 and later give a pidfd of the peer too: of this process,
        // which is there.
        if let Some(pidfd) = &peer.pidfd {
            assert!(pidfd_alive(pidfd));
        }
        let unit = unit_name("telegram", "sales");

        // This process is not of the unit: refused, read from this /proc.
        let why = check_peer(&unit, CGROUP, &peer, &ProcFs).expect_err("not the unit");
        assert!(why.contains(&unit), "{why}");

        let told = |cgroup: &str, uid: u32| {
            let mut procs = Told::default();
            procs.0.insert(me_pid, (cgroup.to_string(), uid));
            procs
        };
        let unified = format!("0::{CGROUP}\n");
        assert_eq!(
            check_peer(&unit, CGROUP, &peer, &told(&unified, me())),
            Ok(())
        );
        // Below its cgroup: still the unit's.
        let below = format!("0::{CGROUP}/worker\n");
        assert_eq!(
            check_peer(&unit, CGROUP, &peer, &told(&below, me())),
            Ok(())
        );
        // cgroup v1 beside the unified one.
        let hybrid = format!("12:cpu,cpuacct:/elsewhere\n1:name=systemd:{CGROUP}\n");
        assert_eq!(
            check_peer(&unit, CGROUP, &peer, &told(&hybrid, me())),
            Ok(())
        );
        // The same name elsewhere: a user's own unit of that name.
        let users = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/\
                     lanting-channel-telegram@sales.service\n";
        assert!(check_peer(&unit, CGROUP, &peer, &told(users, me())).is_err());
        // A name that only starts as the unit's.
        let longer = format!("0::{CGROUP}x\n");
        assert!(check_peer(&unit, CGROUP, &peer, &told(&longer, me())).is_err());
        // Its pid now another user's: taken by another process since.
        assert!(check_peer(&unit, CGROUP, &peer, &told(&unified, me() + 1)).is_err());
        // The process gone, the unit not running, no pid said.
        assert!(check_peer(&unit, CGROUP, &peer, &Told::default()).is_err());
        assert!(check_peer(&unit, "", &peer, &told(&unified, me())).is_err());
        let no_pid = Peer {
            pid: None,
            uid: me(),
            pidfd: None,
        };
        assert!(check_peer(&unit, CGROUP, &no_pid, &told(&unified, me())).is_err());
        // Without a pidfd (an older kernel), the user is what is checked.
        let no_pidfd = Peer {
            pidfd: None,
            ..peer.clone()
        };
        assert_eq!(
            check_peer(&unit, CGROUP, &no_pidfd, &told(&unified, me())),
            Ok(())
        );
        // A pidfd of a process reaped since: what /proc said was another's.
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let child_pid = i32::try_from(child.id()).unwrap();
        // SAFETY: pidfd_open of a child not reaped yet.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, child_pid, 0) };
        child.wait().unwrap();
        if fd >= 0 {
            // SAFETY: the kernel opened it for this process.
            let reaped = unsafe { OwnedFd::from_raw_fd(i32::try_from(fd).unwrap()) };
            assert!(!pidfd_alive(&reaped));
            let gone = Peer {
                pidfd: Some(Arc::new(reaped)),
                ..peer.clone()
            };
            let why = check_peer(&unit, CGROUP, &gone, &told(&unified, me())).unwrap_err();
            assert!(why.contains("ended"), "{why}");
        }

        // Through Units: the cgroup is the one systemd says, while the
        // kind's binary is root's alone.
        let dir = tempfile::tempdir().unwrap();
        let binary = adapter_binary(dir.path());
        let systemd = Arc::new(Mutex::new(Systemd {
            installed: vec!["telegram".into()],
            binary: binary.clone(),
            ..Systemd::default()
        }));
        systemd
            .lock()
            .unwrap()
            .cgroup
            .insert(unit.clone(), format!("{CGROUP}\n"));
        let units = running(
            scripted(Arc::clone(&systemd)),
            Arc::new(told(&unified, me())),
            dir.path(),
        );
        let key = AccountKey::new("telegram", "sales");
        assert_eq!(units.instance_peer(&key, &peer).await, Ok(()));
        let other = AccountKey::new("telegram", "other");
        assert!(matches!(
            units.instance_peer(&other, &peer).await,
            Err(Refused::Not(_))
        ));
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o777)).unwrap();
        match units.instance_peer(&key, &peer).await {
            Err(Refused::Not(why)) => assert!(why.contains("not root's alone"), "{why}"),
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    fn shows(script: &Script) -> usize {
        script
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, args)| args.first().is_some_and(|a| a == "show"))
            .count()
    }

    #[tokio::test]
    async fn a_connection_is_checked_against_what_systemd_said_last() {
        let (ours, _theirs) = tokio::net::UnixStream::pair().unwrap();
        let peer = Peer::of(&ours);
        let me_pid = i32::try_from(std::process::id()).unwrap();
        let unit = unit_name("telegram", "sales");
        let key = AccountKey::new("telegram", "sales");
        let dir = tempfile::tempdir().unwrap();
        let binary = adapter_binary(dir.path());
        let systemd = Arc::new(Mutex::new(Systemd {
            installed: vec!["telegram".into()],
            binary: binary.clone(),
            ..Systemd::default()
        }));
        systemd
            .lock()
            .unwrap()
            .cgroup
            .insert(unit.clone(), CGROUP.into());
        let mut told = Told::default();
        told.0.insert(me_pid, (format!("0::{CGROUP}\n"), me()));
        let procs: Arc<dyn Procs> = Arc::new(told);
        let script = scripted(Arc::clone(&systemd));
        let units = running(Arc::clone(&script), Arc::clone(&procs), dir.path());

        // Asked once; then what it said is enough, though systemd does not
        // answer any more.
        assert_eq!(units.instance_peer(&key, &peer).await, Ok(()));
        assert_eq!(shows(&script), 1);
        systemd.lock().unwrap().unanswered.insert(unit.clone());
        assert_eq!(units.instance_peer(&key, &peer).await, Ok(()));
        assert_eq!(shows(&script), 1);
        // The binary is still looked at each time.
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(matches!(
            units.instance_peer(&key, &peer).await,
            Err(Refused::Not(_))
        ));
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Nothing said of it yet, and systemd does not answer: turned away
        // for now, not refused.
        let fresh = running(Arc::clone(&script), procs, dir.path());
        forget_calls(&script);
        match fresh.instance_peer(&key, &peer).await {
            Err(Refused::Unanswered(why)) => assert!(why.contains(&unit), "{why}"),
            other => panic!("expected no answer, got {other:?}"),
        }
        assert_eq!(shows(&script), 1);
        // What the last look found is used in place of asking.
        systemd.lock().unwrap().unanswered.clear();
        fresh
            .reconcile_with(&[want("telegram", "sales", "t")], &Renewed::default())
            .await;
        systemd.lock().unwrap().unanswered.insert(unit.clone());
        forget_calls(&script);
        assert_eq!(fresh.instance_peer(&key, &peer).await, Ok(()));
        assert_eq!(shows(&script), 0);
    }

    #[tokio::test]
    async fn a_file_that_cannot_be_written_is_tried_again_later_with_the_token_made_for_it() {
        let dir = tempfile::tempdir().unwrap();
        let tokens = Renewed::default();
        let systemd = Arc::new(Mutex::new(Systemd {
            installed: vec!["telegram".into()],
            binary: adapter_binary(dir.path()),
            ..Systemd::default()
        }));
        let script = scripted(Arc::clone(&systemd));
        let units = running(Arc::clone(&script), Arc::new(ProcFs), dir.path());
        let key = AccountKey::new("telegram", "sales");
        let unit = unit_name("telegram", "sales");
        // Where the kind's directory would be, something else: no file can
        // be written in it, as when /run is full.
        let channels = dir.path().join("run/channels");
        std::fs::create_dir_all(&channels).unwrap();
        std::fs::set_permissions(
            dir.path().join("run"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        std::fs::set_permissions(&channels, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(channels.join("telegram"), "").unwrap();
        async fn error(units: &Units, key: &AccountKey) -> String {
            units.views(&[(key.clone(), true)]).await[key]
                .error
                .clone()
                .unwrap_or_default()
        }
        async fn due(units: &Units, key: &AccountKey) {
            units
                .reconciling
                .lock()
                .await
                .retry
                .get_mut(key)
                .expect("to be tried again")
                .at = Instant::now();
        }

        units
            .reconcile_with(&[want("telegram", "sales", "shown-before")], &tokens)
            .await;
        assert_eq!(tokens.count(), 1);
        assert!(verbs(&script).is_empty(), "{:?}", verbs(&script));
        assert!(
            error(&units, &key)
                .await
                .contains("could not write its environment")
        );
        // Looked at again at once (the new token changed the chat apps):
        // not tried again yet, and no token made.
        units
            .reconcile_with(&[want("telegram", "sales", "renewed-1")], &tokens)
            .await;
        assert_eq!(tokens.count(), 1);
        assert!(
            error(&units, &key)
                .await
                .contains("could not write its environment")
        );
        let first = units.reconciling.lock().await.retry[&key].wait;
        assert_eq!(first, RETRY_FIRST);

        // Its time come, it fails again: the token made is kept, the wait
        // is twice as long.
        due(&units, &key).await;
        units
            .reconcile_with(&[want("telegram", "sales", "renewed-1")], &tokens)
            .await;
        assert_eq!(tokens.count(), 1);
        assert_eq!(
            units.reconciling.lock().await.retry[&key].wait,
            RETRY_FIRST * 2
        );

        // Written at last: with the token made at first, and started.
        std::fs::remove_file(channels.join("telegram")).unwrap();
        due(&units, &key).await;
        units
            .reconcile_with(&[want("telegram", "sales", "renewed-1")], &tokens)
            .await;
        assert_eq!(tokens.count(), 1);
        assert_eq!(verbs(&script), [format!("start {unit}")]);
        assert!(
            std::fs::read_to_string(units.env_path(&key))
                .unwrap()
                .contains("LANTING_ADAPTER_TOKEN=\"renewed-1\"")
        );
        assert_eq!(error(&units, &key).await, "");
        let held = units.reconciling.lock().await;
        assert!(held.tokens.is_empty() && held.retry.is_empty());
    }

    #[tokio::test]
    async fn a_token_made_for_a_file_not_written_is_not_given_once_another_was_made() {
        let dir = tempfile::tempdir().unwrap();
        let tokens = Renewed::default();
        let systemd = Arc::new(Mutex::new(Systemd {
            installed: vec!["telegram".into()],
            binary: adapter_binary(dir.path()),
            ..Systemd::default()
        }));
        let script = scripted(Arc::clone(&systemd));
        let units = running(Arc::clone(&script), Arc::new(ProcFs), dir.path());
        let key = AccountKey::new("telegram", "sales");
        let channels = dir.path().join("run/channels");
        std::fs::create_dir_all(&channels).unwrap();
        std::fs::set_permissions(
            dir.path().join("run"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        std::fs::set_permissions(&channels, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(channels.join("telegram"), "").unwrap();
        units
            .reconcile_with(&[want("telegram", "sales", "shown-before")], &tokens)
            .await;
        assert_eq!(tokens.count(), 1);

        // Made anew from the dashboard since (and shown): the token kept is
        // not the chat app's any more, so one is made again as it is written.
        std::fs::remove_file(channels.join("telegram")).unwrap();
        units.reconciling.lock().await.retry.clear();
        units
            .reconcile_with(&[want("telegram", "sales", "regenerated")], &tokens)
            .await;
        assert_eq!(tokens.count(), 2);
        assert!(
            std::fs::read_to_string(units.env_path(&key))
                .unwrap()
                .contains("LANTING_ADAPTER_TOKEN=\"renewed-2\"")
        );
    }

    #[tokio::test]
    async fn an_instance_whose_binary_is_no_longer_root_s_alone_is_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let tokens = Renewed::default();
        let binary = adapter_binary(dir.path());
        let systemd = Arc::new(Mutex::new(Systemd {
            installed: vec!["telegram".into()],
            binary: binary.clone(),
            ..Systemd::default()
        }));
        let script = scripted(Arc::clone(&systemd));
        let units = running(Arc::clone(&script), Arc::new(ProcFs), dir.path());
        let key = AccountKey::new("telegram", "sales");
        let unit = unit_name("telegram", "sales");
        units
            .reconcile_with(&[want("telegram", "sales", "t")], &tokens)
            .await;
        assert!(units.env_path(&key).exists());

        assert_eq!(tokens.count(), 1);

        // Anyone may change it now: systemd would run what they put there.
        // Stopped, and the token it had made anew, as what ran as it could
        // have kept it; nothing gets in for the chat app meanwhile.
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o777)).unwrap();
        forget_calls(&script);
        units
            .reconcile_with(&[want("telegram", "sales", "renewed-1")], &tokens)
            .await;
        assert_eq!(verbs(&script), [format!("stop {unit}")]);
        assert!(!units.env_path(&key).exists());
        assert_eq!(systemd.lock().unwrap().units[&unit].0, "inactive");
        assert_eq!(tokens.count(), 2);
        assert!(units.runs(&key), "nothing else gets in in its place");
        // Looked at again (the new token changed the chat apps): no token
        // made again.
        units
            .reconcile_with(&[want("telegram", "sales", "renewed-2")], &tokens)
            .await;
        assert_eq!(tokens.count(), 2);
        assert!(units.runs(&key));

        // Its binary gone: the same.
        std::fs::remove_file(&binary).unwrap();
        units
            .reconcile_with(&[want("telegram", "sales", "renewed-2")], &tokens)
            .await;
        assert_eq!(tokens.count(), 2);
        assert!(units.runs(&key));

        // Mended: taken on again, with a token made anew.
        adapter_binary(dir.path());
        units
            .reconcile_with(&[want("telegram", "sales", "renewed-2")], &tokens)
            .await;
        assert!(units.env_path(&key).exists());
        assert_eq!(tokens.count(), 3);

        // Its template gone: nothing to stop, nothing kept, the token made
        // anew; and as the kind is not installed, the gateway does not run
        // it.
        systemd.lock().unwrap().installed.clear();
        systemd
            .lock()
            .unwrap()
            .units
            .insert(unit.clone(), ("inactive".into(), 2));
        forget_calls(&script);
        units
            .reconcile_with(&[want("telegram", "sales", "renewed-3")], &tokens)
            .await;
        assert!(verbs(&script).is_empty(), "{:?}", verbs(&script));
        assert!(!units.env_path(&key).exists());
        assert_eq!(tokens.count(), 4);
        assert!(!units.runs(&key));
    }

    #[tokio::test]
    async fn a_unit_systemd_says_nothing_of_keeps_the_others_going() {
        let dir = tempfile::tempdir().unwrap();
        let tokens = Renewed::default();
        let systemd = Arc::new(Mutex::new(Systemd {
            installed: vec!["telegram".into()],
            binary: adapter_binary(dir.path()),
            ..Systemd::default()
        }));
        let script = scripted(Arc::clone(&systemd));
        let units = running(Arc::clone(&script), Arc::new(ProcFs), dir.path());
        let (a, b) = (unit_name("telegram", "a"), unit_name("telegram", "b"));
        units
            .reconcile_with(
                &[want("telegram", "a", "t"), want("telegram", "b", "t")],
                &tokens,
            )
            .await;
        assert_eq!(verbs(&script), [format!("start {a}"), format!("start {b}")]);

        // systemd says nothing of `a` (asked with others, and alone): `b`,
        // paused, is stopped all the same; `a` is left as it is.
        systemd.lock().unwrap().unanswered.insert(a.clone());
        forget_calls(&script);
        units
            .reconcile_with(&[want("telegram", "a", "renewed-1")], &tokens)
            .await;
        assert_eq!(verbs(&script), [format!("stop {b}")]);
        assert!(!units.env_path(&AccountKey::new("telegram", "b")).exists());
        let views = units
            .views(&[(AccountKey::new("telegram", "a"), true)])
            .await;
        assert_eq!(
            views[&AccountKey::new("telegram", "a")].error.as_deref(),
            Some(format!("systemd did not say how {a} is").as_str())
        );

        // An id whose unit name is longer than systemd takes is said so, and
        // asks systemd nothing.
        let long = format!("a{}", "-".repeat(63));
        assert!(unit_name("telegram", &long).len() > UNIT_NAME_MAX);
        forget_calls(&script);
        units
            .reconcile_with(&[want("telegram", &long, "t")], &tokens)
            .await;
        let calls = script.calls.lock().unwrap().clone();
        assert!(
            calls
                .iter()
                .all(|(_, args)| !args.iter().any(|a| a.contains("x2d"))),
            "{calls:?}"
        );
    }

    #[tokio::test]
    async fn the_socket_is_made_anew_where_anyone_may_connect() {
        let dir = tempfile::tempdir().unwrap();
        let units = running(Arc::new(Script::default()), Arc::new(ProcFs), dir.path());
        let first = units.listen().expect("listen");
        drop(first);
        // A socket left by an earlier gateway is replaced.
        let listener = units.listen().expect("listen again");
        let mode = std::fs::metadata(units.socket()).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o666);
        assert_eq!(
            std::fs::metadata(dir.path().join("run")).unwrap().mode() & 0o7777,
            0o755
        );
        let connected = tokio::net::UnixStream::connect(units.socket())
            .await
            .unwrap();
        let (accepted, _) = listener.accept().await.unwrap();
        assert_eq!(Peer::of(&accepted).uid, me());
        drop(connected);
        // Something else there is not removed.
        drop(listener);
        std::fs::remove_file(units.socket()).unwrap();
        std::fs::write(units.socket(), "x").unwrap();
        assert!(units.listen().is_err());
        assert_eq!(std::fs::read_to_string(units.socket()).unwrap(), "x");
    }
}
