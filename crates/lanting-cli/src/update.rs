//! `lanting update` (issue #236): install a release of Lanting over this one.
//!
//! It downloads the release's archive for this machine and its checksum
//! (which, from the same release, shows the download is whole, not who made
//! it), backs up the installation, puts each binary in place of the one
//! beside this `lanting` (keeping the old one as `<name>.old`), restarts the
//! gateway through systemd and waits for it to answer as the new release.
//! A gateway that does not is given back its old binaries.
//!
//! Only a gateway that runs as the systemd unit `lanting` is restarted: one
//! that runs otherwise is not touched (stop it first), and with none
//! running the binaries are only put in place.
//!
//! Then (issue #312) each channel adapter on the machine, as listed in
//! [`COMPONENTS`] or found by its systemd unit, is given its own latest
//! release the same way: checked, put in place with the old binary kept,
//! its units restarted and watched, and its old binary put back alone when
//! they do not come up. Packs are reported, not updated: those `lanting
//! pack` installed with whether a newer release is out (`lanting pack
//! update` installs it), and those found otherwise.

use std::ffi::OsString;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow, bail};
use lanting_core::release;
use lanting_core::upgrade::{ComponentStatus as Status, StepId};

use crate::download::{Github, check_sha256, client, exists, fetch, latest, releases};
use crate::lock::Lock;
use crate::{paths, progress};

/// The binaries a release must bring; others it brings named `lanting*` are
/// installed too.
pub const BINARIES: [&str; 4] = [
    "lanting",
    "lanting-gateway",
    "lanting-runtime",
    "lanting-init",
];

/// The systemd unit the gateway runs as.
pub(crate) const UNIT: &str = "lanting";

/// How long the restarted gateway may take to answer as the new release
/// while systemd still runs it (migrating a large database takes a while).
const START_WITHIN: Duration = Duration::from_secs(600);

/// Bytes of an archive the command takes.
const MAX_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;

/// Bytes of a release's checksum file the command takes.
const MAX_SUMS_BYTES: u64 = 64 * 1024;

/// Bytes of one binary the command takes from an archive.
const MAX_BINARY_BYTES: u64 = 512 * 1024 * 1024;

/// The channel adapters and packs on this machine, kept by `lanting update`
/// and by their setup.
pub(crate) const COMPONENTS: &str = "/etc/lanting/components.toml";

/// Where unit files are looked for, in the order systemd prefers them.
pub(crate) const UNIT_DIRS: [&str; 3] = [
    "/etc/systemd/system",
    "/usr/local/lib/systemd/system",
    "/lib/systemd/system",
];

/// Where packs install themselves, one directory each.
pub(crate) const PACKS: &str = "/opt/lanting";

/// The channel adapters whose repository is known, by their binary's name
/// (the repository's name under amplimit).
const ADAPTERS: [&str; 3] = [
    "lanting-channel-telegram",
    "lanting-channel-discord",
    "lanting-channel-lark",
];

/// Packs that install no directory of their own name: theirs, and the
/// directory under [`PACKS`] that shows one is installed.
const KNOWN_PACKS: [(&str, &str); 2] = [
    ("lanting-pack-browser", "playwright-cli"),
    ("lanting-pack-video", "ffmpeg"),
];

/// What an adapter logs when it has connected to the gateway.
pub(crate) const CONNECTED: &str = "lanting WS connected";

/// The words with which a release's notes say what it needs, as in
/// `Requires Lanting >= 0.2.12` (the form the releases write), read in lower
/// case; the Chinese ones are looked for in the text.
const REQUIREMENT_WORDS: [&str; 9] = [
    "require",
    "requires",
    "required",
    "requirement",
    "requirements",
    "need",
    "needs",
    "needed",
    "minimum",
];
const REQUIREMENT_WORDS_ZH: [&str; 2] = ["需要", "要求"];

/// Words that, just before a requirement word, say it is not one (`longer`
/// as in `no longer requires`).
const NEGATIONS: [&str; 8] = [
    "not", "no", "never", "longer", "doesn't", "don't", "isn't", "aren't",
];

/// What may stand between `Lanting` and the version it asks for; `>` asks for
/// a newer one than that.
const BEFORE_VERSION: [&str; 13] = [
    "gateway", "versions", "version", "版本", "at least", "between", ">=", "=>", "==", ">", "=",
    "~", "^",
];

/// Where the adapters' releases install their binary. One found elsewhere
/// was put there otherwise (built from source, a package): it is updated
/// only when [`COMPONENTS`] lists it.
const RELEASE_DIR: &str = "/usr/local/bin";

/// How long a restarted adapter is watched: it must stay active for
/// `settle`, and, if the one before it had connected to the gateway, have
/// connected within `within`. Up to `restarts` times, a run that ended as
/// the adapter asks to be started again ([`TEMPFAIL`]), or that someone
/// else restarted, is not taken for a failure: the next run is watched.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Watch {
    pub(crate) settle: Duration,
    pub(crate) within: Duration,
    pub(crate) poll: Duration,
    pub(crate) restarts: u32,
}

pub(crate) const WATCH: Watch = Watch {
    settle: Duration::from_secs(5),
    within: Duration::from_secs(60),
    poll: Duration::from_secs(1),
    restarts: 0,
};

/// The exit status with which a managed adapter asks to be started again
/// (`EX_TEMPFAIL`): a secret it was sent changed, and it cannot apply it in
/// place.
pub(crate) const TEMPFAIL: i32 = 75;

/// Whether `name` is one of the release's binaries: `lanting` or `lanting-…`.
fn a_binary(name: &str) -> bool {
    name == "lanting"
        || name.strip_prefix("lanting-").is_some_and(|rest| {
            !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

/// Unpack the release's binaries from `archive` (a `.tar.gz`) into `to`:
/// regular files named as [`a_binary`] or as one of `required`, by their
/// base name, at most [`MAX_BINARY_BYTES`] each. Their names, sorted; an
/// error when one of `required` is missing.
pub(crate) fn unpack(archive: &[u8], to: &Path, required: &[&str]) -> anyhow::Result<Vec<String>> {
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(archive));
    let mut names = Vec::new();
    for entry in tar.entries().context("reading the archive")? {
        let entry = entry.context("reading the archive")?;
        let path = entry.path().context("reading the archive")?.into_owned();
        let Some(name) = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string)
        else {
            continue;
        };
        let wanted = a_binary(&name) || required.contains(&name.as_str());
        if !wanted || !entry.header().entry_type().is_file() {
            continue;
        }
        if entry.header().size().unwrap_or(u64::MAX) > MAX_BINARY_BYTES {
            bail!("{name} in the archive is larger than a binary of Lanting can be");
        }
        let mut body = Vec::new();
        entry
            .take(MAX_BINARY_BYTES + 1)
            .read_to_end(&mut body)
            .with_context(|| format!("reading {name} from the archive"))?;
        if body.len() as u64 > MAX_BINARY_BYTES {
            bail!("{name} in the archive is larger than a binary of Lanting can be");
        }
        std::fs::write(to.join(&name), body).with_context(|| format!("unpacking {name}"))?;
        if !names.contains(&name) {
            names.push(name);
        }
    }
    for name in required {
        if !names.iter().any(|n| n == name) {
            bail!("the archive has no {name}");
        }
    }
    // The gateway last: the running one starts agents from the others.
    names.sort_by_key(|n| (n == "lanting-gateway", n.clone()));
    Ok(names)
}

/// The file beside the binaries that the update lock is taken on. Not the
/// `.lanting-update.lock` of 0.4.1 and before, whose being there was the
/// lock and which those removed as they ended: a release of either kind
/// leaves the other's file alone.
pub(crate) const LOCK_FILE: &str = ".lanting-update.flock";

/// How long an update waits for the lock: another process may hold it a
/// moment only, to see whether an update runs.
pub(crate) const LOCK_WAIT: Duration = Duration::from_secs(2);

/// The lock an update holds on `dir`: [`Lock`] on its [`LOCK_FILE`].
#[derive(Debug)]
struct Updating {
    /// Held, not read: dropping it lets the lock go.
    _lock: Lock,
}

impl Updating {
    fn take(dir: &Path) -> anyhow::Result<Self> {
        Self::take_within(dir, LOCK_WAIT)
    }

    /// [`Self::take`], waiting up to `wait` for a lock held meanwhile.
    fn take_within(dir: &Path, wait: Duration) -> anyhow::Result<Self> {
        Ok(Self {
            _lock: Lock::take(&dir.join(LOCK_FILE), "lanting update", wait)?,
        })
    }
}

/// What [`swap`] did: the binaries it replaced (the old kept as
/// `<name>.old`) and those it added.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Swapped {
    replaced: Vec<String>,
    added: Vec<String>,
}

/// Put each of `names` from `from` in place of the one in `dir`, the old one
/// kept as `<name>.old`: linked there first, then replaced in one rename, so
/// it is never missing. A new binary is mode 755, or with `keep` (an
/// adapter's) has the old one's owner, mode and file capabilities. All or
/// none.
pub(crate) fn swap(
    dir: &Path,
    from: &Path,
    names: &[String],
    keep: bool,
) -> anyhow::Result<Swapped> {
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
    let mut done = Swapped::default();
    let result = (|| -> anyhow::Result<()> {
        for name in names {
            let fresh = dir.join(format!(".{name}.new"));
            let _ = std::fs::remove_file(&fresh);
            let mut out = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o755)
                .open(&fresh)
                .with_context(|| format!("writing {name} into {}", dir.display()))?;
            std::io::copy(&mut std::fs::File::open(from.join(name))?, &mut out)
                .with_context(|| format!("writing {name} into {}", dir.display()))?;
            drop(out);
            let current = dir.join(name);
            let was = std::fs::metadata(&current).ok().filter(|_| keep);
            if let Some(was) = &was {
                let made = std::fs::metadata(&fresh)?;
                if (made.uid(), made.gid()) != (was.uid(), was.gid()) {
                    std::os::unix::fs::chown(&fresh, Some(was.uid()), Some(was.gid()))
                        .with_context(|| format!("giving the new {name} the old one's owner"))?;
                }
            }
            let mode = was
                .as_ref()
                .map_or(0o755, |m| m.permissions().mode() & 0o777);
            std::fs::set_permissions(&fresh, std::fs::Permissions::from_mode(mode))?;
            if was.is_some() {
                copy_capabilities(&current, &fresh)
                    .with_context(|| format!("giving the new {name} the old one's capabilities"))?;
            }
            let old = dir.join(format!("{name}.old"));
            if current.exists() {
                let _ = std::fs::remove_file(&old);
                std::fs::hard_link(&current, &old)
                    .with_context(|| format!("keeping the old {name}"))?;
                std::fs::rename(&fresh, &current)
                    .with_context(|| format!("putting {name} in place"))?;
                done.replaced.push(name.clone());
            } else {
                std::fs::rename(&fresh, &current)
                    .with_context(|| format!("putting {name} in place"))?;
                done.added.push(name.clone());
            }
        }
        Ok(())
    })();
    if let Err(e) = result {
        let _ = restore(dir, &done);
        for name in names {
            let _ = std::fs::remove_file(dir.join(format!(".{name}.new")));
        }
        return Err(e);
    }
    Ok(done)
}

/// Give `to` the file capabilities (`security.capability`) `from` has.
#[cfg(target_os = "linux")]
fn copy_capabilities(from: &Path, to: &Path) -> anyhow::Result<()> {
    use std::os::unix::ffi::OsStrExt as _;
    let name = c"security.capability";
    let from = std::ffi::CString::new(from.as_os_str().as_bytes())?;
    let to = std::ffi::CString::new(to.as_os_str().as_bytes())?;
    let mut value = [0u8; 256];
    // SAFETY: both strings are NUL-terminated and `value` is as long as said.
    let len = unsafe {
        libc::getxattr(
            from.as_ptr(),
            name.as_ptr(),
            value.as_mut_ptr().cast(),
            value.len(),
        )
    };
    if len < 0 {
        let e = std::io::Error::last_os_error();
        return match e.raw_os_error() {
            Some(libc::ENODATA | libc::ENOTSUP) => Ok(()),
            _ => Err(e.into()),
        };
    }
    // SAFETY: as above; `len` bytes of `value` were written.
    let set = unsafe {
        libc::setxattr(
            to.as_ptr(),
            name.as_ptr(),
            value.as_ptr().cast(),
            len as usize,
            0,
        )
    };
    if set != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn copy_capabilities(_from: &Path, _to: &Path) -> anyhow::Result<()> {
    Ok(())
}

/// Undo [`swap`] in `dir`: the binaries it replaced get their old ones
/// back, and those it added are removed. Every one is tried; the errors
/// together.
pub(crate) fn restore(dir: &Path, swapped: &Swapped) -> anyhow::Result<()> {
    let mut failed = Vec::new();
    for name in &swapped.replaced {
        if let Err(e) = std::fs::rename(dir.join(format!("{name}.old")), dir.join(name)) {
            failed.push(format!("the old {name}: {e}"));
        }
    }
    for name in &swapped.added {
        if let Err(e) = std::fs::remove_file(dir.join(name))
            && e.kind() != std::io::ErrorKind::NotFound
        {
            failed.push(format!("the new {name}: {e}"));
        }
    }
    if failed.is_empty() {
        Ok(())
    } else {
        bail!("could not put back {}", failed.join("; "))
    }
}

fn systemctl(args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("systemctl")
        .args(args)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Whether the unit's `state` is one the gateway runs, or is starting, in.
pub(crate) fn unit_up(state: &str) -> bool {
    matches!(state, "active" | "activating" | "reloading")
}

/// The process of the gateway that runs as the systemd unit, if one does;
/// an error while it is starting or stopping, to try again then.
fn unit_gateway() -> anyhow::Result<Option<u32>> {
    let shown =
        systemctl(&["show", "-p", "ActiveState", "-p", "MainPID", UNIT]).unwrap_or_default();
    let (state, pid) = (field(&shown, "ActiveState"), field(&shown, "MainPID"));
    if state == "active" {
        return Ok(pid.parse().ok().filter(|pid| *pid > 0));
    }
    if unit_up(&state) || state == "deactivating" {
        bail!(
            "the gateway's unit {UNIT} is {state}: run lanting update once it runs or is stopped"
        );
    }
    Ok(None)
}

/// A `lanting-gateway` process that runs on this host, however it was started.
fn gateway_process() -> Option<u32> {
    std::fs::read_dir("/proc")
        .ok()?
        .flatten()
        .find_map(|entry| {
            let pid: u32 = entry.file_name().to_str()?.parse().ok()?;
            let comm = std::fs::read_to_string(entry.path().join("comm")).ok()?;
            (comm.trim() == "lanting-gateway").then_some(pid)
        })
}

/// `LANTING_CONFIG` and `HOME` in `raw`, a process's `environ`.
fn environment_in(raw: &[u8]) -> (Option<OsString>, Option<OsString>) {
    use std::os::unix::ffi::OsStrExt as _;
    let mut config = None;
    let mut home = None;
    for pair in raw.split(|b| *b == 0) {
        if let Some(value) = pair.strip_prefix(b"LANTING_CONFIG=") {
            config = Some(std::ffi::OsStr::from_bytes(value).to_os_string());
        } else if let Some(value) = pair.strip_prefix(b"HOME=") {
            home = Some(std::ffi::OsStr::from_bytes(value).to_os_string());
        }
    }
    (config, home)
}

/// `LANTING_CONFIG` and `HOME` of process `pid`, as it runs.
fn environment_of(pid: u32) -> anyhow::Result<(Option<OsString>, Option<OsString>)> {
    let raw = std::fs::read(format!("/proc/{pid}/environ")).with_context(|| {
        format!("reading the gateway's environment (pid {pid}): run it as root")
    })?;
    Ok(environment_in(&raw))
}

/// The value of `key` in `systemctl show` output `shown`.
fn field(shown: &str, key: &str) -> String {
    shown
        .lines()
        .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
        .unwrap_or_default()
        .to_string()
}

/// `(ActiveState, NRestarts)` in `systemctl show` output `shown`.
fn parse_unit_state(shown: &str) -> (String, u64) {
    (
        field(shown, "ActiveState"),
        field(shown, "NRestarts").parse().unwrap_or(0),
    )
}

/// `(ActiveState, NRestarts)` of `unit`.
fn unit_state(unit: &str) -> (String, u64) {
    parse_unit_state(
        &systemctl(&["show", "-p", "ActiveState", "-p", "NRestarts", unit]).unwrap_or_default(),
    )
}

/// Restart `unit`; how many times systemd had restarted it before.
fn restart_unit(unit: &str) -> anyhow::Result<u64> {
    // A start that failed before can leave the unit failed, or past
    // systemd's start limit: cleared first.
    let _ = systemctl(&["reset-failed", unit]);
    let (_, restarts) = unit_state(unit);
    let status = std::process::Command::new("systemctl")
        .args(["restart", unit])
        .status()
        .with_context(|| format!("running systemctl restart {unit}"))?;
    if !status.success() {
        bail!("systemctl restart {unit} failed");
    }
    Ok(restarts)
}

/// The version the gateway at `listen` answers as, if it answers.
async fn answering(http: &reqwest::Client, listen: &str) -> Option<String> {
    let response = http
        .get(format!("http://{listen}/auth/info"))
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let info: serde_json::Value = response.json().await.ok()?;
    info.get("version")?.as_str().map(str::to_string)
}

/// Whether the gateway answers as `version` before systemd gives it up
/// (it fails, or restarts it after `restarts`) or [`START_WITHIN`] passes.
async fn comes_up_as(listen: &str, version: &str, restarts: u64) -> anyhow::Result<bool> {
    let http = reqwest::Client::builder()
        .no_proxy()
        .build()
        .context("building the HTTP client")?;
    let wanted = release::parse_version(version);
    let started = Instant::now();
    let mut said = Instant::now();
    while started.elapsed() < START_WITHIN {
        if answering(&http, listen)
            .await
            .as_deref()
            .and_then(release::parse_version)
            == wanted
        {
            return Ok(true);
        }
        let (state, now) = unit_state(UNIT);
        // Failed, stopped, or restarted by systemd: not coming up.
        if (!state.is_empty() && !unit_up(&state)) || now > restarts {
            return Ok(false);
        }
        if said.elapsed() > Duration::from_secs(15) {
            progress::say(format!(
                "  still starting ({state}); a database being migrated takes a while…"
            ));
            said = Instant::now();
        }
        progress::beat();
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    Ok(false)
}

/// The directory of this `lanting`, where the gateway's binaries are put.
pub(crate) fn install_dir() -> anyhow::Result<PathBuf> {
    Ok(std::env::current_exe()
        .context("finding this lanting")?
        .canonicalize()
        .context("finding this lanting")?
        .parent()
        .ok_or_else(|| anyhow!("this lanting is in no directory"))?
        .to_path_buf())
}

/// One line of the report: a component, the version it was, the release
/// looked at, what became of it and what was done.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Row {
    pub(crate) name: String,
    pub(crate) from: String,
    pub(crate) to: String,
    pub(crate) status: Status,
    pub(crate) result: String,
}

/// The format of what `lanting update --check --json` prints.
const CHECK_FORMAT: u32 = 1;

/// `-`, which the table shows for nothing, as null.
fn or_null(value: &str) -> Option<&str> {
    (value != "-").then_some(value)
}

/// What `lanting update --check --json` prints: its format, the gateway's
/// version, the release looked at as its tag (`v0.4.2`), whether that is
/// newer and the gateway's status, then every row of the table, which
/// starts with the gateway's.
fn checked_json(rows: &[Row]) -> anyhow::Result<String> {
    let gateway = rows.first().context("no gateway row")?;
    let components: Vec<serde_json::Value> = rows
        .iter()
        .map(|row| {
            serde_json::json!({
                "component": row.name,
                "installed": or_null(&row.from),
                "latest": or_null(&row.to),
                "status": row.status,
                "result": row.result,
                "failed": row.failed(),
            })
        })
        .collect();
    Ok(serde_json::json!({
        "format": CHECK_FORMAT,
        "gateway": {
            "installed": or_null(&gateway.from),
            "latest": or_null(&gateway.to),
            "newer": release::newer(&gateway.to, &gateway.from),
            "status": gateway.status,
        },
        "components": components,
    })
    .to_string())
}

impl Row {
    pub(crate) fn new(name: &str, from: &str, to: &str, status: Status, result: &str) -> Self {
        Self {
            name: name.to_string(),
            from: from.to_string(),
            to: to.to_string(),
            status,
            result: result.to_string(),
        }
    }

    fn failed(&self) -> bool {
        self.status == Status::Failed
    }

    /// This row as the state of a run has it.
    fn component(&self) -> lanting_core::upgrade::Component {
        lanting_core::upgrade::Component {
            component: self.name.clone(),
            from: or_null(&self.from).map(str::to_string),
            to: or_null(&self.to).map(str::to_string),
            status: self.status,
            result: self.result.clone(),
        }
    }

    /// This row, become `status` with `result`.
    pub(crate) fn now(mut self, status: Status, result: impl Into<String>) -> Self {
        self.status = status;
        self.result = result.into();
        self
    }
}

/// The gateway after its step: its line of the report, the version it
/// runs now (with `--check`, the one it would), the address it answers
/// at, and the update's lock, held for the adapters.
#[derive(Debug)]
struct Gateway {
    row: Row,
    now: String,
    listen: String,
    updating: Option<Updating>,
}

impl Gateway {
    /// This, holding the update's lock `updating`.
    fn holding(mut self, updating: Option<Updating>) -> Self {
        self.updating = updating;
        self
    }
}

/// What [`run`] is asked to do.
#[derive(Debug, Clone, Default)]
struct Asked {
    /// The gateway's release to install; the latest when `None`.
    version: Option<String>,
    /// Only say which releases are out.
    check: bool,
    /// With `check`, say it as JSON alone.
    json: bool,
    backup: bool,
    downgrade: bool,
    /// Check there is room on disk before anything is changed.
    space_check: bool,
    /// Started from the dashboard: only a newer release, backed up first
    /// into the `HOME` of the gateway's service, and nothing done unless
    /// `update_from_dashboard` lets it.
    dashboard: bool,
}

/// The gateway as the systemd unit runs it (with none, as this process's
/// environment says it would run): its process, its `HOME`, where its files
/// are and its settings.
#[derive(Debug)]
struct Service {
    pid: Option<u32>,
    home: Option<OsString>,
    install: crate::backup::Install,
    cfg: paths::CliConfig,
}

impl Service {
    fn read() -> anyhow::Result<Self> {
        let pid = unit_gateway()?;
        let (config, home) = match pid {
            Some(pid) => environment_of(pid)?,
            None => (std::env::var_os("LANTING_CONFIG"), std::env::var_os("HOME")),
        };
        let install = crate::backup::Install::in_env(config.as_deref(), home.as_deref())?;
        let cfg = if install.config.exists() {
            let text = std::fs::read_to_string(&install.config)
                .with_context(|| format!("reading {}", install.config.display()))?;
            toml::from_str(&text)
                .with_context(|| format!("parsing {}", install.config.display()))?
        } else {
            paths::CliConfig::default()
        };
        Ok(Self {
            pid,
            home,
            install,
            cfg,
        })
    }

    /// [`dashboard_home`] of this gateway.
    fn dashboard_home(&self) -> anyhow::Result<PathBuf> {
        dashboard_home(
            self.cfg.update_from_dashboard != Some(false),
            &self.install.config,
            self.pid,
            self.home.as_deref(),
        )
    }

    /// Where the state of a run from the dashboard is kept: in the gateway's
    /// data directory, beside its database.
    fn state_path(&self) -> anyhow::Result<PathBuf> {
        let data = self
            .install
            .db
            .parent()
            .filter(|d| !d.as_os_str().is_empty())
            .context("the gateway's database path names no directory")?;
        Ok(lanting_core::upgrade::state_path(data))
    }

    /// The version the gateway answers as at `listen`; this lanting's when
    /// none runs as the unit.
    async fn current(&self, listen: &str) -> anyhow::Result<String> {
        if self.pid.is_none() {
            return Ok(env!("CARGO_PKG_VERSION").to_string());
        }
        let probe = reqwest::Client::builder().no_proxy().build()?;
        answering(&probe, listen).await.ok_or_else(|| {
            anyhow!("the gateway does not answer at {listen}: run lanting update once it does")
        })
    }
}

/// The database of the gateway as the systemd unit runs it (with none, as
/// this process's environment says it would run).
pub(crate) fn gateway_db() -> anyhow::Result<PathBuf> {
    Ok(Service::read()?.install.db)
}

/// Where a run from the dashboard backs up to, the `HOME` of the gateway's
/// service, if the dashboard may start one: not when `allowed` is false
/// (`update_from_dashboard = false` in `config`), nor unless the gateway
/// runs as the unit (`pid`) with a `HOME` (`home`) to read.
fn dashboard_home(
    allowed: bool,
    config: &Path,
    pid: Option<u32>,
    home: Option<&std::ffi::OsStr>,
) -> anyhow::Result<PathBuf> {
    if !allowed {
        bail!(
            "update_from_dashboard = false in {}: update on the server, with `sudo lanting \
             update`",
            config.display()
        );
    }
    if pid.is_none() {
        bail!("the gateway does not run as the systemd unit {UNIT}, in whose HOME backups go");
    }
    match home {
        Some(home) if !home.is_empty() => Ok(PathBuf::from(home)),
        _ => bail!("the gateway's unit {UNIT} sets no HOME, where backups go"),
    }
}

/// Whether the dashboard installs release `tag` over a gateway that runs
/// `current`: only a newer one; `false` when that one runs already. Both
/// must read as versions.
fn dashboard_installs(current: &str, tag: &str) -> anyhow::Result<bool> {
    let (Some(now), Some(asked)) = (release::parse_version(current), release::parse_version(tag))
    else {
        bail!(
            "cannot tell {tag} from the gateway's {current}: the dashboard installs only a \
             newer release"
        );
    };
    if asked < now {
        bail!("{tag} is older than {current}: the dashboard installs no older release");
    }
    Ok(asked > now)
}

/// End a run from the dashboard as `result` says: `end` writes it while
/// `updating` is held, so whoever finds the lock let go finds the end
/// written; then the lock goes.
fn end_holding(
    updating: Updating,
    result: anyhow::Result<()>,
    end: impl FnOnce(&anyhow::Result<()>),
) -> anyhow::Result<()> {
    end(&result);
    drop(updating);
    result
}

/// Start run `started` from the dashboard, doing `op`: as root, holding the
/// update's lock, with its state written; and the gateway it runs on. What
/// goes wrong before the state is written is only said: with the lock held
/// by another run, writing it would put this run's in the place of that
/// one's.
fn begin_from_dashboard(
    started: &progress::Started,
    op: lanting_core::upgrade::Op,
) -> anyhow::Result<(Updating, Service)> {
    // SAFETY: geteuid has no preconditions and cannot fail.
    if unsafe { libc::geteuid() } != 0 {
        bail!("--from-dashboard runs as root");
    }
    let updating = Updating::take(&install_dir()?)?;
    let service = Service::read()?;
    progress::begin(&service.state_path()?, started, op)?;
    Ok((updating, service))
}

/// `lanting update`: install release `version` of the gateway (the latest
/// when `None`), then, unless `only_gateway`, the latest release of each
/// channel adapter; with `check` only say which are out, with `json` as
/// [`checked_json`] alone. With `backup`, the installation is backed up
/// first: the new gateway migrates its databases, which the old binaries
/// put back may not open. A release older than the gateway's needs
/// `downgrade`. Started from the dashboard as `dashboard`, it backs up
/// always, installs only a newer release, and writes its state as it goes
/// ([`progress`]).
pub async fn run(
    version: Option<String>,
    check: bool,
    json: bool,
    backup: bool,
    downgrade: bool,
    space_check: bool,
    only_gateway: bool,
    dashboard: Option<progress::Started>,
) -> anyhow::Result<()> {
    let asked = Asked {
        version,
        check,
        json: check && json,
        backup,
        downgrade,
        space_check,
        dashboard: false,
    };
    let Some(started) = dashboard else {
        return run_asked(&asked, only_gateway, None).await;
    };
    let (updating, _) = begin_from_dashboard(&started, lanting_core::upgrade::Op::Update)?;
    let asked = Asked {
        check: false,
        json: false,
        backup: true,
        downgrade: false,
        space_check: true,
        dashboard: true,
        ..asked
    };
    let result = run_asked(&asked, only_gateway, Some(&updating)).await;
    end_holding(updating, result, progress::finish)
}

/// [`run`] as `asked`; `held` is the update's lock when it was taken
/// already, and held until whoever took it lets it go.
async fn run_asked(
    asked: &Asked,
    only_gateway: bool,
    held: Option<&Updating>,
) -> anyhow::Result<()> {
    let (check, json) = (asked.check, asked.json);
    // Found before the gateway's step: once this binary is replaced, the
    // path of the running one is gone.
    let dir = install_dir()?;
    let http = client()?;
    let releases = releases();
    // The adapters' list is read first: a bad one stops the update before
    // the gateway's.
    let gathered = if only_gateway {
        None
    } else {
        let unit_dirs: Vec<&Path> = UNIT_DIRS.iter().map(Path::new).collect();
        Some(gather(
            Path::new(COMPONENTS),
            &unit_dirs,
            Path::new(PACKS),
            &System,
            check,
        )?)
    };
    let gateway = gateway(&http, &releases, asked, held.is_some()).await;
    let Some(gathered) = gathered else {
        let gateway = gateway?;
        progress::update(|state| state.components = vec![gateway.row.component()]);
        if json {
            println!("{}", checked_json(&[gateway.row])?);
        }
        return Ok(());
    };
    let gateway = gateway.inspect_err(|_| {
        progress::warn("The channel adapters were not updated, as the gateway was not.");
    })?;
    // One update at a time: the lock held already, the gateway's, or one
    // taken now.
    let _updating = match gateway.updating {
        Some(lock) => Some(lock),
        None if check || held.is_some() => None,
        None => Some(Updating::take(&dir)?),
    };
    let probe = reqwest::Client::builder().no_proxy().build()?;
    let gateway_up = !check && answering(&probe, &gateway.listen).await.is_some();
    if !check {
        progress::step(StepId::Adapters);
    }
    let channels = crate::channel::Machine::system(dir.clone());
    // The binaries put in place are a release's whose template may be
    // another: the `lanting` among them writes it.
    let templates_done = !check
        && matches!(gateway.row.status, Status::Updated | Status::Installed)
        && !channels.installed().is_empty();
    if templates_done {
        crate::channel::refresh_by(&dir.join("lanting"));
    }
    let packs = crate::pack::installed(&crate::pack::Machine::system(), &http, &releases)
        .await
        .unwrap_or_else(|e| {
            progress::warn(format!("The installed packs were not read: {e:#}"));
            Vec::new()
        });
    let mut rows = vec![gateway.row];
    rows.extend(
        update_components(
            &http,
            &releases,
            gathered,
            &gateway.now,
            gateway_up,
            check,
            &System,
            WATCH,
            &packs,
            &channels,
            templates_done,
        )
        .await,
    );
    progress::update(|state| state.components = rows.iter().map(Row::component).collect());
    if json {
        println!("{}", checked_json(&rows)?);
        return Ok(());
    }
    let head = if check {
        ["component", "installed", "latest", "result"]
    } else {
        ["component", "from", "to", "result"]
    };
    println!();
    print!("{}", table(head, &rows));
    let failed: Vec<&str> = rows
        .iter()
        .filter(|r| r.failed())
        .map(|r| r.name.as_str())
        .collect();
    if !check && !failed.is_empty() {
        bail!("not updated: {}", failed.join(", "));
    }
    Ok(())
}

/// The gateway's step of [`run`], as `asked`; `held` when the update's lock
/// was taken already, else it is taken here and returned with the gateway.
async fn gateway(
    http: &reqwest::Client,
    releases: &Github,
    asked: &Asked,
    held: bool,
) -> anyhow::Result<Gateway> {
    // One update at a time: each would undo the other's files. What is read
    // of the gateway below is read once it is held, so it stays so.
    let updating = if held || asked.check {
        None
    } else {
        Some(Updating::take(&install_dir()?)?)
    };
    let service = Service::read()?;
    // The dashboard backs up into the service's HOME: there must be one.
    let home_for_dashboard = if asked.dashboard {
        Some(service.dashboard_home()?)
    } else {
        None
    };
    let pid = service.pid;
    let listen = paths::listen_addr(&service.cfg);
    let current = service.current(&listen).await?;

    let tag = match &asked.version {
        Some(tag) => {
            let tag = if tag.starts_with('v') {
                tag.clone()
            } else {
                format!("v{tag}")
            };
            if release::parse_version(&tag).is_none() {
                bail!("{tag} is not a release's version, such as v0.2.9");
            }
            Some(tag)
        }
        None => None,
    };
    let asked_for = tag.is_some();
    let tag = match tag {
        Some(tag) => tag,
        None => {
            latest(http, &releases.lanting_latest())
                .await?
                .ok_or_else(|| anyhow!("GitHub has no release of Lanting"))?
                .0
        }
    };
    progress::update(|state| {
        state.from = Some(current.clone());
        state.to = Some(tag.clone());
    });
    let stays = |status: Status, result: &str, now: &str| Gateway {
        row: Row::new("gateway", &current, &tag, status, result),
        now: now.to_string(),
        listen: listen.clone(),
        updating: None,
    };
    if asked.check {
        let (said, step) = if release::newer(&tag, &current) {
            (
                format!("{tag} is out (this is {current}): `lanting update` installs it."),
                stays(
                    Status::Newer,
                    "newer release out",
                    tag.trim_start_matches('v'),
                ),
            )
        } else if asked_for {
            (
                format!("{tag} is not newer than {current}."),
                stays(Status::Current, "current", &current),
            )
        } else {
            (
                format!("Lanting {current} is the latest release."),
                stays(Status::Current, "current", &current),
            )
        };
        if !asked.json {
            println!("{said}");
        }
        return Ok(step);
    }
    if asked.dashboard && !dashboard_installs(&current, &tag)? {
        progress::say_now(format!("Lanting {current} runs already."));
        return Ok(stays(Status::Current, "current", &current).holding(updating));
    }
    if !asked_for && !release::newer(&tag, &current) {
        progress::say(format!("Lanting {current} is the latest release."));
        return Ok(stays(Status::Current, "current", &current).holding(updating));
    }
    if release::newer(&current, &tag) && !asked.downgrade {
        bail!(
            "{tag} is older than {current}: its gateway cannot open databases a newer one \
             migrated (--allow-downgrade to try, with a backup to restore)"
        );
    }
    // Read before anything is downloaded, with --no-backup too: the new
    // gateway would refuse to start on it.
    let keep = crate::backup::kept(&service.cfg)?;
    if pid.is_none() {
        let other = gateway_process()
            .map(|pid| format!("pid {pid}"))
            .or_else(|| crate::gateway::running_gateway(&service.cfg));
        if let Some(holder) = other {
            bail!(
                "a gateway runs ({holder}), not as the systemd unit {UNIT}: stop it, run lanting \
                 update, then start it again"
            );
        }
    }

    let archive_name = release::archive_for(std::env::consts::ARCH).ok_or_else(|| {
        anyhow!(
            "there is no release of Lanting for {}",
            std::env::consts::ARCH
        )
    })?;
    let dir = install_dir()?;
    let backups = if !asked.backup {
        None
    } else if let Some(home) = home_for_dashboard {
        Some(home)
    } else {
        Some(
            service
                .home
                .as_deref()
                .map_or_else(|| dir.clone(), PathBuf::from),
        )
    };
    if asked.space_check {
        preflight(
            &service.install,
            backups.as_deref(),
            Some(&dir),
            !asked.dashboard,
        )?;
    }
    let stage = tempfile::Builder::new()
        .prefix("lanting-update-")
        .tempdir()
        .context("making a directory to unpack into")?;
    if tempfile::Builder::new()
        .prefix(".lanting-update-")
        .tempfile_in(&dir)
        .is_err()
    {
        bail!(
            "cannot write to {}: run it as root (sudo lanting update)",
            dir.display()
        );
    }

    progress::step(StepId::Download);
    progress::say_now(format!(
        "Downloading Lanting {tag} for {}…",
        std::env::consts::ARCH
    ));
    let url = format!("{}/{tag}/{archive_name}", releases.lanting_downloads());
    let archive = fetch(http, &url, MAX_ARCHIVE_BYTES, "an archive of Lanting").await?;
    let sums = fetch(
        http,
        &format!("{url}.sha256"),
        MAX_SUMS_BYTES,
        "a checksum file",
    )
    .await?;
    progress::step(StepId::Verify);
    check_sha256(&archive, &String::from_utf8_lossy(&sums))?;
    let names = unpack(&archive, stage.path(), &BINARIES)?;

    match backups {
        Some(backups) => {
            progress::step(StepId::Backup);
            let output = backups.join(format!(
                "lanting-backup-before-{tag}-{}.tar.gz",
                chrono::Utc::now().format("%Y%m%d-%H%M%S")
            ));
            let manifest = crate::backup::backup(&service.install, &output)
                .await
                .context(if asked.dashboard {
                    "backing up first"
                } else {
                    "backing up first (--no-backup skips it)"
                })?;
            let kind = lanting_core::backup::Kind::BeforeUpdate;
            backed_up(&output, &manifest, kind, Some(&tag), keep, false);
        }
        None => progress::skip(StepId::Backup, "--no-backup"),
    }
    progress::step(StepId::Install);
    let swapped = swap(&dir, stage.path(), &names, false)?;
    progress::say_now(format!(
        "Installed {tag} in {} (the previous binaries are kept as *.old).",
        dir.display()
    ));

    let moved = |status: Status, result: &str| Gateway {
        row: Row::new("gateway", &current, &tag, status, result),
        now: tag.clone(),
        listen: listen.clone(),
        updating,
    };
    if pid.is_none() {
        progress::say(format!(
            "No gateway runs as the systemd unit {UNIT}: start it to use {tag}."
        ));
        return Ok(moved(Status::Installed, "installed; not running"));
    }
    progress::step(StepId::Restart);
    progress::say_now("Restarting the gateway…");
    // Whatever stops the wait, the previous binaries are put back.
    let waited = |up: anyhow::Result<bool>| {
        up.unwrap_or_else(|e| {
            progress::warn(format!("{e:#}"));
            false
        })
    };
    let came_up = match restart_unit(UNIT) {
        Ok(restarts) => {
            progress::step(StepId::Wait);
            waited(comes_up_as(&listen, &tag, restarts).await)
        }
        Err(e) => {
            progress::warn(format!("{e:#}"));
            false
        }
    };
    if came_up {
        progress::update(|state| state.gateway_updated = true);
        progress::say_now(format!(
            "The gateway runs {tag}. Agents start on it as they are restarted."
        ));
        progress::say("The release's lanting.service is not installed over yours.");
        return Ok(moved(Status::Updated, "updated"));
    }
    progress::step(StepId::Rollback);
    progress::warn(format!(
        "The gateway did not come up as {tag}; putting the previous binaries back."
    ));
    if let Err(e) = restore(&dir, &swapped) {
        progress::warn(format!("{e:#}"));
    }
    let back = match restart_unit(UNIT) {
        Ok(restarts) => waited(comes_up_as(&listen, &current, restarts).await),
        Err(_) => false,
    };
    let restore_hint = if asked.backup {
        ", and restore the backup with `lanting restore` if its databases were migrated"
    } else {
        ""
    };
    if back {
        progress::rolled_back();
        bail!("{tag} did not start; {current} runs again (see the gateway's log{restore_hint})");
    }
    bail!(
        "{tag} did not start, and {current}, put back, does not answer either: see the gateway's \
         log{restore_hint}"
    )
}

/// Say what came of backup `output`, which `manifest` describes, made as
/// `kind` (before installing `for_release`): what is not in it, where it is,
/// its note; then remove the older ones beyond `keep` (step `prune`). The
/// run's state has it all. A backup with something left out of it removes
/// none; with `incomplete_fails` its step is left running, for the run to
/// end failed there.
fn backed_up(
    output: &Path,
    manifest: &crate::backup::Manifest,
    kind: lanting_core::backup::Kind,
    for_release: Option<&str>,
    keep: u32,
    incomplete_fails: bool,
) {
    for note in &manifest.incomplete {
        progress::say(format!("not in the backup: {note}"));
    }
    progress::say_now(format!("Backed up to {}.", output.display()));
    if let Err(e) = crate::backup::write_note(output, manifest, kind, for_release) {
        progress::warn(format!("warning: {e:#}"));
    }
    let incomplete = !manifest.incomplete.is_empty();
    let state = |pruned: &[PathBuf]| lanting_core::upgrade::Backup {
        path: output.display().to_string(),
        bytes: std::fs::metadata(output).map_or(0, |m| m.len()),
        agents: manifest.agents.len(),
        incomplete: manifest.incomplete.clone(),
        pruned: pruned.iter().map(|p| p.display().to_string()).collect(),
        kept_all_because_incomplete: incomplete && keep != 0,
    };
    let made = format!(
        "{} agent(s) backed up to {}",
        manifest.agents.len(),
        output.display()
    );
    if incomplete {
        // Says that none is removed, and why.
        crate::backup::prune_after(output, manifest, keep);
        let backup = state(&[]);
        progress::update(|s| s.backup = Some(backup));
        if incomplete_fails {
            return;
        }
        progress::step_done(format!(
            "{made}; {} thing(s) are not in it",
            manifest.incomplete.len()
        ));
        progress::skip(
            StepId::Prune,
            if keep == 0 {
                "backups_kept = 0: no older backup is removed"
            } else {
                "this backup is incomplete: no older one is removed"
            },
        );
        return;
    }
    progress::step_done(made);
    progress::step(StepId::Prune);
    let pruned = crate::backup::prune_after(output, manifest, keep);
    for old in &pruned {
        progress::say(format!("Removed the older backup {}.", old.display()));
    }
    progress::step_done(format!("{} older backup(s) removed", pruned.len()));
    let backup = state(&pruned);
    progress::update(|s| s.backup = Some(backup));
}

/// `lanting backup --from-dashboard`: as run `started`, a backup into the
/// `HOME` of the gateway's service, named as `lanting backup` names one,
/// then the older ones there removed as after an update's. Under the
/// update's lock, so never while an update runs, and only as
/// `update_from_dashboard` lets it.
pub async fn backup_from_dashboard(started: progress::Started) -> anyhow::Result<()> {
    let (updating, service) = begin_from_dashboard(&started, lanting_core::upgrade::Op::Backup)?;
    let result = dashboard_backup(&service).await;
    end_holding(updating, result, progress::finish)
}

async fn dashboard_backup(service: &Service) -> anyhow::Result<()> {
    let home = service.dashboard_home()?;
    let keep = crate::backup::kept(&service.cfg)?;
    preflight(&service.install, Some(&home), None, false)?;
    progress::step(StepId::Backup);
    let output = home.join(format!(
        "lanting-backup-{}.tar.gz",
        chrono::Utc::now().format("%Y%m%d-%H%M%S")
    ));
    let manifest = crate::backup::backup(&service.install, &output).await?;
    let kind = lanting_core::backup::Kind::Manual;
    backed_up(&output, &manifest, kind, None, keep, true);
    if !manifest.incomplete.is_empty() {
        bail!(
            "the backup was written, but {} thing(s) are not in it (above)",
            manifest.incomplete.len()
        );
    }
    Ok(())
}

/// Room an update or a backup needs at `at` before it starts: `bytes`, for
/// `what`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Need {
    what: &'static str,
    at: PathBuf,
    bytes: u64,
}

const MIB: u64 = 1024 * 1024;

/// What a backup needs where it is written, with `databases` bytes of
/// databases and an archive of `archive` bytes: a copy of every database
/// (each is copied beside the archive, and the copies stay until it is
/// whole), the archive, and 256 MB to spare.
fn backup_need(databases: u64, archive: u64) -> u64 {
    databases + archive + 256 * MIB
}

/// How large the archive of a backup is taken to be: the last one in the
/// same place and a fifth, or with none there, what it holds as it is on
/// disk (`contents`, read only then: it walks every agent's files).
fn archive_estimate(last: Option<u64>, contents: impl FnOnce() -> u64) -> u64 {
    match last {
        Some(last) => last + last / 5,
        None => contents(),
    }
}

/// What a release's binaries need where they are unpacked and where they
/// are put in place, with this one's `binaries` bytes: as much and half as
/// much again, and 64 MB to spare.
fn binaries_need(binaries: u64) -> u64 {
    binaries + binaries / 2 + 64 * MIB
}

/// The room an update needs: for a backup into `backups` of `install`, and
/// for a release put in place in `binaries` (unpacked in the temporary
/// directory first).
fn space_needs(
    install: &crate::backup::Install,
    backups: Option<&Path>,
    binaries: Option<&Path>,
) -> Vec<Need> {
    let mut needs = Vec::new();
    if let Some(backups) = backups {
        needs.push(Need {
            what: "the backup",
            at: backups.to_path_buf(),
            bytes: backup_need(
                crate::backup::databases_bytes(install),
                archive_estimate(crate::backup::newest_bytes(backups), || {
                    crate::backup::contents_bytes(install)
                }),
            ),
        });
    }
    if let Some(binaries) = binaries {
        let now: u64 = std::fs::read_dir(binaries)
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|e| e.file_name().to_str().is_some_and(a_binary))
                    .filter_map(|e| e.metadata().ok().filter(std::fs::Metadata::is_file))
                    .map(|m| m.len())
                    .sum()
            })
            .unwrap_or(0);
        needs.push(Need {
            what: "unpacking the release",
            at: std::env::temp_dir(),
            bytes: binaries_need(now),
        });
        needs.push(Need {
            what: "the new binaries",
            at: binaries.to_path_buf(),
            bytes: binaries_need(now),
        });
    }
    needs
}

/// Whether there is room for `needs`, those on one filesystem together, as
/// `free` says of a path: its filesystem (device) and the bytes free there.
/// Why not otherwise.
fn enough_space(
    needs: &[Need],
    free: impl Fn(&Path) -> std::io::Result<(u64, u64)>,
) -> Result<(), String> {
    struct Filesystem {
        dev: u64,
        free: u64,
        needed: u64,
        what: Vec<String>,
    }
    let mut filesystems: Vec<Filesystem> = Vec::new();
    for need in needs {
        let (dev, available) = free(&need.at)
            .map_err(|e| format!("cannot tell the free space in {}: {e}", need.at.display()))?;
        let what = format!("{} in {}", need.what, need.at.display());
        match filesystems.iter_mut().find(|f| f.dev == dev) {
            Some(filesystem) => {
                filesystem.needed += need.bytes;
                filesystem.what.push(what);
            }
            None => filesystems.push(Filesystem {
                dev,
                free: available,
                needed: need.bytes,
                what: vec![what],
            }),
        }
    }
    let mb = |bytes: u64| bytes.div_ceil(MIB);
    let short: Vec<String> = filesystems
        .iter()
        .filter(|f| f.needed > f.free)
        .map(|f| {
            format!(
                "{} need {} MB, and {} MB is free there",
                f.what.join(" and "),
                mb(f.needed),
                mb(f.free)
            )
        })
        .collect();
    if short.is_empty() {
        return Ok(());
    }
    Err(format!(
        "not enough space on disk, so nothing was changed: {}",
        short.join("; ")
    ))
}

/// The filesystem `path` is on (its device) and the bytes free there to a
/// process that is not root's.
fn free_space(path: &Path) -> std::io::Result<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::MetadataExt as _;
    let dev = std::fs::metadata(path)?.dev();
    let name = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `name` is NUL-terminated and `stat` is as large as statvfs
    // writes.
    if unsafe { libc::statvfs(name.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: statvfs returned 0, having written `stat`.
    let stat = unsafe { stat.assume_init() };
    Ok((dev, stat.f_bavail.saturating_mul(stat.f_frsize)))
}

/// Check there is room for what an update (or a backup, without
/// `binaries`) writes before anything is: see [`space_needs`]. With
/// `skippable`, the error says how to go on without the check.
fn preflight(
    install: &crate::backup::Install,
    backups: Option<&Path>,
    binaries: Option<&Path>,
    skippable: bool,
) -> anyhow::Result<()> {
    enough_space(&space_needs(install, backups, binaries), free_space).map_err(|why| {
        if skippable {
            anyhow!("{why}. Free some space, or run it with --no-space-check to go on anyway")
        } else {
            anyhow!("{why}. Free some space on the server")
        }
    })
}

/// What [`COMPONENTS`] holds: the channel adapters and packs on this
/// machine.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct Components {
    #[serde(default, rename = "adapter", skip_serializing_if = "Vec::is_empty")]
    adapters: Vec<Adapter>,
    #[serde(default, rename = "pack", skip_serializing_if = "Vec::is_empty")]
    packs: Vec<Pack>,
}

/// A channel adapter: a binary from the releases of `repo` (`owner/name`),
/// run by `units`, at `version` when last looked at; left alone with
/// `skip`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct Adapter {
    name: String,
    #[serde(default)]
    repo: String,
    binary: PathBuf,
    #[serde(default)]
    units: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    skip: bool,
}

/// A capability pack, installed at `path` by the setup of `repo`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct Pack {
    name: String,
    #[serde(default)]
    repo: String,
    path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    skip: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl Components {
    /// The list at `path`; an empty one when there is none.
    fn read(path: &Path) -> anyhow::Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    /// Write the list to `path` in one rename, keeping the file's mode
    /// (0600 for a new one; its directory, if missing, made 0700).
    fn write(&self, path: &Path) -> anyhow::Result<()> {
        use std::io::Write as _;
        use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
        let text = format!(
            "# The channel adapters and packs on this machine (see Upgrading in\n\
             # https://github.com/amplimit/lanting/blob/main/docs/en/install.md).\n\
             # lanting update rewrites this file: comments are not kept.\n\n{}",
            toml::to_string(self).context("writing the components")?
        );
        if let Some(dir) = path.parent()
            && !dir.exists()
        {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .with_context(|| format!("making {}", dir.display()))?;
        }
        let mode = std::fs::metadata(path).map_or(0o600, |m| m.permissions().mode() & 0o7777);
        let fresh = path.with_extension("toml.tmp");
        let _ = std::fs::remove_file(&fresh);
        let written = (|| -> std::io::Result<()> {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&fresh)?;
            file.write_all(text.as_bytes())?;
            drop(file);
            std::fs::set_permissions(&fresh, std::fs::Permissions::from_mode(mode))?;
            std::fs::rename(&fresh, path)
        })();
        if written.is_err() {
            let _ = std::fs::remove_file(&fresh);
        }
        written.with_context(|| format!("writing {}", path.display()))
    }

    /// Add what was `found` and is not listed: an adapter by its binary (a
    /// listed one gains the units found running it), a pack by its name or
    /// path. A found adapter whose binary is not in [`RELEASE_DIR`] is not
    /// added but returned, with why.
    fn add(&mut self, found: Self) -> Vec<(Adapter, String)> {
        let mut unmanaged = Vec::new();
        for adapter in found.adapters {
            match self
                .adapters
                .iter_mut()
                .find(|a| a.binary == adapter.binary)
            {
                Some(listed) => {
                    if listed.repo.is_empty() {
                        listed.repo = adapter.repo;
                    }
                    for unit in adapter.units {
                        if !listed.units.contains(&unit) {
                            listed.units.push(unit);
                        }
                    }
                }
                None if adapter.binary.parent() == Some(Path::new(RELEASE_DIR)) => {
                    self.adapters.push(adapter);
                }
                None => {
                    let why = format!(
                        "{} is not in {RELEASE_DIR}; list it in {COMPONENTS} to update it",
                        adapter.binary.display()
                    );
                    unmanaged.push((adapter, why));
                }
            }
        }
        for pack in found.packs {
            if !self
                .packs
                .iter()
                .any(|p| p.name == pack.name || p.path == pack.path)
            {
                self.packs.push(pack);
            }
        }
        unmanaged
    }
}

/// What systemd says a unit runs: its own name (an alias shows the unit's),
/// the binaries of its `ExecStart=` and, when it runs them inside another
/// root, its `RootDirectory=` or `RootImage=` line.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Exec {
    pub(crate) id: String,
    pub(crate) binaries: Vec<PathBuf>,
    pub(crate) root: Option<String>,
}

/// What a unit runs, from `systemctl show -p Id -p ExecStart -p
/// RootDirectory -p RootImage` output `shown` (drop-ins applied). Each
/// command is a `{ path=… ; argv[]=… ; … }`.
fn parse_exec(shown: &str) -> Exec {
    let binaries = shown
        .lines()
        .filter_map(|line| line.strip_prefix("ExecStart="))
        .flat_map(|value| value.split("{ path=").skip(1))
        .filter_map(|rest| rest.split([' ', ';']).next())
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .collect();
    let root = ["RootDirectory", "RootImage"].iter().find_map(|key| {
        let value = field(shown, key);
        (!value.is_empty() && value != "/").then(|| format!("{key}={value}"))
    });
    Exec {
        id: field(shown, "Id"),
        binaries,
        root,
    }
}

/// Whether the file at `path` names a channel adapter's binary.
fn names_adapter(path: &Path) -> bool {
    std::fs::read_to_string(path).is_ok_and(|text| text.contains("lanting-channel-"))
}

/// The units in `unit_dirs` (templates left out) whose file, or a drop-in
/// for it, names a channel adapter's binary: those systemd may run one in.
fn candidate_units(unit_dirs: &[&Path]) -> Vec<String> {
    let mut names = std::collections::BTreeSet::new();
    for dir in unit_dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        names.extend(
            entries
                .flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| n.ends_with(".service") && !n.contains('@')),
        );
    }
    names
        .into_iter()
        .filter(|unit| {
            unit_dirs.iter().any(|dir| {
                names_adapter(&dir.join(unit))
                    || std::fs::read_dir(dir.join(format!("{unit}.d"))).is_ok_and(|drop_ins| {
                        drop_ins.flatten().any(|d| {
                            d.path().extension().is_some_and(|e| e == "conf")
                                && names_adapter(&d.path())
                        })
                    })
            })
        })
        .collect()
}

/// What to do about a unit that runs an adapter inside `root` (its
/// `RootDirectory=` or `RootImage=` line), when it is `listed` under an
/// adapter whose binary it does not run, or is not listed.
fn rooted_advice(root: &str, listed: bool) -> String {
    match (root.starts_with("RootImage="), listed) {
        (true, false) => format!(
            "lanting update cannot change a binary inside an image: list it in {COMPONENTS} with \
             skip = true to leave it alone"
        ),
        (true, true) => format!(
            "lanting update cannot change a binary inside an image: take it out of those units and \
             list it in {COMPONENTS} on its own with skip = true"
        ),
        (false, false) => {
            format!("list it in {COMPONENTS}, with its binary as this machine has it, to update it")
        }
        (false, true) => format!(
            "list it in {COMPONENTS} on its own, with its binary as this machine has it, to \
             update it"
        ),
    }
}

/// The channel adapters that units in `unit_dirs` run, as systemd resolves
/// the units (drop-ins applied, an alias once), and the packs under
/// `packs`; apart, those a unit runs inside another root, with why.
fn discover(
    unit_dirs: &[&Path],
    packs: &Path,
    host: &impl Host,
) -> (Components, Vec<(Adapter, String)>) {
    let mut found = Components::default();
    let mut rooted = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for unit in candidate_units(unit_dirs) {
        let exec = host.exec(&unit);
        let unit = if exec.id.is_empty() { unit } else { exec.id };
        if !seen.insert(unit.clone()) {
            continue;
        }
        for binary in exec.binaries {
            let Some(name) = binary.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !name.starts_with("lanting-channel-") || !a_binary(name) {
                continue;
            }
            // Its binary is not the one at that path here, and what this
            // machine has of it (a directory, an image) cannot be told
            // reliably from the unit: it is left to the list.
            if let Some(root) = &exec.root {
                rooted.push((
                    Adapter {
                        name: name.to_string(),
                        repo: String::new(),
                        binary,
                        units: vec![unit.clone()],
                        version: None,
                        skip: false,
                    },
                    format!(
                        "{unit} runs it under {root}; {}",
                        rooted_advice(root, false)
                    ),
                ));
                continue;
            }
            match found.adapters.iter_mut().find(|a| a.binary == binary) {
                Some(adapter) => {
                    if !adapter.units.contains(&unit) {
                        adapter.units.push(unit.clone());
                    }
                }
                None => found.adapters.push(Adapter {
                    name: name.to_string(),
                    repo: if ADAPTERS.contains(&name) {
                        format!("amplimit/{name}")
                    } else {
                        String::new()
                    },
                    binary,
                    units: vec![unit.clone()],
                    version: None,
                    skip: false,
                }),
            }
        }
    }
    if let Ok(entries) = std::fs::read_dir(packs) {
        let mut dirs: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        dirs.sort();
        for path in dirs {
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let known = KNOWN_PACKS.iter().find(|(_, dir)| *dir == name);
            let (name, repo) = match known {
                Some((pack, _)) => ((*pack).to_string(), format!("amplimit/{pack}")),
                None if path.join("SKILL.md").is_file() || path.join("setup.sh").is_file() => {
                    (name.to_string(), String::new())
                }
                None => continue,
            };
            found.packs.push(Pack {
                name,
                repo,
                path,
                version: None,
                skip: false,
            });
        }
    }
    (found, rooted)
}

/// `line` in lower case, without Markdown and brackets, `≥` as `>=`, its
/// spaces one each.
fn plainly(line: &str) -> String {
    let plain: String = line
        .to_lowercase()
        .replace(['≥', '≧'], ">=")
        .chars()
        .map(|c| {
            if matches!(c, '`' | '*' | '_' | ':' | '(' | ')' | '[' | ']') {
                ' '
            } else {
                c
            }
        })
        .collect();
    plain.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Where `plain` names Lanting: `lanting` as a word of its own, or with a
/// version after a `-`.
fn lanting_words(plain: &str) -> Vec<usize> {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '-';
    plain
        .match_indices("lanting")
        .map(|(at, _)| at)
        .filter(|at| {
            let after = &plain[at + "lanting".len()..];
            let versioned = after.strip_prefix('-').is_some_and(|rest| {
                rest.trim_start_matches('v')
                    .starts_with(|c: char| c.is_ascii_digit())
            });
            !plain[..*at].ends_with(word) && (versioned || !after.starts_with(word))
        })
        .collect()
}

/// Where `plain` first says something is required, other than that it is
/// not.
fn required_at(plain: &str) -> Option<usize> {
    let mut words: Vec<(usize, String)> = Vec::new();
    let mut start = None;
    for (at, c) in plain.char_indices().chain([(plain.len(), ' ')]) {
        let inside = c.is_alphanumeric() || matches!(c, '-' | '\'' | '’');
        match (inside, start) {
            (true, None) => start = Some(at),
            (false, Some(from)) => {
                words.push((from, plain[from..at].replace('’', "'")));
                start = None;
            }
            _ => {}
        }
    }
    let english = words.iter().enumerate().find_map(|(i, (at, w))| {
        (REQUIREMENT_WORDS.contains(&w.as_str())
            && !(i > 0 && NEGATIONS.contains(&words[i - 1].1.as_str())))
        .then_some(*at)
    });
    let chinese = REQUIREMENT_WORDS_ZH
        .iter()
        .flat_map(|word| plain.match_indices(word))
        .map(|(at, _)| at)
        .filter(|at| !plain[..*at].ends_with('不') && !plain[..*at].ends_with("不再"))
        .min();
    english.into_iter().chain(chinese).min()
}

/// The oldest version `rest`, what follows `Lanting`, asks for: `0.2.12` for
/// `0.2.12`, `v0.2.12+`, `>= 0.2.12`, `version 0.2.12` or `> 0.2.11`. `None`
/// when none can be read there, as for a pre-release or build such as
/// `0.3.0-beta`.
fn version_after(rest: &str) -> Option<(u64, u64, u64)> {
    let mut rest = rest.trim_start();
    let mut newer = false;
    while let Some((lead, after)) = BEFORE_VERSION.iter().find_map(|lead| {
        let after = rest.strip_prefix(lead)?;
        let whole = !lead.ends_with(|c: char| c.is_ascii_alphabetic())
            || !after.starts_with(|c: char| c.is_alphanumeric());
        whole.then_some((*lead, after))
    }) {
        newer |= lead == ">";
        rest = after.trim_start();
    }
    let rest = rest.strip_prefix('v').unwrap_or(rest);
    let taken = rest
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(rest.len());
    let suffix = &rest[taken..];
    let suffix = suffix.strip_prefix(['+', '-']).unwrap_or(suffix);
    if suffix.starts_with(|c: char| c.is_alphanumeric()) {
        return None;
    }
    let (major, minor, patch) = release::parse_version(rest[..taken].trim_end_matches('.'))?;
    Some((major, minor, patch + u64::from(newer)))
}

/// What each mention of Lanting in `plain` from `from` on asks for.
fn asked(plain: &str, from: usize) -> Vec<Option<(u64, u64, u64)>> {
    lanting_words(plain)
        .into_iter()
        .filter(|at| *at >= from)
        .map(|at| version_after(plain[at + "lanting".len()..].trim_start_matches('-')))
        .collect()
}

/// The text of `line`, trimmed, when it is an item of a Markdown list.
fn list_item(line: &str) -> Option<&str> {
    if let Some((n, rest)) = line.split_once(['.', ')'])
        && !n.is_empty()
        && n.bytes().all(|b| b.is_ascii_digit())
        && rest.starts_with(' ')
    {
        return Some(rest.trim_start());
    }
    ["- ", "* ", "+ "]
        .iter()
        .find_map(|mark| line.strip_prefix(mark))
        .map(str::trim_start)
}

/// What a release's `notes` say of the oldest gateway it works with:
/// `None` when nothing does, else the highest version they ask for, or the
/// first line that asks for one but names none that can be read. A line
/// asks when it says something is required and then names Lanting (`Requires
/// Lanting >= X.Y.Z`, `Minimum Lanting version: X.Y.Z`, `需要 Lanting X.Y.Z`), or
/// is an item naming Lanting in a list under a heading or a line ending in
/// `:` that says what is required; one naming Lanting that ends in `:` takes
/// its version from the items. What a line asks for is the version right
/// after `Lanting`; others on it are not looked at.
pub(crate) fn requires(notes: &str) -> Option<Result<String, String>> {
    // The list a heading (until the next) or a line (until a blank or other
    // line after its items) opened: whether it had items yet, or other
    // lines before them, whether it named Lanting, and it, while no version
    // has been found for it.
    struct Scope {
        heading: bool,
        items: bool,
        text: bool,
        named: bool,
        waiting: Option<String>,
    }
    let mut highest = None;
    let mut scope: Option<Scope> = None;
    for line in notes.lines() {
        let raw = line.trim();
        let heading = raw.starts_with('#');
        // A line that begins in bold, such as `**Full Changelog**: …`, is a
        // heading too, as far as a list goes.
        let bold = raw.starts_with("**") || raw.starts_with("__");
        let item = list_item(raw);
        // A line's list may begin after other lines, but not after a blank
        // one that follows them.
        let ends = scope.as_ref().is_some_and(|s| {
            heading
                || bold
                || (!s.heading
                    && if s.items {
                        raw.is_empty() || item.is_none()
                    } else {
                        raw.is_empty() && s.text
                    })
        });
        if ends && let Some(waiting) = scope.take().and_then(|s| s.waiting) {
            return Some(Err(waiting));
        }
        if raw.is_empty() {
            continue;
        }
        let plain = plainly(raw);
        let required = required_at(&plain);
        let opens = required.is_some()
            && (heading
                || raw.trim_end_matches(['*', '_', '`']).ends_with(':')
                || plain
                    .split_whitespace()
                    .all(|w| REQUIREMENT_WORDS.contains(&w)));
        if opens {
            if let Some(waiting) = scope.take().and_then(|s| s.waiting) {
                return Some(Err(waiting));
            }
            let mentions = required.map_or_else(Vec::new, |at| asked(&plain, at));
            let found = mentions.iter().flatten().max().copied();
            highest = highest.max(found);
            scope = Some(Scope {
                heading,
                items: false,
                text: false,
                named: !mentions.is_empty(),
                waiting: (!mentions.is_empty() && found.is_none()).then(|| raw.to_string()),
            });
            continue;
        }
        if item.is_none()
            && let Some(s) = scope.as_mut()
        {
            s.text = true;
        }
        let mentions = match (scope.as_mut(), item) {
            (Some(s), Some(text)) => {
                s.items = true;
                let mentions = asked(&plain, 0);
                // Under a line that named Lanting, the item is its version.
                if mentions.is_empty() && s.named {
                    version_after(&plainly(text))
                        .map(Some)
                        .into_iter()
                        .collect()
                } else {
                    mentions
                }
            }
            _ => required.map_or_else(Vec::new, |at| asked(&plain, at)),
        };
        if mentions.is_empty() {
            continue;
        }
        let Some(found) = mentions.iter().flatten().max().copied() else {
            return Some(Err(raw.to_string()));
        };
        highest = highest.max(Some(found));
        if item.is_some()
            && let Some(s) = scope.as_mut()
        {
            s.waiting = None;
        }
    }
    if let Some(waiting) = scope.and_then(|s| s.waiting) {
        return Some(Err(waiting));
    }
    highest.map(|(major, minor, patch)| Ok(format!("{major}.{minor}.{patch}")))
}

/// What to do with a component at `installed`, given its latest release
/// `tag` with `notes`, beside a gateway at `gateway`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Plan {
    Current,
    Skip(String),
    Install,
}

pub(crate) fn plan(installed: Option<&str>, tag: &str, notes: &str, gateway: &str) -> Plan {
    if installed.is_some_and(|v| release::parse_version(v).is_some() && !release::newer(tag, v)) {
        return Plan::Current;
    }
    match requires(notes) {
        Some(Ok(min)) if release::newer(&min, gateway) => {
            Plan::Skip(format!("{tag} needs Lanting {min} or later"))
        }
        Some(Err(line)) => Plan::Skip(format!(
            "{tag} says it needs a Lanting whose version cannot be read: {line:?}"
        )),
        _ => Plan::Install,
    }
}

/// A unit as `systemctl show` gives it.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Shown {
    pub(crate) state: String,
    pub(crate) restarts: u64,
    pub(crate) invocation: String,
    pub(crate) pid: u32,
}

/// What updating a component asks of the machine, apart so tests can
/// stand in for systemd.
pub(crate) trait Host {
    /// The version `binary --version` says it is; as nobody, when
    /// `unprivileged`.
    fn version(&self, binary: &Path, unprivileged: bool) -> Option<String>;
    /// What `binary --capabilities` prints, as nobody, when it exits 0.
    fn capabilities(&self, binary: &Path) -> Option<String>;
    /// The status the main process of the run `invocation` of `unit`
    /// exited with, as systemd logged it; `None` when it did not exit (was
    /// killed by a signal) or that cannot be told.
    fn exit_status(&self, unit: &str, invocation: &str) -> Option<i32>;
    /// What the unit runs.
    fn exec(&self, unit: &str) -> Exec;
    /// The unit as it is now.
    fn show(&self, unit: &str) -> Shown;
    /// Restart the unit; how many times systemd had restarted it before.
    fn restart(&self, unit: &str) -> anyhow::Result<u64>;
    /// Whether the unit's run `invocation` logged `line`.
    fn logged(&self, invocation: &str, line: &str) -> bool;
    /// The binary process `pid` runs, and whether it is the file at
    /// `binary` (seen from another root, its path is not that); `None`
    /// when the file it runs cannot be looked at.
    fn exe(&self, pid: u32, binary: &Path) -> Option<(PathBuf, bool)>;
    /// Have systemd read its unit files again.
    fn daemon_reload(&self) -> anyhow::Result<()>;
}

/// The user `--version` runs as, unprivileged.
const NOBODY: u32 = 65534;

/// This machine, through systemd.
#[derive(Debug)]
pub(crate) struct System;

/// How long a binary asked what it is (`--version`, `--capabilities`) may
/// take: one that does not know what it is asked could start running.
const ASKED_WITHIN: Duration = Duration::from_secs(10);

/// How many bytes a binary asked what it is may print.
const ASKED_BYTES: usize = 64 * 1024;

/// The `PATH` a binary asked what it is gets, and nothing else of the
/// environment.
const ASKED_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// What `binary arg` prints, and whether it exited 0; as nobody, when
/// `unprivileged`. It runs from `/`, with [`ASKED_PATH`] alone of the
/// environment, in a process group of its own, which is killed once it
/// exits or `within` is up: nothing it started is left running, or holds
/// its output open. `None` when it does not run, is still running after
/// `within`, or prints more than `cap` bytes.
fn printed(
    binary: &Path,
    arg: &str,
    unprivileged: bool,
    within: Duration,
    cap: usize,
) -> Option<(bool, String)> {
    use std::os::unix::process::CommandExt as _;
    let mut command = std::process::Command::new(binary);
    command
        .arg(arg)
        .env_clear()
        .env("PATH", ASKED_PATH)
        .current_dir("/")
        .process_group(0)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    // SAFETY: geteuid has no preconditions and cannot fail.
    if unprivileged && unsafe { libc::geteuid() } == 0 {
        command.uid(NOBODY).gid(NOBODY);
    }
    let deadline = Instant::now() + within;
    let mut child = command.spawn().ok()?;
    // Its group, made for it by process_group(0): the group's id is its pid.
    let group = libc::pid_t::try_from(child.id()).ok();
    let end = |child: &mut std::process::Child| {
        if let Some(group) = group {
            // SAFETY: killpg has no preconditions; the group is the
            // child's own. One that is gone already is ESRCH.
            unsafe { libc::killpg(group, libc::SIGKILL) };
        }
        let _ = child.kill();
        let _ = child.wait();
    };
    let Some(stdout) = child.stdout.take() else {
        end(&mut child);
        return None;
    };
    // Read apart, so that a full pipe does not keep it from exiting, and
    // so that output held open is not waited for past the deadline.
    let (send, read) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let limit = u64::try_from(cap).unwrap_or(u64::MAX).saturating_add(1);
        let done = stdout.take(limit).read_to_end(&mut out).map(|_| out);
        let _ = send.send(done);
    });
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => break None,
        }
    };
    end(&mut child);
    let status = status?;
    let left = deadline
        .saturating_duration_since(Instant::now())
        .max(Duration::from_millis(100));
    let out = read.recv_timeout(left).ok()?.ok()?;
    if out.len() > cap {
        return None;
    }
    Some((status.success(), String::from_utf8_lossy(&out).into_owned()))
}

/// The exit status in what `journalctl -o export` prints of a unit's run:
/// its `EXIT_STATUS` when the main process exited (`EXIT_CODE=exited`),
/// else the one its message gives (`code=exited, status=75/TEMPFAIL`), of
/// the last entry that says one.
pub(crate) fn exit_status_in(export: &str) -> Option<i32> {
    let mut status = None;
    let mut code: Option<&str> = None;
    let mut field_status: Option<i32> = None;
    let mut message: Option<i32> = None;
    let mut entry_done = |code: Option<&str>, field: Option<i32>, message: Option<i32>| {
        let said = match (code, field) {
            (Some("exited"), Some(field)) => Some(field),
            (Some(_), _) => None,
            (None, _) => message,
        };
        if said.is_some() || code.is_some() {
            status = said;
        }
    };
    for line in export.lines() {
        if line.is_empty() {
            entry_done(code.take(), field_status.take(), message.take());
        } else if let Some(value) = line.strip_prefix("EXIT_CODE=") {
            code = Some(value);
        } else if let Some(value) = line.strip_prefix("EXIT_STATUS=") {
            field_status = value.trim().parse().ok();
        } else if let Some(text) = line.strip_prefix("MESSAGE=") {
            if let Some(rest) = text.split("code=exited, status=").nth(1) {
                message = rest
                    .split(|c: char| !c.is_ascii_digit())
                    .next()
                    .and_then(|digits| digits.parse().ok());
            }
        }
    }
    entry_done(code, field_status, message);
    status
}

impl Host for System {
    fn version(&self, binary: &Path, unprivileged: bool) -> Option<String> {
        version_in(&printed(binary, "--version", unprivileged, ASKED_WITHIN, ASKED_BYTES)?.1)
    }

    fn capabilities(&self, binary: &Path) -> Option<String> {
        match printed(binary, "--capabilities", true, ASKED_WITHIN, ASKED_BYTES)? {
            (true, out) => Some(out),
            (false, _) => None,
        }
    }

    fn exit_status(&self, unit: &str, invocation: &str) -> Option<i32> {
        if invocation.is_empty() || !invocation.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        // What systemd itself logged of that run.
        let out = std::process::Command::new("journalctl")
            .args(["-o", "export", "--no-pager", "_PID=1"])
            .arg(format!("UNIT={unit}"))
            .arg(format!("INVOCATION_ID={invocation}"))
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()?;
        exit_status_in(&String::from_utf8_lossy(&out.stdout))
    }

    fn exec(&self, unit: &str) -> Exec {
        parse_exec(
            &systemctl(&[
                "show",
                "-p",
                "Id",
                "-p",
                "ExecStart",
                "-p",
                "RootDirectory",
                "-p",
                "RootImage",
                unit,
            ])
            .unwrap_or_default(),
        )
    }

    fn show(&self, unit: &str) -> Shown {
        let shown = systemctl(&[
            "show",
            "-p",
            "ActiveState",
            "-p",
            "NRestarts",
            "-p",
            "InvocationID",
            "-p",
            "MainPID",
            unit,
        ])
        .unwrap_or_default();
        let (state, restarts) = parse_unit_state(&shown);
        Shown {
            state,
            restarts,
            invocation: field(&shown, "InvocationID"),
            pid: field(&shown, "MainPID").parse().unwrap_or(0),
        }
    }

    fn restart(&self, unit: &str) -> anyhow::Result<u64> {
        restart_unit(unit)
    }

    fn logged(&self, invocation: &str, line: &str) -> bool {
        if invocation.is_empty() || !invocation.bytes().all(|b| b.is_ascii_hexdigit()) {
            return false;
        }
        std::process::Command::new("journalctl")
            .args(["-o", "cat", "--no-pager"])
            .arg(format!("_SYSTEMD_INVOCATION_ID={invocation}"))
            .output()
            .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).contains(line))
    }

    fn exe(&self, pid: u32, binary: &Path) -> Option<(PathBuf, bool)> {
        use std::os::unix::fs::MetadataExt as _;
        let link = format!("/proc/{pid}/exe");
        let path = std::fs::read_link(&link).ok()?;
        // The link opens the file the process runs, whatever its root.
        let runs = std::fs::metadata(&link).ok()?;
        let same = std::fs::metadata(binary)
            .is_ok_and(|is| runs.dev() == is.dev() && runs.ino() == is.ino());
        Some((path, same))
    }

    fn daemon_reload(&self) -> anyhow::Result<()> {
        let status = std::process::Command::new("systemctl")
            .arg("daemon-reload")
            .status()
            .context("running systemctl daemon-reload")?;
        if !status.success() {
            bail!("systemctl daemon-reload failed");
        }
        Ok(())
    }
}

/// The version in `--version` output such as `lanting-channel-telegram 0.2.11`.
pub(crate) fn version_in(out: &str) -> Option<String> {
    let version = out.lines().next()?.split_whitespace().last()?;
    release::parse_version(version)?;
    Some(version.trim_start_matches('v').to_string())
}

/// Why a restarted unit is not taken as up; `another` when it runs another
/// file of the binary's name (one of its own root's).
#[derive(Debug)]
pub(crate) struct Down {
    pub(crate) why: String,
    pub(crate) another: bool,
}

impl From<String> for Down {
    fn from(why: String) -> Self {
        Self {
            why,
            another: false,
        }
    }
}

/// Restart `unit` and watch it: after `watch.settle` it must be active,
/// running `binary`, without systemd having restarted it, and with
/// `connect`, have logged that it connected to the gateway, within
/// `watch.within`. Up to `watch.restarts` times, a run that exited with
/// [`TEMPFAIL`] and was started again by systemd, or that someone else
/// restarted (systemd counts no restart of its own), is let go: the next
/// run is watched as the first was.
pub(crate) async fn restart_watched(
    host: &impl Host,
    unit: &str,
    binary: &Path,
    connect: bool,
    watch: Watch,
) -> Result<(), Down> {
    let mut before = host.restart(unit).map_err(|e| format!("{e:#}"))?;
    let mut started = Instant::now();
    let mut invocation: Option<String> = None;
    let mut let_go = 0;
    loop {
        let now = host.show(unit);
        if !now.state.is_empty() && !unit_up(&now.state) {
            return Err(format!("{unit} is {}", now.state).into());
        }
        let rerun = invocation
            .as_ref()
            .is_some_and(|first| !now.invocation.is_empty() && *first != now.invocation);
        let by_systemd = now.restarts > before;
        if by_systemd || rerun {
            let status = invocation
                .as_deref()
                .filter(|_| by_systemd)
                .and_then(|previous| host.exit_status(unit, previous));
            // A run is told apart only once its invocation was seen.
            let asked = invocation.is_some() && (!by_systemd || status == Some(TEMPFAIL));
            if !asked || let_go >= watch.restarts {
                return Err(match status {
                    Some(status) if by_systemd => {
                        format!("{unit} exited with status {status} and systemd restarted it")
                    }
                    _ if by_systemd => format!("{unit} exited and systemd restarted it"),
                    _ => format!("{unit} was restarted again while it was watched"),
                }
                .into());
            }
            let_go += 1;
            before = now.restarts;
            invocation = (!now.invocation.is_empty()).then(|| now.invocation.clone());
            started = Instant::now();
            tokio::time::sleep(watch.poll).await;
            continue;
        }
        if invocation.is_none() && !now.invocation.is_empty() {
            invocation = Some(now.invocation.clone());
        }
        let active = now.state == "active";
        // Just after the restart the process may not have exec'd the binary
        // yet (it is still systemd's): another binary fails only once it
        // has had `watch.settle`. It is the same file, not the same path:
        // a unit with its own root sees the binary at another, and another
        // binary at this one.
        let exe = if active && now.pid > 0 {
            host.exe(now.pid, binary)
        } else {
            None
        };
        let runs_it = exe.as_ref().is_some_and(|(_, same)| *same);
        let settled = started.elapsed() >= watch.settle;
        if let Some((exe, _)) = &exe
            && !runs_it
            && settled
        {
            let why = if exe == binary && !binary.exists() {
                format!("{unit} runs {}, which is gone", binary.display())
            } else if exe == binary {
                format!(
                    "{unit} runs another file at {} than this machine has there (it has a root or \
                     mounts of its own)",
                    exe.display()
                )
            } else {
                format!("{unit} runs {}, not {}", exe.display(), binary.display())
            };
            return Err(Down {
                why,
                another: binary.exists() && exe.file_name() == binary.file_name(),
            });
        }
        let connected = !connect || (active && host.logged(&now.invocation, CONNECTED));
        if runs_it && connected && settled {
            return Ok(());
        }
        if started.elapsed() >= watch.within {
            return Err(if !active {
                format!("{unit} did not start")
            } else if exe.is_none() {
                format!("cannot tell what {unit} runs")
            } else {
                format!("{unit} did not connect to the gateway")
            }
            .into());
        }
        tokio::time::sleep(watch.poll).await;
    }
}

/// The units of `adapter` by their own name, an alias once; and apart, with
/// what the table says of them, those that run inside another root and do
/// not run the file at `binary` or an older copy of it (the list names them
/// under it, as v0.2.13 could write it, but they run a binary of their
/// own), or that could not be looked at, not running: they are left alone.
fn units_of(adapter: &Adapter, binary: &Path, host: &impl Host) -> (Vec<String>, Vec<String>) {
    let old = binary.with_file_name(format!(
        "{}.old",
        binary
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
    ));
    let deleted = format!("{} (deleted)", binary.display());
    let mut units = Vec::new();
    let mut apart = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for unit in &adapter.units {
        let exec = host.exec(unit);
        let unit = if exec.id.is_empty() {
            unit.clone()
        } else {
            exec.id
        };
        if !seen.insert(unit.clone()) {
            continue;
        }
        if let Some(root) = &exec.root {
            let shown = host.show(&unit);
            if shown.state != "active" || shown.pid == 0 {
                let state = if shown.state.is_empty() {
                    "not running"
                } else {
                    shown.state.as_str()
                };
                apart.push(format!(
                    "not checked: {unit} runs under {root} and is {state}, so what it runs cannot \
                     be told; it is left as it is"
                ));
                continue;
            }
            // One not restarted since the binary was last replaced runs the
            // one before, now `<binary>.old` or deleted.
            let runs = host.exe(shown.pid, binary).map(|(path, same)| {
                same || path.as_os_str() == deleted.as_str()
                    || host.exe(shown.pid, &old).is_some_and(|(_, same)| same)
            });
            match runs {
                Some(true) => {}
                Some(false) => {
                    apart.push(format!(
                        "not managed: {unit} runs another binary under {root}, though \
                         {COMPONENTS} lists it under {}; {}",
                        adapter.name,
                        rooted_advice(root, true)
                    ));
                    continue;
                }
                None => {
                    apart.push(format!(
                        "not checked: cannot tell what {unit} runs under {root}; it is left as \
                         it is"
                    ));
                    continue;
                }
            }
        }
        units.push(unit);
    }
    (units, apart)
}

/// Put release `tag` of `adapter` in place from `archive` (checked against
/// `sums`; its binary is `name`), and restart and watch each of `units`
/// that runs, once each: one whose run had connected to the gateway, when
/// `gateway_up`, must connect again. On failure the old binary is put back
/// and the units restarted on it. A unit with its own root that, restarted,
/// runs a binary of its own is not a failure: it is left as it is. What was
/// done, with what the table says of such units, or what failed.
async fn install(
    adapter: &Adapter,
    units: &[String],
    name: &str,
    tag: &str,
    archive: &[u8],
    sums: &str,
    gateway_up: bool,
    host: &impl Host,
    watch: Watch,
) -> Result<(Status, String, Vec<String>), String> {
    let error = |e: anyhow::Error| format!("{e:#}");
    check_sha256(archive, sums).map_err(error)?;
    let binary = adapter
        .binary
        .canonicalize()
        .with_context(|| format!("finding {}", adapter.binary.display()))
        .map_err(error)?;
    let (Some(dir), Some(file)) = (binary.parent(), binary.file_name().and_then(|n| n.to_str()))
    else {
        return Err(format!("{} is not a binary's path", binary.display()));
    };
    let stage = tempfile::Builder::new()
        .prefix("lanting-update-")
        .tempdir()
        .context("making a directory to unpack into")
        .map_err(error)?;
    unpack(archive, stage.path(), &[name]).map_err(error)?;
    if file != name {
        std::fs::rename(stage.path().join(name), stage.path().join(file))
            .context("unpacking")
            .map_err(error)?;
    }
    let mut running: Vec<(&str, bool)> = Vec::new();
    for unit in units {
        let shown = host.show(unit);
        if unit_up(&shown.state) {
            let connect = gateway_up && host.logged(&shown.invocation, CONNECTED);
            running.push((unit.as_str(), connect));
        }
    }
    let swapped = swap(dir, stage.path(), &[file.to_string()], true).map_err(error)?;

    let mut restarted = Vec::new();
    let mut apart = Vec::new();
    let mut failure = match host.version(&binary, false) {
        Some(v) if release::parse_version(&v) == release::parse_version(tag) => None,
        Some(v) => Some(format!("the new binary says it is {v}")),
        None => Some("the new binary does not run here".to_string()),
    };
    if failure.is_none() {
        for (unit, connect) in &running {
            let Err(down) = restart_watched(host, unit, &binary, *connect, watch).await else {
                restarted.push(*unit);
                continue;
            };
            let root = if down.another {
                host.exec(unit).root
            } else {
                None
            };
            if let Some(root) = root {
                apart.push(format!(
                    "not managed: {unit} runs another binary under {root} once restarted, though \
                     {COMPONENTS} lists it under {}; {}",
                    adapter.name,
                    rooted_advice(&root, true)
                ));
                continue;
            }
            restarted.push(*unit);
            failure = Some(down.why);
            break;
        }
    }
    let Some(failure) = failure else {
        let stopped: Vec<&str> = units
            .iter()
            .map(String::as_str)
            .filter(|u| !running.iter().any(|(r, _)| r == u))
            .collect();
        let (status, done) = if running.is_empty() {
            (
                Status::Installed,
                "installed; no unit of it runs".to_string(),
            )
        } else if restarted.is_empty() {
            (
                Status::Installed,
                "installed; no unit of it runs it".to_string(),
            )
        } else if stopped.is_empty() {
            (Status::Updated, "updated".to_string())
        } else {
            (
                Status::Updated,
                format!("updated; not started: {}", stopped.join(", ")),
            )
        };
        return Ok((status, done, apart));
    };
    if let Err(e) = restore(dir, &swapped) {
        return Err(format!(
            "{failure}; putting the old binary back failed: {e:#}"
        ));
    }
    let mut down = Vec::new();
    for unit in restarted {
        if restart_watched(host, unit, &binary, false, watch)
            .await
            .is_err()
        {
            down.push(unit);
        }
    }
    Err(if down.is_empty() {
        format!("{failure}; the old binary is back")
    } else {
        format!(
            "{failure}; the old binary is back, but {} does not run",
            down.join(", ")
        )
    })
}

/// Whether `repo` is `owner/name` as GitHub has them; its name.
pub(crate) fn repo_name(repo: &str) -> Option<&str> {
    let (owner, name) = repo.split_once('/')?;
    let fine = |s: &str| {
        !s.is_empty()
            && !s.starts_with('.')
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    (fine(owner) && fine(name)).then_some(name)
}

/// The step of one channel adapter: look at its latest release and, unless
/// `check`, install it, restarting those of `units` that run; what the
/// table says of units left as they are goes to `apart`.
/// `adapter.version` is kept up to date. With `check` the version recorded
/// is taken before asking the binary, which then runs as nobody.
async fn adapter_step(
    http: &reqwest::Client,
    github: &Github,
    adapter: &mut Adapter,
    units: &[String],
    apart: &mut Vec<String>,
    gateway: &str,
    check: bool,
    gateway_up: bool,
    host: &impl Host,
    watch: Watch,
) -> Row {
    let recorded = adapter.version.clone();
    let mut row = Row::new(
        &adapter.name,
        recorded.as_deref().unwrap_or("-"),
        "-",
        Status::Skipped,
        "",
    );
    let failed = |row: Row, why: String| row.now(Status::Failed, format!("failed: {why}"));
    let skipped = |row: Row, why: String| row.now(Status::Skipped, format!("skipped: {why}"));
    if adapter.skip {
        return skipped(row, format!("skip = true in {COMPONENTS}"));
    }
    if !adapter.binary.exists() {
        let why = format!("{} is not there", adapter.binary.display());
        return skipped(row, why);
    }
    let installed = if check {
        recorded.or_else(|| host.version(&adapter.binary, true))
    } else {
        host.version(&adapter.binary, false).or(recorded)
    };
    if let Some(v) = &installed {
        row.from.clone_from(v);
        adapter.version = Some(v.clone());
    }
    let Some(name) = repo_name(&adapter.repo) else {
        return skipped(row, format!("no repo for it in {COMPONENTS}"));
    };
    let repo = format!("{}/repos/{}", github.api, adapter.repo);
    let (tag, notes) = match latest(http, &format!("{repo}/releases/latest")).await {
        Ok(Some(found)) => found,
        Ok(None) => {
            return match exists(http, &repo).await {
                Ok(true) => skipped(row, "it has no release".to_string()),
                Ok(false) => failed(row, format!("repository {} not found", adapter.repo)),
                Err(e) => failed(row, format!("{e:#}")),
            };
        }
        Err(e) => return failed(row, format!("{e:#}")),
    };
    row.to.clone_from(&tag);
    match plan(installed.as_deref(), &tag, &notes, gateway) {
        Plan::Current => return row.now(Status::Current, "current"),
        Plan::Skip(why) => return skipped(row, why),
        Plan::Install if check => return row.now(Status::Newer, "newer release out"),
        Plan::Install => {}
    }
    let Some(arch) = release::archive_for(std::env::consts::ARCH)
        .and_then(|a| a.strip_prefix("lanting-"))
        .and_then(|a| a.strip_suffix(".tar.gz"))
    else {
        return skipped(row, format!("no release for {}", std::env::consts::ARCH));
    };
    let url = format!(
        "{}/{}/releases/download/{tag}/{name}-{arch}.tar.gz",
        github.downloads, adapter.repo
    );
    progress::say(format!("Downloading {name} {tag}…"));
    let fetched = async {
        let archive = fetch(http, &url, MAX_ARCHIVE_BYTES, "an archive of Lanting").await?;
        let sums = fetch(
            http,
            &format!("{url}.sha256"),
            MAX_SUMS_BYTES,
            "a checksum file",
        )
        .await?;
        anyhow::Ok((archive, sums))
    }
    .await;
    let (archive, sums) = match fetched {
        Ok(fetched) => fetched,
        Err(e) => return failed(row, format!("{e:#}")),
    };
    let sums = String::from_utf8_lossy(&sums);
    match install(
        adapter, units, name, &tag, &archive, &sums, gateway_up, host, watch,
    )
    .await
    {
        Ok((status, result, left)) => {
            adapter.version = Some(tag.trim_start_matches('v').to_string());
            apart.extend(left);
            row.now(status, result)
        }
        Err(e) => failed(row, e),
    }
}

/// The report: a table of `rows` under `head`.
fn table(head: [&str; 4], rows: &[Row]) -> String {
    let cells: Vec<[&str; 4]> = std::iter::once(head)
        .chain(rows.iter().map(|r| {
            [
                r.name.as_str(),
                r.from.as_str(),
                r.to.as_str(),
                r.result.as_str(),
            ]
        }))
        .collect();
    let mut widths = [0; 3];
    for row in &cells {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let mut out = String::new();
    for row in &cells {
        for (width, cell) in widths.iter().copied().zip(row) {
            out.push_str(&format!("{cell:<width$}  "));
        }
        out.push_str(row[3]);
        out.push('\n');
    }
    out
}

/// What the adapters' step works on, gathered before the gateway's: the
/// list as read from `path`, the list with what was found added, the
/// adapters found but not managed with why, and why the list could not be
/// read.
#[derive(Debug)]
pub(crate) struct Gathered {
    path: PathBuf,
    read: Components,
    list: Components,
    unmanaged: Vec<(Adapter, String)>,
    unread: Option<String>,
}

/// Read the list at `path` and add what units in `unit_dirs` and `packs`
/// show; with `check`, a list that cannot be read is said, not an error.
pub(crate) fn gather(
    path: &Path,
    unit_dirs: &[&Path],
    packs: &Path,
    host: &impl Host,
    check: bool,
) -> anyhow::Result<Gathered> {
    let (read, unread) = match Components::read(path) {
        Ok(list) => (list, None),
        Err(e) if check => (Components::default(), Some(format!("{e:#}"))),
        Err(e) => return Err(e.context("--only gateway updates the gateway without it")),
    };
    let mut list = read.clone();
    let (found, rooted) = discover(unit_dirs, packs, host);
    let mut unmanaged = list.add(found);
    // A unit with its own root is said only when the list does not name it.
    let listed = |unit: &str| {
        list.adapters
            .iter()
            .flat_map(|a| &a.units)
            .any(|u| u == unit || host.exec(u).id == unit)
    };
    unmanaged.extend(
        rooted
            .into_iter()
            .filter(|(adapter, _)| !adapter.units.iter().any(|u| listed(u))),
    );
    Ok(Gathered {
        path: path.to_path_buf(),
        read,
        list,
        unmanaged,
        unread,
    })
}

/// The units, not a template's instances, that run the adapter's binary at
/// `binary`, as `lanting update` finds them: listed under it in the list at
/// `components`, or found in `unit_dirs`, by their own name; not those that
/// run a binary of their own inside another root.
pub(crate) fn units_running(
    components: &Path,
    unit_dirs: &[&Path],
    binary: &Path,
    host: &impl Host,
) -> Vec<String> {
    let Ok(gathered) = gather(components, unit_dirs, Path::new(""), host, true) else {
        return Vec::new();
    };
    let real = binary
        .canonicalize()
        .unwrap_or_else(|_| binary.to_path_buf());
    gathered
        .list
        .adapters
        .iter()
        .chain(gathered.unmanaged.iter().map(|(a, _)| a))
        .filter(|a| !a.skip && (a.binary == binary || a.binary == real))
        .flat_map(|a| units_of(a, &real, host).0)
        .collect()
}

/// The adapters' and packs' step of [`run`], after the gateway's (which
/// runs `gateway` now): a row for each, `packs` (those `lanting pack`
/// installed) in place of the packs of the list they are. The kinds of
/// adapter `lanting channel` installed on `channels` are updated as it
/// would, with the units of the list that run their binary; their template
/// too unless `templates_done` (by the `lanting` just put in place). The
/// list is written back when it changed, unless `check`.
async fn update_components(
    http: &reqwest::Client,
    github: &Github,
    mut gathered: Gathered,
    gateway: &str,
    gateway_up: bool,
    check: bool,
    host: &impl Host,
    watch: Watch,
    packs: &[crate::pack::Looked],
    channels: &crate::channel::Machine,
    templates_done: bool,
) -> Vec<Row> {
    let mut rows = Vec::new();
    if let Some(why) = &gathered.unread {
        rows.push(Row::new(
            "components.toml",
            "-",
            "-",
            Status::NotRead,
            &format!("not read: {why}"),
        ));
    }
    let kinds = channels.installed();
    // The units of the list that run a kind's binary, and whether the list
    // says to leave it alone.
    let mut of_kinds: Vec<(&str, Vec<String>, bool)> = kinds
        .iter()
        .map(|kind| (*kind, Vec::new(), false))
        .collect();
    for adapter in &mut gathered.list.adapters {
        if let Some((_, units, skip)) = of_kinds
            .iter_mut()
            .find(|(kind, ..)| channels.binary(kind) == adapter.binary)
        {
            *skip |= adapter.skip;
            if !adapter.skip && adapter.binary.exists() {
                let binary = adapter
                    .binary
                    .canonicalize()
                    .unwrap_or_else(|_| adapter.binary.clone());
                units.extend(units_of(adapter, &binary, host).0);
            }
            continue;
        }
        let (units, mut apart) = if adapter.skip || !adapter.binary.exists() {
            (Vec::new(), Vec::new())
        } else {
            let binary = adapter
                .binary
                .canonicalize()
                .unwrap_or_else(|_| adapter.binary.clone());
            units_of(adapter, &binary, host)
        };
        rows.push(
            adapter_step(
                http, github, adapter, &units, &mut apart, gateway, check, gateway_up, host, watch,
            )
            .await,
        );
        for result in apart {
            rows.push(Row::new(
                &adapter.name,
                "-",
                "-",
                Status::LeftAlone,
                &result,
            ));
        }
    }
    for (kind, units, skip) in &of_kinds {
        let row = crate::channel::update_step(
            channels,
            http,
            github,
            kind,
            units,
            *skip,
            !templates_done,
            gateway,
            check,
            gateway_up,
            host,
            watch,
        )
        .await;
        if !check
            && matches!(row.status, Status::Updated | Status::Installed)
            && let Some(listed) = gathered
                .list
                .adapters
                .iter_mut()
                .find(|a| a.binary == channels.binary(kind))
        {
            listed.version = Some(row.to.trim_start_matches('v').to_string());
        }
        rows.push(row);
    }
    for (adapter, why) in &gathered.unmanaged {
        rows.push(Row::new(
            &adapter.name,
            "-",
            "-",
            Status::NotManaged,
            &format!("not managed: {why}"),
        ));
    }
    for pack in &gathered.list.packs {
        let recorded = packs.iter().any(|installed| {
            (!pack.repo.is_empty() && installed.repository.as_deref() == Some(pack.repo.as_str()))
                || pack.name == installed.name
                || pack.name.strip_prefix("lanting-pack-") == Some(installed.name.as_str())
        });
        if recorded {
            continue;
        }
        let (status, result) = if pack.skip {
            (
                Status::Skipped,
                format!("skipped: skip = true in {COMPONENTS}"),
            )
        } else {
            (
                Status::NotUpdated,
                "not updated by lanting update: run its setup.sh".to_string(),
            )
        };
        rows.push(Row::new(
            &pack.name,
            pack.version.as_deref().unwrap_or("-"),
            "-",
            status,
            &result,
        ));
    }
    rows.extend(packs.iter().map(|pack| pack_row(pack, check)));
    if !check
        && gathered.list != gathered.read
        && let Err(e) = gathered.list.write(&gathered.path)
    {
        progress::warn(format!("{e:#}"));
    }
    rows
}

/// The row of `pack`, which `lanting pack` installed and updates; with
/// `check`, whether a newer release is out.
fn pack_row(pack: &crate::pack::Looked, check: bool) -> Row {
    use crate::pack::Latest;
    let name = pack
        .repository
        .as_deref()
        .and_then(repo_name)
        .unwrap_or(&pack.name);
    let from = pack.version.as_deref().unwrap_or("-");
    let run = format!("sudo lanting pack update {}", pack.name);
    match &pack.latest {
        Latest::Newer(tag) if check => Row::new(
            name,
            from,
            tag,
            Status::Newer,
            &format!("newer release out: {run}"),
        ),
        Latest::Newer(tag) => Row::new(
            name,
            from,
            tag,
            Status::NotUpdated,
            &format!("not updated by lanting update: {run}"),
        ),
        Latest::Current(tag) => Row::new(name, from, tag, Status::Current, "current"),
        Latest::FromFile => Row::new(
            name,
            from,
            "-",
            Status::NotUpdated,
            "installed from a file: lanting pack install a newer one",
        ),
        Latest::NoRelease => Row::new(
            name,
            from,
            "-",
            Status::Skipped,
            "skipped: it has no release",
        ),
        Latest::Unknown(why) => {
            Row::new(name, from, "-", Status::Skipped, &format!("skipped: {why}"))
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;

    fn archive(entries: &[(&str, tar::EntryType)]) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let gz = flate2::write::GzEncoder::new(&mut out, flate2::Compression::fast());
            let mut tar = tar::Builder::new(gz);
            for (path, kind) in entries {
                let body = format!("#!/bin/sh\necho {path}\n");
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(*kind);
                if kind.is_file() {
                    header.set_size(body.len() as u64);
                } else {
                    header.set_size(0);
                    header.set_link_name("/etc/passwd").unwrap();
                }
                header.set_mode(0o755);
                header.set_path(path).unwrap();
                header.set_cksum();
                let data: &[u8] = if kind.is_file() { body.as_bytes() } else { &[] };
                tar.append(&header, data).unwrap();
            }
            tar.into_inner().unwrap().finish().unwrap();
        }
        out
    }

    fn files(names: &[&str]) -> Vec<(String, tar::EntryType)> {
        names
            .iter()
            .map(|n| (format!("dist/{n}"), tar::EntryType::Regular))
            .collect()
    }

    fn of(entries: &[(String, tar::EntryType)]) -> Vec<u8> {
        let borrowed: Vec<(&str, tar::EntryType)> =
            entries.iter().map(|(p, k)| (p.as_str(), *k)).collect();
        archive(&borrowed)
    }

    #[test]
    fn the_unit_s_state_and_the_gateway_s_environment_are_read() {
        let shown = "NRestarts=2\nActiveState=activating\n";
        assert_eq!(parse_unit_state(shown), ("activating".to_string(), 2));
        assert_eq!(parse_unit_state(""), (String::new(), 0));
        assert_eq!(
            field("ActiveStateX=no\nActiveState=active", "ActiveState"),
            "active"
        );
        assert!(
            unit_up("active")
                && unit_up("activating")
                && !unit_up("inactive")
                && !unit_up("failed")
        );
        let (config, home) = environment_in(
            b"PATH=/bin\0LANTING_CONFIG=/etc/lanting/config.toml\0HOME=/root\0LANTING_CONFIGX=no",
        );
        assert_eq!(
            config.as_deref(),
            Some(std::ffi::OsStr::new("/etc/lanting/config.toml"))
        );
        assert_eq!(home.as_deref(), Some(std::ffi::OsStr::new("/root")));
        assert_eq!(environment_in(b""), (None, None));
    }

    #[test]
    fn one_update_runs_at_a_time() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let first = Updating::take(dir.path()).unwrap();
        let started = Instant::now();
        let err = Updating::take_within(dir.path(), Duration::from_millis(300)).expect_err("held");
        assert!(started.elapsed() >= Duration::from_millis(300), "waited");
        let pid = std::process::id();
        // This test's process is not a `lanting`, so its pid is not named.
        assert!(!err.to_string().contains("(pid"), "{err}");
        assert!(err.to_string().contains("try again"), "{err}");
        drop(first);
        let again = Updating::take(dir.path()).expect("let go when dropped");
        drop(again);
        // The lock goes with whoever held it: a file left behind, as one
        // killed mid-update leaves it, stops no update, and is made 0600.
        let path = dir.path().join(LOCK_FILE);
        std::fs::write(&path, "4242\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let held = Updating::take(dir.path()).expect("a stale file");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("{pid} lanting update\n")
        );
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // Nor does another open file description take it while it is held.
        let other = std::fs::File::open(&path).unwrap();
        assert!(matches!(
            other.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(held);
        other.try_lock().expect("free once dropped");
        // Held by a process that is gone (pid_max is far below it): no pid
        // is named.
        std::fs::write(&path, "999999999\n").unwrap();
        let err = Updating::take_within(dir.path(), Duration::ZERO).expect_err("held");
        assert!(!err.to_string().contains("(pid"), "{err}");
        assert!(err.to_string().contains("try again"), "{err}");
        // A lock let go within the wait is taken: something that only
        // looked whether an update runs does not turn one away.
        let looker = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(other);
        });
        let taken = Updating::take_within(dir.path(), Duration::from_secs(5));
        looker.join().unwrap();
        drop(taken.expect("taken once let go"));
        // The lock file of 0.4.1 and before is not this one.
        std::fs::write(dir.path().join(".lanting-update.lock"), "").unwrap();
        drop(Updating::take(dir.path()).expect("the old file stops nothing"));
        assert!(dir.path().join(".lanting-update.lock").exists(), "left");
    }

    #[test]
    fn the_binaries_are_unpacked_new_ones_too_the_gateway_last_and_nothing_else() {
        let to = tempfile::tempdir().unwrap();
        let mut names = BINARIES.to_vec();
        names.extend(["lanting-foo", "LICENSE", "lanting.service"]);
        let mut entries = files(&names);
        // What must not be taken: a link named as a binary, a path out.
        entries.push(("dist/lanting-bar".into(), tar::EntryType::Symlink));
        let got = unpack(&of(&entries), to.path(), &BINARIES).unwrap();
        assert_eq!(
            got,
            vec![
                "lanting",
                "lanting-foo",
                "lanting-init",
                "lanting-runtime",
                "lanting-gateway"
            ]
        );
        assert!(!to.path().join("LICENSE").exists());
        assert!(!to.path().join("lanting.service").exists());
        assert!(!to.path().join("lanting-bar").exists());
        let short = tempfile::tempdir().unwrap();
        assert!(
            unpack(&of(&files(&BINARIES[..3])), short.path(), &BINARIES).is_err(),
            "a missing binary"
        );
        assert!(!a_binary("lanting-../x") && !a_binary("lanting-") && !a_binary("lantingx"));
    }

    #[test]
    fn binaries_are_swapped_with_the_old_kept_and_put_back_as_they_were() {
        let dir = tempfile::tempdir().unwrap();
        let from = tempfile::tempdir().unwrap();
        for name in BINARIES {
            std::fs::write(dir.path().join(name), format!("old {name}")).unwrap();
        }
        // Left by an earlier update; not this run's to put back.
        std::fs::write(dir.path().join("lanting-foo.old"), "stale").unwrap();
        let mut names: Vec<String> = BINARIES.iter().map(|n| n.to_string()).collect();
        names.push("lanting-foo".into());
        for name in &names {
            std::fs::write(from.path().join(name), format!("new {name}")).unwrap();
        }
        let swapped = swap(dir.path(), from.path(), &names, false).unwrap();
        assert_eq!(swapped.added, vec!["lanting-foo".to_string()]);
        for name in &names {
            assert_eq!(
                std::fs::read_to_string(dir.path().join(name)).unwrap(),
                format!("new {name}")
            );
        }
        for name in BINARIES {
            assert_eq!(
                std::fs::read_to_string(dir.path().join(format!("{name}.old"))).unwrap(),
                format!("old {name}")
            );
        }
        restore(dir.path(), &swapped).unwrap();
        // Done again, every one is tried and the misses said together.
        let again = restore(dir.path(), &swapped).unwrap_err().to_string();
        assert!(
            again.contains("lanting-init") && again.contains("lanting-gateway"),
            "{again}"
        );
        for name in BINARIES {
            assert_eq!(
                std::fs::read_to_string(dir.path().join(name)).unwrap(),
                format!("old {name}")
            );
        }
        assert!(
            !dir.path().join("lanting-foo").exists(),
            "what it added is removed"
        );

        // One missing from what is installed: none is changed.
        std::fs::remove_file(from.path().join("lanting-init")).unwrap();
        assert!(swap(dir.path(), from.path(), &names, false).is_err());
        for name in BINARIES {
            assert_eq!(
                std::fs::read_to_string(dir.path().join(name)).unwrap(),
                format!("old {name}")
            );
            assert!(!dir.path().join(format!(".{name}.new")).exists());
        }
        assert!(!dir.path().join("lanting-foo").exists());
    }

    #[test]
    fn a_new_binary_keeps_the_old_one_s_mode_and_an_adapter_s_own_name_is_unpacked() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let from = tempfile::tempdir().unwrap();
        let old = dir.path().join("lanting-channel-x");
        std::fs::write(&old, "old").unwrap();
        std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o750)).unwrap();
        for name in ["lanting-channel-x", "lanting-channel-y"] {
            std::fs::write(from.path().join(name), "new").unwrap();
        }
        let names = vec![
            "lanting-channel-x".to_string(),
            "lanting-channel-y".to_string(),
        ];
        swap(dir.path(), from.path(), &names, true).unwrap();
        let mode = |name: &str| {
            std::fs::metadata(dir.path().join(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(mode("lanting-channel-x"), 0o750);
        assert_eq!(mode("lanting-channel-y"), 0o755, "none before it");
        // The gateway's binaries are 755, as before.
        swap(dir.path(), from.path(), &names, false).unwrap();
        assert_eq!(mode("lanting-channel-x"), 0o755);

        let to = tempfile::tempdir().unwrap();
        let entries = files(&["tg-bridge", "README"]);
        assert_eq!(
            unpack(&of(&entries), to.path(), &["tg-bridge"]).unwrap(),
            vec!["tg-bridge"]
        );
        assert!(unpack(&of(&entries), to.path(), &[]).unwrap().is_empty());
    }

    #[test]
    fn units_that_run_an_adapter_as_systemd_has_them_and_packs_are_found() {
        let shown = "Id=tg.service\nExecStart={ path=/usr/local/bin/lanting-channel-telegram ; \
                     argv[]=/usr/local/bin/lanting-channel-telegram --config /etc/c.toml ; \
                     ignore_errors=no ; pid=0 }\nExecStart={ path=/opt/y ; argv[]=/opt/y }\n";
        assert_eq!(
            parse_exec(&format!("{shown}RootDirectory=\nRootImage=\n")),
            Exec {
                id: "tg.service".to_string(),
                binaries: vec![
                    PathBuf::from("/usr/local/bin/lanting-channel-telegram"),
                    PathBuf::from("/opt/y")
                ],
                root: None,
            }
        );
        assert_eq!(parse_exec(""), Exec::default());
        let argv = "ExecStart={ path=/usr/bin/env ; argv[]=/usr/bin/env x                     --state-path=/usr/local/bin/lanting-channel-x ; ignore_errors=no }
";
        assert_eq!(
            parse_exec(argv).binaries,
            vec![PathBuf::from("/usr/bin/env")]
        );
        assert_eq!(
            parse_exec(&format!("{shown}RootDirectory=/srv/jail\nRootImage=\n")).root,
            Some("RootDirectory=/srv/jail".to_string())
        );
        assert_eq!(
            parse_exec(&format!("{shown}RootDirectory=\nRootImage=/srv/tg.raw\n")).root,
            Some("RootImage=/srv/tg.raw".to_string())
        );
        assert_eq!(parse_exec("RootDirectory=/\n").root, None, "the host's own");

        let etc = tempfile::tempdir().unwrap();
        let lib = tempfile::tempdir().unwrap();
        let mentions = "[Service]\nExecStart=/usr/local/bin/lanting-channel-telegram\n";
        for (dir, unit, text) in [
            (etc.path(), "tg.service", mentions),
            (etc.path(), "alias.service", mentions),
            (
                etc.path(),
                "tg2.service",
                "[Service]\nExecStart=/usr/bin/true\n",
            ),
            (
                etc.path(),
                "odd.service",
                "ExecStart=/opt/lanting-channel-odd\n",
            ),
            (
                etc.path(),
                "plain.service",
                "[Service]\nExecStart=/usr/bin/true\n",
            ),
            (etc.path(), "tpl@.service", mentions),
            (etc.path(), "dc.timer", mentions),
            (etc.path(), "jail.service", mentions),
            (
                lib.path(),
                "dc.service",
                "ExecStart=/usr/local/bin/lanting-channel-discord\n",
            ),
        ] {
            std::fs::write(dir.join(unit), text).unwrap();
        }
        // A drop-in that makes a unit run an adapter.
        std::fs::create_dir(etc.path().join("tg2.service.d")).unwrap();
        std::fs::write(
            etc.path().join("tg2.service.d/override.conf"),
            "[Service]\nExecStart=\nExecStart=/usr/local/bin/lanting-channel-telegram\n",
        )
        .unwrap();
        assert_eq!(
            candidate_units(&[etc.path(), lib.path()]),
            vec![
                "alias.service",
                "dc.service",
                "jail.service",
                "odd.service",
                "tg.service",
                "tg2.service"
            ]
        );

        let packs = tempfile::tempdir().unwrap();
        for dir in [
            "playwright-cli",
            "chromium",
            "ffmpeg",
            "watch",
            "maps",
            "empty",
        ] {
            std::fs::create_dir(packs.path().join(dir)).unwrap();
        }
        std::fs::write(packs.path().join("maps/SKILL.md"), "skill").unwrap();
        std::fs::write(packs.path().join("notes"), "a file").unwrap();

        let telegram = "/usr/local/bin/lanting-channel-telegram";
        let fake = Fake {
            execs: vec![
                ("tg.service", "tg.service", telegram),
                ("alias.service", "tg.service", telegram),
                ("tg2.service", "tg2.service", telegram),
                ("odd.service", "odd.service", "/opt/lanting-channel-odd"),
                (
                    "plain.service",
                    "plain.service",
                    "/usr/local/bin/lanting-channel-plain",
                ),
                (
                    "dc.service",
                    "dc.service",
                    "/usr/local/bin/lanting-channel-discord",
                ),
                ("jail.service", "jail.service", telegram),
            ],
            roots: vec![("jail.service", "RootDirectory=/srv/jail")],
            ..Fake::new(Path::new("/nonexistent"))
        };
        let (found, rooted) = discover(&[etc.path(), lib.path()], packs.path(), &fake);
        let adapters: Vec<(&str, &str, Vec<&str>)> = found
            .adapters
            .iter()
            .map(|a| {
                (
                    a.name.as_str(),
                    a.repo.as_str(),
                    a.units.iter().map(String::as_str).collect(),
                )
            })
            .collect();
        assert_eq!(
            adapters,
            vec![
                (
                    "lanting-channel-telegram",
                    "amplimit/lanting-channel-telegram",
                    vec!["tg.service", "tg2.service"]
                ),
                (
                    "lanting-channel-discord",
                    "amplimit/lanting-channel-discord",
                    vec!["dc.service"]
                ),
                ("lanting-channel-odd", "", vec!["odd.service"]),
            ]
        );
        let packs: Vec<(&str, &str)> = found
            .packs
            .iter()
            .map(|p| (p.name.as_str(), p.repo.as_str()))
            .collect();
        assert_eq!(
            packs,
            vec![
                ("lanting-pack-video", "amplimit/lanting-pack-video"),
                ("maps", ""),
                ("lanting-pack-browser", "amplimit/lanting-pack-browser")
            ]
        );

        // A unit that runs it inside another root is not one of telegram's.
        let rooted: Vec<(&str, Vec<&str>, &str)> = rooted
            .iter()
            .map(|(a, why)| {
                (
                    a.name.as_str(),
                    a.units.iter().map(String::as_str).collect(),
                    why.as_str(),
                )
            })
            .collect();
        assert_eq!(
            rooted,
            vec![(
                "lanting-channel-telegram",
                vec!["jail.service"],
                "jail.service runs it under RootDirectory=/srv/jail; list it in \
                 /etc/lanting/components.toml, with its binary as this machine has it, to update it"
            )]
        );

        // Only one in the releases' directory is taken without being listed.
        let mut list = Components::default();
        let unmanaged = list.add(found);
        assert_eq!(list.adapters.len(), 2);
        assert_eq!(unmanaged.len(), 1);
        assert_eq!(unmanaged[0].0.binary, Path::new("/opt/lanting-channel-odd"));
        assert_eq!(
            unmanaged[0].1,
            "/opt/lanting-channel-odd is not in /usr/local/bin; list it in \
             /etc/lanting/components.toml to update it"
        );
    }

    fn listed(name: &str, binary: &str, units: &[&str]) -> Adapter {
        Adapter {
            name: name.into(),
            repo: format!("amplimit/{name}"),
            binary: binary.into(),
            units: units.iter().map(|u| (*u).to_string()).collect(),
            version: None,
            skip: false,
        }
    }

    #[test]
    fn the_list_keeps_what_it_says_gains_what_was_found_and_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lanting/components.toml");
        assert_eq!(Components::read(&path).unwrap(), Components::default());
        let mut list = Components {
            adapters: vec![Adapter {
                name: "tg".into(),
                repo: String::new(),
                version: Some("0.2.9".into()),
                skip: true,
                ..listed(
                    "tg",
                    "/usr/local/bin/lanting-channel-telegram",
                    &["tg.service"],
                )
            }],
            packs: vec![Pack {
                name: "maps".into(),
                repo: "someone/maps".into(),
                path: "/opt/lanting/maps".into(),
                version: None,
                skip: false,
            }],
        };
        list.write(&path).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        assert_eq!(mode(&path), 0o600);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# The channel adapters") && text.contains("skip = true"));
        assert_eq!(Components::read(&path).unwrap(), list);

        list.add(Components {
            adapters: vec![
                listed(
                    "lanting-channel-telegram",
                    "/usr/local/bin/lanting-channel-telegram",
                    &["tg.service", "tg2.service"],
                ),
                listed(
                    "lanting-channel-discord",
                    "/usr/local/bin/lanting-channel-discord",
                    &["dc.service"],
                ),
            ],
            packs: vec![Pack {
                name: "other-name".into(),
                repo: String::new(),
                path: "/opt/lanting/maps".into(),
                version: None,
                skip: false,
            }],
        });
        assert_eq!(list.adapters.len(), 2);
        let tg = &list.adapters[0];
        assert_eq!(tg.name, "tg", "its name as listed");
        assert_eq!(tg.repo, "amplimit/lanting-channel-telegram");
        assert_eq!(tg.units, vec!["tg.service", "tg2.service"]);
        assert_eq!(tg.version.as_deref(), Some("0.2.9"));
        assert_eq!(list.packs.len(), 1, "the same pack by its path");

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        list.write(&path).unwrap();
        assert_eq!(mode(&path), 0o640, "an existing file's mode is kept");
        assert_eq!(Components::read(&path).unwrap(), list);

        assert!(Components::read(path.parent().unwrap()).is_err());
        std::fs::write(&path, "[[adapter]]\nname = 1\n").unwrap();
        assert!(Components::read(&path).is_err());
        std::fs::write(
            &path,
            "[[adapter]]\nname = \"x\"\nbinary = \"/usr/local/bin/x\"\nunit = \"x.service\"\n",
        )
        .unwrap();
        assert!(Components::read(&path).is_err(), "an unknown key");
    }

    #[test]
    fn a_release_is_installed_only_when_newer_and_the_gateway_is_new_enough() {
        for (notes, wanted) in [
            ("## Changes\n* Requires Lanting >= 0.2.12.\n", "0.2.12"),
            ("**Requires Lanting ≥ `v0.3.0`**", "0.3.0"),
            ("Requires: Lanting >= 0.2.13", "0.2.13"),
            (
                "This release requires Lanting >= 0.2.13 (for threads).",
                "0.2.13",
            ),
            ("requires lanting>=0.2.14", "0.2.14"),
            ("- Requires _Lanting_ 0.2.15 or later", "0.2.15"),
            ("Requires Lanting version 0.2.13", "0.2.13"),
            ("requires lanting 0.2.13", "0.2.13"),
            ("Requires Lanting v0.2.13+", "0.2.13"),
            ("Requires at least Lanting 0.2.16.", "0.2.16"),
            ("Requires Lanting version >= v0.2.17", "0.2.17"),
            ("Requires Lanting (>= 0.2.18)", "0.2.18"),
            (
                "This release requires Lanting at least version 0.2.19.",
                "0.2.19",
            ),
            (
                "Requires Lanting [v0.2.20](https://x/releases/v0.2.20)",
                "0.2.20",
            ),
            (
                "It requires a restart and requires Lanting >= 0.2.21",
                "0.2.21",
            ),
            ("Requires Lanting > 0.2.13", "0.2.14"),
            ("Requires Lanting gateway >= 0.2.14", "0.2.14"),
            ("Requires the Lanting gateway => 0.2.14", "0.2.14"),
            ("Requires:\n- Lanting >= 0.2.14\n- a bot token", "0.2.14"),
            (
                "## Requirements\n\n- Lanting ~0.2.14\n- Rust\n\n## Changes\n- Lanting 0.3.0 too",
                "0.2.14",
            ),
            ("Requires Lanting:\n1. 0.2.14 or later", "0.2.14"),
            ("Minimum Lanting version: 0.2.14", "0.2.14"),
            ("Needs Lanting ^0.2.14", "0.2.14"),
            ("需要 Lanting ≧ 0.2.14", "0.2.14"),
            ("要求Lanting版本 v0.2.14", "0.2.14"),
            (
                "Requires Lanting 0.2.12\nRequires Lanting >= 0.2.14",
                "0.2.14",
            ),
            ("Requires Lanting >= 0.2.12, < 0.3.0", "0.2.12"),
            ("Requires Lanting 0.2.12 up to 0.2.20", "0.2.12"),
            // Only the version right after Lanting is what it asks for.
            (
                "Needs Rust 1.85.0 to build; works with Lanting 0.2.10",
                "0.2.10",
            ),
            ("Requires Lanting 0.2.14, tested on 0.2.30", "0.2.14"),
            (
                "Requires Lanting 0.2.14 or later (0.2.16 recommended)",
                "0.2.14",
            ),
            ("Requires Lanting 0.2.14 to 0.2.99", "0.2.14"),
            ("Requires Lanting 0.2.14 - 0.2.99", "0.2.14"),
            ("Requires Lanting between 0.2.14 and 0.3.0", "0.2.14"),
            ("Requires Lanting 0.2.14 or 0.3.0", "0.2.14"),
            ("Requires Lanting >= 0.2.14 (Lanting's new API)", "0.2.14"),
            ("Requires:\n\n- Lanting >= 0.2.14", "0.2.14"),
            ("Requires:\nSee below\n- Lanting >= 0.2.14", "0.2.14"),
            ("Requires:\n\nSee below\n- Lanting >= 0.2.14", "0.2.14"),
            ("Requires Lanting-0.2.14", "0.2.14"),
            ("Requires Lanting-v0.2.14+", "0.2.14"),
            ("Requires Lanting 0.2.14+", "0.2.14"),
        ] {
            assert_eq!(requires(notes), Some(Ok(wanted.to_string())), "{notes}");
        }
        // A line that asks but names no version skips the release, even
        // when it did not mean to.
        for unreadable in [
            "Requires Lanting >= soon",
            "Requires Lanting version next",
            "Requires at least Lanting v2",
            "This requires Lanting to restart.",
            "Requires Lanting version checks to pass",
            "Requires Lanting version checks to pass (from 0.2.12)",
            "requires Lanting 1.0.0-beta",
            "Requires Lanting 0.2.14+build.5",
            "Requires Lanting 0.2.14-0.2.99",
        ] {
            assert_eq!(
                requires(unreadable),
                Some(Err(unreadable.to_string())),
                "{unreadable}"
            );
        }
        assert_eq!(
            requires("Requires Lanting >= 0.2.12\n## Requirements\n- Lanting, running"),
            Some(Err("- Lanting, running".to_string()))
        );
        assert_eq!(
            requires("Requires Lanting:\n- a bot token\n\nThanks"),
            Some(Err("Requires Lanting:".to_string())),
            "its list names no version"
        );
        assert_eq!(requires(""), None);
        assert_eq!(requires("Works with any Lanting"), None);
        for unrelated in [
            "Logging in requires lanting-gateway auth.",
            "Prerequires lanting >= 0.2.12",
            "Requireslanting >= 0.2.12",
            "No longer requires Lanting 0.3.0",
            "Lanting 0.2.12 is not required",
            "不再需要 Lanting 0.3.0",
            "## Requirements\n- Rust 1.80",
            "Requires:\n- a bot token\n\n- Lanting 0.3.0 is out",
            "## Changes\n- Works with Lanting 0.3.0",
            "Lanting 0.2.13 requires a restart",
            // A list closed by a blank line after its text, or by bold.
            "Requirements:\nNone beyond the last release.\n\nWhat changed\n- Lanting 0.2.99 support for \
             threads",
            "Requires:\n**What changed**\n- Lanting 0.2.99 support for threads",
            "Requires:\n\n**Full Changelog**: https://x/compare/v0.2.13...v0.2.14\n- Lanting 0.2.99 \
             support for threads",
        ] {
            assert_eq!(requires(unrelated), None, "{unrelated}");
        }
        assert_eq!(
            requires("Requires lanting-gateway auth\nRequires Lanting >= 0.2.12"),
            Some(Ok("0.2.12".to_string())),
            "a later line still says"
        );

        assert_eq!(plan(Some("0.2.11"), "v0.2.11", "", "0.2.12"), Plan::Current);
        assert_eq!(plan(Some("0.2.12"), "v0.2.11", "", "0.2.12"), Plan::Current);
        assert_eq!(plan(Some("0.2.9"), "v0.2.11", "", "0.2.12"), Plan::Install);
        assert_eq!(plan(None, "v0.2.11", "", "0.2.12"), Plan::Install);
        assert_eq!(
            plan(
                Some("0.2.9"),
                "v0.2.13",
                "Requires Lanting >= 0.2.13",
                "0.2.12"
            ),
            Plan::Skip("v0.2.13 needs Lanting 0.2.13 or later".into())
        );
        assert_eq!(
            plan(
                Some("0.2.9"),
                "v0.2.13",
                "Requires Lanting >= 0.2.12",
                "0.2.12"
            ),
            Plan::Install
        );
        assert!(matches!(
            plan(Some("0.2.9"), "v0.2.13", "Requires Lanting >= next", "0.2.12"),
            Plan::Skip(why) if why.contains("cannot be read")
        ));
        assert_eq!(
            version_in("lanting-channel-telegram 0.2.11\n"),
            Some("0.2.11".into())
        );
        assert_eq!(version_in("error: unexpected argument"), None);
        assert_eq!(
            repo_name("amplimit/lanting-channel-lark"),
            Some("lanting-channel-lark")
        );
        for bad in ["", "amplimit", "a/b/c", "../x", "a/..", "a/b?c"] {
            assert_eq!(repo_name(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_lock_this_user_cannot_open_says_to_run_as_root() {
        use std::os::unix::fs::PermissionsExt as _;

        // SAFETY: geteuid has no preconditions and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            return; // root opens it anyway
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o500)).unwrap();
        let err = Updating::take(dir.path()).expect_err("not writable");
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(err.to_string().contains("sudo lanting update"), "{err}");
    }

    #[test]
    fn there_must_be_room_before_anything_is_changed() {
        const GB: u64 = 1024 * MIB;
        assert_eq!(backup_need(GB, 3 * GB), 4 * GB + 256 * MIB);
        assert_eq!(archive_estimate(Some(10 * GB), || unreachable!()), 12 * GB);
        assert_eq!(
            archive_estimate(Some(GB / 2), || unreachable!()),
            GB / 2 + GB / 10
        );
        assert_eq!(archive_estimate(None, || 7 * GB), 7 * GB);
        assert_eq!(binaries_need(100 * MIB), 150 * MIB + 64 * MIB);

        let need = |what, at: &str, bytes| Need {
            what,
            at: PathBuf::from(at),
            bytes,
        };
        let needs = [
            need("the backup", "/root", 3 * GB),
            need("unpacking the release", "/tmp", 200 * MIB),
            need("the new binaries", "/usr/local/bin", 200 * MIB),
        ];
        // One filesystem for all: they add up.
        let one = |free: u64| move |_: &Path| Ok((1, free));
        assert!(enough_space(&needs, one(4 * GB)).is_ok());
        let err = enough_space(&needs, one(3 * GB)).unwrap_err();
        assert!(err.contains("nothing was changed"), "{err}");
        assert!(err.contains("3472 MB"), "{err}");
        assert!(err.contains("3072 MB is free"), "{err}");
        // /tmp on a filesystem of its own, too small.
        let apart = |path: &Path| {
            Ok(if path == Path::new("/tmp") {
                (2, 100 * MIB)
            } else {
                (1, 10 * GB)
            })
        };
        let err = enough_space(&needs, apart).unwrap_err();
        assert!(err.contains("unpacking the release in /tmp"), "{err}");
        assert!(!err.contains("the backup"), "{err}");
        let unknown = |_: &Path| Err(std::io::Error::other("gone"));
        assert!(enough_space(&needs, unknown).is_err());
        assert!(enough_space(&[], unknown).is_ok());
    }

    #[test]
    fn the_room_needed_is_read_from_what_is_there() {
        let host = tempfile::tempdir().unwrap();
        let install = crate::backup::Install {
            db: host.path().join("data/lanting.db"),
            workspaces: host.path().join("data/agents"),
            config: host.path().join("config.toml"),
        };
        std::fs::create_dir_all(install.workspaces.join("a1/db")).unwrap();
        std::fs::create_dir_all(install.workspaces.join("a2/workspace")).unwrap();
        std::fs::write(&install.db, vec![0; 1000]).unwrap();
        std::fs::write(host.path().join("data/lanting.db-wal"), vec![0; 100]).unwrap();
        std::fs::write(install.workspaces.join("a1/db/agent.db"), vec![0; 10]).unwrap();
        std::fs::write(install.workspaces.join("a2/workspace/agent.db"), vec![0; 1]).unwrap();
        assert_eq!(crate::backup::databases_bytes(&install), 1111);
        // What a first backup holds: the files too, not what links lead to.
        std::fs::write(
            install.workspaces.join("a2/workspace/notes.txt"),
            vec![0; 50],
        )
        .unwrap();
        let big = host.path().join("big");
        std::fs::write(&big, vec![0; 4096]).unwrap();
        std::os::unix::fs::symlink(&big, install.workspaces.join("a2/workspace/big")).unwrap();
        assert_eq!(crate::backup::contents_bytes(&install), 1161);
        // A sparse file a backup leaves out counts for nothing, however
        // long it says it is.
        let sparse = std::fs::File::create(install.workspaces.join("a2/workspace/huge")).unwrap();
        sparse.set_len(16 * 1024 * MIB).unwrap();
        drop(sparse);
        assert_eq!(crate::backup::contents_bytes(&install), 1161);
        let backups = host.path().join("home");
        std::fs::create_dir(&backups).unwrap();
        assert_eq!(crate::backup::newest_bytes(&backups), None);
        std::fs::write(
            backups.join("lanting-backup-20261201-000000.tar.gz"),
            vec![0; 7],
        )
        .unwrap();
        std::fs::write(
            backups.join("lanting-backup-20261202-000000.tar.gz"),
            vec![0; 5],
        )
        .unwrap();
        std::fs::write(backups.join("lanting-backup-x.tar.gz"), vec![0; 99]).unwrap();
        assert_eq!(crate::backup::newest_bytes(&backups), Some(5));
        let bin = host.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        for (name, len) in [
            ("lanting", 10),
            ("lanting-gateway", 20),
            ("lanting.old", 400),
        ] {
            std::fs::write(bin.join(name), vec![0; len]).unwrap();
        }
        let needs = space_needs(&install, Some(&backups), Some(&bin));
        assert_eq!(
            needs,
            [
                Need {
                    what: "the backup",
                    at: backups.clone(),
                    bytes: backup_need(1111, 6),
                },
                Need {
                    what: "unpacking the release",
                    at: std::env::temp_dir(),
                    bytes: binaries_need(30),
                },
                Need {
                    what: "the new binaries",
                    at: bin.clone(),
                    bytes: binaries_need(30),
                },
            ]
        );
        assert_eq!(space_needs(&install, None, None), []);
        let (dev, free) = free_space(host.path()).unwrap();
        assert!(dev > 0 || free > 0);
    }

    #[test]
    fn a_run_from_the_dashboard_ends_before_its_lock_goes() {
        let dir = tempfile::tempdir().unwrap();
        let updating = Updating::take(dir.path()).unwrap();
        let path = dir.path().join(LOCK_FILE);
        let ended = std::cell::Cell::new(false);
        let result = end_holding(updating, Err(anyhow!("failed")), |result| {
            assert!(result.is_err());
            let other = std::fs::File::open(&path).unwrap();
            assert!(
                matches!(other.try_lock(), Err(std::fs::TryLockError::WouldBlock)),
                "held while the end is written"
            );
            ended.set(true);
        });
        assert!(ended.get());
        assert!(result.is_err(), "the result as it was");
        let other = std::fs::File::open(&path).unwrap();
        other.try_lock().expect("let go after");
    }

    #[test]
    fn the_dashboard_installs_only_a_newer_release_on_a_unit_it_may() {
        let config = Path::new("/root/.config/lanting/config.toml");
        let home = std::ffi::OsStr::new("/root");
        assert_eq!(
            dashboard_home(true, config, Some(7), Some(home)).unwrap(),
            Path::new("/root")
        );
        let refused = |allowed, pid, home| {
            dashboard_home(allowed, config, pid, home)
                .unwrap_err()
                .to_string()
        };
        assert!(refused(false, Some(7), Some(home)).contains("update_from_dashboard = false"));
        assert!(refused(true, None, Some(home)).contains("does not run as the systemd unit"));
        assert!(refused(true, Some(7), None).contains("sets no HOME"));
        assert!(refused(true, Some(7), Some(std::ffi::OsStr::new(""))).contains("sets no HOME"));

        assert!(dashboard_installs("0.4.1", "v0.4.2").unwrap());
        assert!(
            !dashboard_installs("0.4.2", "v0.4.2").unwrap(),
            "runs already"
        );
        let older = dashboard_installs("0.4.2", "v0.4.1").unwrap_err();
        assert!(older.to_string().contains("no older release"), "{older}");
        for (current, tag) in [("0.4.2-dev", "v0.4.2"), ("0.4.1", "latest"), ("", "v0.4.2")] {
            let err = dashboard_installs(current, tag).unwrap_err();
            assert!(
                err.to_string().contains("cannot tell"),
                "{current} {tag}: {err}"
            );
        }
    }

    #[test]
    fn the_check_is_written_as_json() {
        let rows = [
            Row::new(
                "gateway",
                "0.4.1",
                "v0.4.2",
                Status::Newer,
                "newer release out",
            ),
            Row::new(
                "lanting-channel-lark",
                "0.2.9",
                "-",
                Status::Failed,
                "failed: x",
            ),
            Row::new(
                "lanting-pack-browser",
                "-",
                "-",
                Status::NotUpdated,
                "not updated",
            ),
            Row::new("components.toml", "-", "-", Status::NotRead, "not read: x"),
        ];
        let json: serde_json::Value = serde_json::from_str(&checked_json(&rows).unwrap()).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "format": 1,
                "gateway": {
                    "installed": "0.4.1",
                    "latest": "v0.4.2",
                    "newer": true,
                    "status": "newer",
                },
                "components": [
                    {
                        "component": "gateway",
                        "installed": "0.4.1",
                        "latest": "v0.4.2",
                        "status": "newer",
                        "result": "newer release out",
                        "failed": false,
                    },
                    {
                        "component": "lanting-channel-lark",
                        "installed": "0.2.9",
                        "latest": null,
                        "status": "failed",
                        "result": "failed: x",
                        "failed": true,
                    },
                    {
                        "component": "lanting-pack-browser",
                        "installed": null,
                        "latest": null,
                        "status": "not_updated",
                        "result": "not updated",
                        "failed": false,
                    },
                    {
                        "component": "components.toml",
                        "installed": null,
                        "latest": null,
                        "status": "not_read",
                        "result": "not read: x",
                        "failed": false,
                    },
                ],
            })
        );
        let current = [Row::new(
            "gateway",
            "0.4.2",
            "v0.4.2",
            Status::Current,
            "current",
        )];
        let json: serde_json::Value =
            serde_json::from_str(&checked_json(&current).unwrap()).unwrap();
        assert_eq!(json["gateway"]["newer"], false);
        assert_eq!(json["gateway"]["status"], "current");
        assert_eq!(json["components"].as_array().unwrap().len(), 1);
        assert!(checked_json(&[]).is_err());
        // The words stay as they are written.
        let words = [
            (Status::Newer, "newer"),
            (Status::Current, "current"),
            (Status::Updated, "updated"),
            (Status::Installed, "installed"),
            (Status::Skipped, "skipped"),
            (Status::Failed, "failed"),
            (Status::NotManaged, "not_managed"),
            (Status::NotUpdated, "not_updated"),
            (Status::NotRead, "not_read"),
            (Status::LeftAlone, "left_alone"),
        ];
        for (status, word) in words {
            assert_eq!(serde_json::to_value(status).unwrap(), word);
        }
    }

    #[tokio::test]
    async fn packs_lanting_pack_installed_are_shown_in_place_of_the_list_s() {
        use crate::pack::{Latest, Looked};
        let listed = |name: &str, dir: &str| Pack {
            name: format!("lanting-pack-{name}"),
            repo: format!("amplimit/lanting-pack-{name}"),
            path: PathBuf::from(format!("/opt/lanting/{dir}")),
            version: None,
            skip: false,
        };
        let list = Components {
            adapters: Vec::new(),
            packs: vec![
                listed("browser", "playwright-cli"),
                listed("video", "ffmpeg"),
            ],
        };
        let gathered = Gathered {
            path: PathBuf::from("/nonexistent/components.toml"),
            read: list.clone(),
            list,
            unmanaged: Vec::new(),
            unread: None,
        };
        let packs = vec![
            Looked {
                name: "browser".into(),
                repository: Some("amplimit/lanting-pack-browser".into()),
                version: Some("0.1.0".into()),
                latest: Latest::Newer("v0.2.0".into()),
            },
            Looked {
                name: "local".into(),
                repository: None,
                version: Some("1.0.0".into()),
                latest: Latest::FromFile,
            },
            Looked {
                name: "broken".into(),
                repository: None,
                version: None,
                latest: Latest::Unknown("its record cannot be read: x".into()),
            },
        ];
        let fake = Fake::new(Path::new("/nonexistent/lanting-channel-x"));
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let rows = update_components(
            &http,
            &Github::default(),
            gathered,
            "0.4.3",
            false,
            true,
            &fake,
            QUICK,
            &packs,
            &crate::channel::Machine::in_dir(Path::new("/nonexistent"), &[]),
            false,
        )
        .await;
        let got: Vec<(&str, &str, &str, Status, &str)> = rows
            .iter()
            .map(|r| {
                (
                    r.name.as_str(),
                    r.from.as_str(),
                    r.to.as_str(),
                    r.status,
                    r.result.as_str(),
                )
            })
            .collect();
        assert_eq!(
            got,
            vec![
                (
                    "lanting-pack-video",
                    "-",
                    "-",
                    Status::NotUpdated,
                    "not updated by lanting update: run its setup.sh"
                ),
                (
                    "lanting-pack-browser",
                    "0.1.0",
                    "v0.2.0",
                    Status::Newer,
                    "newer release out: sudo lanting pack update browser"
                ),
                (
                    "local",
                    "1.0.0",
                    "-",
                    Status::NotUpdated,
                    "installed from a file: lanting pack install a newer one"
                ),
                (
                    "broken",
                    "-",
                    "-",
                    Status::Skipped,
                    "skipped: its record cannot be read: x"
                ),
            ]
        );
        let row = pack_row(&packs[0], false);
        assert_eq!(
            (row.status, row.result.as_str()),
            (
                Status::NotUpdated,
                "not updated by lanting update: sudo lanting pack update browser"
            )
        );
        let current = Looked {
            latest: Latest::Current("v0.1.0".into()),
            ..packs[0].clone()
        };
        assert_eq!(pack_row(&current, true).status, Status::Current);
    }

    #[test]
    fn the_report_is_a_table() {
        let failed = Row::new(
            "lanting-channel-lark",
            "0.2.9",
            "v0.2.11",
            Status::Failed,
            "failed: x",
        );
        let updated = Row::new("gateway", "0.2.11", "v0.2.12", Status::Updated, "updated");
        let rows = [updated, failed];
        assert_eq!(
            table(["component", "from", "to", "result"], &rows),
            "component             from    to       result\n\
             gateway               0.2.11  v0.2.12  updated\n\
             lanting-channel-lark  0.2.9   v0.2.11  failed: x\n"
        );
    }

    /// A machine whose adapter units run a binary that holds its version as
    /// text. On the new binary (not `old`), the units in `failing` fail,
    /// systemd restarts them on its own with `flapping`, and they connect
    /// only with `connects`. They run `elsewhere` when it is set, ran
    /// before when `running`, and the old binary goes missing on the first
    /// restart with `lose_old`. For the first `executor` looks after each
    /// restart, the process is still systemd's. With `inside`, the binary
    /// is seen at that path, as from a unit's own root; the units in
    /// `apart` run another file at the binary's path (those in `after` once
    /// restarted), and until a restart those in `pids` run as that process
    /// (none, stopped, for 0).
    /// `execs` are the units' `ExecStart=`, and `roots` their
    /// `RootDirectory=` or `RootImage=`.
    struct Fake {
        binary: PathBuf,
        old: &'static str,
        failing: Vec<&'static str>,
        flapping: bool,
        connects: bool,
        running: bool,
        elsewhere: Option<PathBuf>,
        inside: Option<PathBuf>,
        lose_old: bool,
        executor: u32,
        looks: std::cell::Cell<u32>,
        execs: Vec<(&'static str, &'static str, &'static str)>,
        roots: Vec<(&'static str, &'static str)>,
        apart: Vec<&'static str>,
        pids: Vec<(&'static str, u32)>,
        after: Vec<&'static str>,
        restarted: std::cell::RefCell<Vec<String>>,
    }

    impl Fake {
        fn new(binary: &Path) -> Self {
            Self {
                binary: binary.to_path_buf(),
                old: "0.2.9",
                failing: Vec::new(),
                flapping: false,
                connects: true,
                running: true,
                elsewhere: None,
                inside: None,
                lose_old: false,
                executor: 0,
                looks: std::cell::Cell::new(0),
                execs: Vec::new(),
                roots: Vec::new(),
                apart: Vec::new(),
                pids: Vec::new(),
                after: Vec::new(),
                restarted: std::cell::RefCell::new(Vec::new()),
            }
        }

        fn installed(&self) -> String {
            std::fs::read_to_string(&self.binary)
                .unwrap_or_default()
                .trim()
                .to_string()
        }

        fn fresh(&self) -> bool {
            self.installed() != self.old
        }
    }

    impl Host for Fake {
        fn version(&self, binary: &Path, _unprivileged: bool) -> Option<String> {
            version_in(&std::fs::read_to_string(binary).ok()?)
        }

        fn capabilities(&self, _binary: &Path) -> Option<String> {
            None
        }

        fn exit_status(&self, _unit: &str, _invocation: &str) -> Option<i32> {
            None
        }

        fn exec(&self, unit: &str) -> Exec {
            self.execs.iter().find(|(u, ..)| *u == unit).map_or_else(
                Exec::default,
                |(_, id, binary)| Exec {
                    id: (*id).to_string(),
                    binaries: vec![PathBuf::from(binary)],
                    root: self
                        .roots
                        .iter()
                        .find(|(u, _)| *u == unit)
                        .map(|(_, root)| (*root).to_string()),
                },
            )
        }

        fn show(&self, unit: &str) -> Shown {
            let started = !self.restarted.borrow().is_empty();
            let before = self
                .pids
                .iter()
                .find(|(u, _)| !started && *u == unit)
                .map(|(_, pid)| *pid);
            let state = if !started {
                if self.running && before != Some(0) {
                    "active"
                } else {
                    "inactive"
                }
            } else if self.fresh() && self.failing.contains(&unit) {
                "failed"
            } else {
                "active"
            };
            Shown {
                state: state.into(),
                restarts: u64::from(started && self.fresh() && self.flapping),
                invocation: format!("{:032x}", self.restarted.borrow().len()),
                pid: if self.apart.contains(&unit) || (started && self.after.contains(&unit)) {
                    APART
                } else {
                    before.unwrap_or(42)
                },
            }
        }

        fn restart(&self, unit: &str) -> anyhow::Result<u64> {
            if self.lose_old {
                let _ =
                    std::fs::remove_file(self.binary.with_file_name("lanting-channel-test.old"));
            }
            self.restarted.borrow_mut().push(unit.to_string());
            self.looks.set(0);
            Ok(0)
        }

        fn logged(&self, _invocation: &str, line: &str) -> bool {
            line == CONNECTED && (self.connects || !self.fresh())
        }

        fn exe(&self, pid: u32, binary: &Path) -> Option<(PathBuf, bool)> {
            let old = self.binary.with_file_name("lanting-channel-test.old");
            match pid {
                APART => return Some((self.binary.clone(), false)),
                DELETED => {
                    return Some((format!("{} (deleted)", self.binary.display()).into(), false));
                }
                OLDER => return Some(("/srv/bind/lanting-channel-test".into(), binary == old)),
                _ => {}
            }
            let looks = self.looks.get();
            self.looks.set(looks + 1);
            if looks < self.executor {
                return Some((EXECUTOR.into(), false));
            }
            Some(match &self.elsewhere {
                Some(path) => (path.clone(), false),
                None => (
                    self.inside.clone().unwrap_or_else(|| self.binary.clone()),
                    binary == self.binary,
                ),
            })
        }

        fn daemon_reload(&self) -> anyhow::Result<()> {
            Ok(())
        }
    }

    const EXECUTOR: &str = "/usr/lib/systemd/systemd-executor";

    /// The process of a unit in [`Fake::apart`].
    const APART: u32 = 43;

    /// A process that runs the binary before it was replaced, read as
    /// deleted, and one that runs it as `<binary>.old`, seen from its root.
    const DELETED: u32 = 44;
    const OLDER: u32 = 45;

    /// `/bin/sh` running the script `body`, kept at `dir/name`: as a binary
    /// is asked what it is, with the script's path as what it is asked.
    fn shell(dir: &Path, name: &str, body: &str) -> (PathBuf, String) {
        let path = dir.join(name);
        std::fs::write(&path, format!("{body}\n")).unwrap();
        (PathBuf::from("/bin/sh"), path.to_str().unwrap().to_string())
    }

    #[test]
    fn a_binary_asked_what_it_is_runs_alone_from_the_root_and_is_cut_short() {
        let dir = tempfile::tempdir().unwrap();
        // From /, with PATH alone of the environment.
        let (sh, says) = shell(dir.path(), "says", "echo \"x 1.2.3 ${HOME:-none} $(pwd)\"");
        assert_eq!(
            printed(&sh, &says, false, ASKED_WITHIN, ASKED_BYTES),
            Some((true, "x 1.2.3 none /\n".to_string()))
        );
        let (sh, fails) = shell(dir.path(), "fails", "echo nope; exit 2");
        assert_eq!(
            printed(&sh, &fails, false, ASKED_WITHIN, ASKED_BYTES),
            Some((false, "nope\n".to_string()))
        );

        // Still running once the time is up: killed, and nothing said.
        let (sh, runs) = shell(dir.path(), "runs", "echo x 1.0.0; sleep 30");
        let started = Instant::now();
        assert_eq!(
            printed(&sh, &runs, false, Duration::from_millis(300), ASKED_BYTES),
            None
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );

        // Gone, leaving a process that holds its output open: that one is
        // killed with it, and its output is not waited for.
        let (sh, leaves) = shell(dir.path(), "leaves", "echo x 1.0.0; sleep 30 & exit 0");
        let started = Instant::now();
        assert_eq!(
            printed(&sh, &leaves, false, Duration::from_secs(20), ASKED_BYTES),
            Some((true, "x 1.0.0\n".to_string()))
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );

        // Up to the cap, what it says; past it, nothing.
        let (sh, some) = shell(dir.path(), "some", "head -c 1000 /dev/zero | tr '\\0' x");
        assert_eq!(
            printed(&sh, &some, false, ASKED_WITHIN, 1000).map(|(_, out)| out.len()),
            Some(1000)
        );
        let (sh, much) = shell(dir.path(), "much", "head -c 100000 /dev/zero | tr '\\0' x");
        assert_eq!(printed(&sh, &much, false, ASKED_WITHIN, ASKED_BYTES), None);
    }

    #[test]
    fn the_exit_status_of_a_run_is_read_from_what_systemd_logged() {
        let entry = |fields: &str| format!("__CURSOR=x\n{fields}\n\n");
        let exported = [
            entry(
                "MESSAGE=a.service: Main process exited, code=exited, status=75/TEMPFAIL\n\
                 EXIT_CODE=exited\nEXIT_STATUS=75",
            ),
            entry("MESSAGE=a.service: Failed with result 'exit-code'."),
        ]
        .concat();
        assert_eq!(exit_status_in(&exported), Some(TEMPFAIL));
        // An older systemd says it in the message alone.
        assert_eq!(
            exit_status_in(&entry(
                "MESSAGE=a.service: Main process exited, code=exited, status=1/FAILURE"
            )),
            Some(1)
        );
        // Killed by a signal: no exit status.
        assert_eq!(
            exit_status_in(&entry(
                "MESSAGE=a.service: Main process exited, code=killed, status=9/KILL\n\
                 EXIT_CODE=killed\nEXIT_STATUS=9"
            )),
            None
        );
        assert_eq!(exit_status_in(""), None);
    }

    const QUICK: Watch = Watch {
        settle: Duration::ZERO,
        within: Duration::from_millis(30),
        poll: Duration::from_millis(1),
        restarts: 0,
    };

    /// The archive of an adapter's release `version` and its checksum.
    fn release_of(version: &str) -> (Vec<u8>, String) {
        let mut out = Vec::new();
        {
            let gz = flate2::write::GzEncoder::new(&mut out, flate2::Compression::fast());
            let mut tar = tar::Builder::new(gz);
            for (path, body) in [
                ("lanting-channel-test", version),
                ("config.example.toml", "x"),
            ] {
                let mut header = tar::Header::new_gnu();
                header.set_size(body.len() as u64);
                header.set_mode(0o755);
                header.set_path(path).unwrap();
                header.set_cksum();
                tar.append(&header, body.as_bytes()).unwrap();
            }
            tar.into_inner().unwrap().finish().unwrap();
        }
        let sum = crate::download::sha256_hex(&out);
        (out, sum)
    }

    /// An adapter installed at version 0.2.9 in `dir`, with the archive and
    /// checksum of its release `version`.
    fn adapter_at(dir: &Path, version: &str) -> (Adapter, Vec<u8>, String) {
        let binary = dir.canonicalize().unwrap().join("lanting-channel-test");
        std::fs::write(&binary, "0.2.9").unwrap();
        let (archive, sum) = release_of(version);
        let adapter = Adapter {
            binary,
            ..listed("lanting-channel-test", "", &["test.service"])
        };
        (adapter, archive, sum)
    }

    async fn install_on(
        fake: &Fake,
        adapter: &Adapter,
        archive: &[u8],
        sums: &str,
        gateway_up: bool,
        watch: Watch,
    ) -> Result<String, String> {
        let (units, _) = units_of(adapter, &adapter.binary, fake);
        install(
            adapter,
            &units,
            "lanting-channel-test",
            "v0.2.11",
            archive,
            sums,
            gateway_up,
            fake,
            watch,
        )
        .await
        .map(|(_, done, apart)| {
            std::iter::once(done)
                .chain(apart)
                .collect::<Vec<_>>()
                .join("\n")
        })
    }

    #[tokio::test]
    async fn an_adapter_is_installed_restarted_and_kept_when_it_comes_up() {
        let dir = tempfile::tempdir().unwrap();
        let (adapter, archive, sums) = adapter_at(dir.path(), "0.2.11");
        let fake = Fake::new(&adapter.binary);
        let watch = Watch {
            settle: Duration::from_millis(20),
            within: Duration::from_millis(500),
            poll: Duration::from_millis(1),
            restarts: 0,
        };
        let started = Instant::now();
        assert_eq!(
            install_on(&fake, &adapter, &archive, &sums, true, watch).await,
            Ok("updated".into())
        );
        assert!(started.elapsed() >= watch.settle, "watched for a while");
        assert_eq!(fake.installed(), "0.2.11");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("lanting-channel-test.old")).unwrap(),
            "0.2.9"
        );
        assert_eq!(*fake.restarted.borrow(), vec!["test.service"]);
        assert!(!dir.path().join("config.example.toml").exists());

        // A unit that does not run is not started.
        let (adapter, archive, sums) = adapter_at(dir.path(), "0.2.11");
        let fake = Fake {
            running: false,
            ..Fake::new(&adapter.binary)
        };
        assert_eq!(
            install_on(&fake, &adapter, &archive, &sums, true, QUICK).await,
            Ok("installed; no unit of it runs".into())
        );
        assert_eq!(fake.installed(), "0.2.11");
        assert!(fake.restarted.borrow().is_empty());

        // With no gateway answering, it need not connect.
        let (adapter, archive, sums) = adapter_at(dir.path(), "0.2.11");
        let fake = Fake {
            connects: false,
            ..Fake::new(&adapter.binary)
        };
        assert_eq!(
            install_on(&fake, &adapter, &archive, &sums, false, QUICK).await,
            Ok("updated".into())
        );

        // Still systemd's for a moment after each restart: not a failure.
        let (adapter, archive, sums) = adapter_at(dir.path(), "0.2.11");
        let fake = Fake {
            executor: 3,
            ..Fake::new(&adapter.binary)
        };
        assert_eq!(
            install_on(&fake, &adapter, &archive, &sums, true, watch).await,
            Ok("updated".into())
        );
        assert_eq!(fake.installed(), "0.2.11");

        // A unit with its own root runs the file at another path.
        let (adapter, archive, sums) = adapter_at(dir.path(), "0.2.11");
        let fake = Fake {
            inside: Some("/usr/local/bin/lanting-channel-test".into()),
            ..Fake::new(&adapter.binary)
        };
        assert_eq!(
            install_on(&fake, &adapter, &archive, &sums, true, QUICK).await,
            Ok("updated".into())
        );
        assert_eq!(fake.installed(), "0.2.11");

        // A unit under two names is restarted once.
        let (mut adapter, archive, sums) = adapter_at(dir.path(), "0.2.11");
        adapter.units.push("alias.service".into());
        let fake = Fake {
            execs: vec![("alias.service", "test.service", "")],
            ..Fake::new(&adapter.binary)
        };
        assert_eq!(
            install_on(&fake, &adapter, &archive, &sums, true, QUICK).await,
            Ok("updated".into())
        );
        assert_eq!(*fake.restarted.borrow(), vec!["test.service"]);
    }

    #[test]
    fn what_a_process_runs_is_told_by_its_file_not_its_path() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let (runs, _) = System.exe(child.id(), Path::new("/nonexistent")).unwrap();
        // The same file at another path, as a unit's own root would show it.
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = dir.path().join("sleep");
        std::os::unix::fs::symlink(&runs, &elsewhere).unwrap();
        let seen = [
            System.exe(child.id(), &runs),
            System.exe(child.id(), &elsewhere),
            System.exe(child.id(), &std::env::current_exe().unwrap()),
            System.exe(child.id(), Path::new("/nonexistent")),
        ];
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(
            seen.map(|s| s.unwrap()),
            [
                (runs.clone(), true),
                (runs.clone(), true),
                (runs.clone(), false),
                (runs, false)
            ]
        );
    }

    #[tokio::test]
    async fn a_unit_of_its_own_root_is_restarted_only_when_it_runs_this_binary() {
        let dir = tempfile::tempdir().unwrap();
        let rooted = |adapter: &Adapter, pids: Vec<(&'static str, u32)>| Fake {
            execs: vec![("bind.service", "bind.service", "")],
            roots: vec![("bind.service", "RootDirectory=/srv/bind")],
            pids,
            ..Fake::new(&adapter.binary)
        };

        // It runs the binary as it was before the last update: deleted, or
        // kept as `.old`. It is restarted on this one.
        for pid in [DELETED, OLDER] {
            let (mut adapter, archive, sums) = adapter_at(dir.path(), "0.2.11");
            adapter.units.push("bind.service".into());
            let fake = rooted(&adapter, vec![("bind.service", pid)]);
            assert_eq!(
                units_of(&adapter, &adapter.binary, &fake),
                (vec!["test.service".into(), "bind.service".into()], vec![]),
                "{pid}"
            );
            assert_eq!(
                install_on(&fake, &adapter, &archive, &sums, true, QUICK).await,
                Ok("updated".into())
            );
            assert_eq!(
                *fake.restarted.borrow(),
                vec!["test.service", "bind.service"]
            );
        }

        // Taken as on the binary before, but once restarted it runs one of
        // its own root's: left as it is, the host's unit updated.
        let (mut adapter, archive, sums) = adapter_at(dir.path(), "0.2.11");
        adapter.units.push("bind.service".into());
        let fake = Fake {
            after: vec!["bind.service"],
            ..rooted(&adapter, vec![("bind.service", DELETED)])
        };
        assert_eq!(
            install_on(&fake, &adapter, &archive, &sums, true, QUICK).await,
            Ok(
                "updated\nnot managed: bind.service runs another binary under \
                RootDirectory=/srv/bind once restarted, though /etc/lanting/components.toml lists \
                it under lanting-channel-test; list it in /etc/lanting/components.toml on its own, \
                with its binary as this machine has it, to update it"
                    .into()
            )
        );
        assert_eq!(fake.installed(), "0.2.11");
        assert_eq!(
            *fake.restarted.borrow(),
            vec!["test.service", "bind.service"]
        );

        // When it is the only one, no unit runs the binary put in place.
        let (mut adapter, archive, sums) = adapter_at(dir.path(), "0.2.11");
        adapter.units = vec!["bind.service".into()];
        let fake = Fake {
            after: vec!["bind.service"],
            ..rooted(&adapter, vec![("bind.service", DELETED)])
        };
        let done = install_on(&fake, &adapter, &archive, &sums, true, QUICK)
            .await
            .unwrap();
        assert!(
            done.starts_with("installed; no unit of it runs it\nnot managed: bind.service"),
            "{done}"
        );
        assert_eq!(fake.installed(), "0.2.11");

        // So when the host's unit then fails, only it goes back.
        let (mut adapter, archive, sums) = adapter_at(dir.path(), "0.2.11");
        adapter.units.insert(0, "bind.service".into());
        let fake = Fake {
            after: vec!["bind.service"],
            failing: vec!["test.service"],
            ..rooted(&adapter, vec![("bind.service", DELETED)])
        };
        let failed = fails(&fake, &adapter, &archive, &sums).await;
        assert!(
            failed.starts_with("test.service is failed") && failed.ends_with("old binary is back"),
            "{failed}"
        );
        assert_eq!(fake.installed(), "0.2.9");
        assert_eq!(
            *fake.restarted.borrow(),
            vec!["bind.service", "test.service", "test.service"]
        );

        // Stopped, so what it runs cannot be told: left as it is.
        let (mut adapter, archive, sums) = adapter_at(dir.path(), "0.2.11");
        adapter.units.push("bind.service".into());
        let fake = rooted(&adapter, vec![("bind.service", 0)]);
        assert_eq!(
            units_of(&adapter, &adapter.binary, &fake),
            (
                vec!["test.service".into()],
                vec![
                    "not checked: bind.service runs under RootDirectory=/srv/bind and is \
                     inactive, so what it runs cannot be told; it is left as it is"
                        .into()
                ]
            )
        );
        assert_eq!(
            install_on(&fake, &adapter, &archive, &sums, true, QUICK).await,
            Ok("updated".into())
        );
        assert_eq!(*fake.restarted.borrow(), vec!["test.service"]);

        // A binary of its own: left alone, its adapter's other units not.
        let (mut adapter, _, _) = adapter_at(dir.path(), "0.2.11");
        adapter.units.push("bind.service".into());
        let fake = Fake {
            apart: vec!["bind.service"],
            ..rooted(&adapter, Vec::new())
        };
        let (units, apart) = units_of(&adapter, &adapter.binary, &fake);
        assert_eq!(units, vec!["test.service"]);
        assert!(
            apart[0].starts_with(
                "not managed: bind.service runs another binary under RootDirectory=/srv/bind"
            ),
            "{apart:?}"
        );
    }

    async fn fails(fake: &Fake, adapter: &Adapter, archive: &[u8], sums: &str) -> String {
        install_on(fake, adapter, archive, sums, true, QUICK)
            .await
            .unwrap_err()
    }

    #[tokio::test]
    async fn an_adapter_that_does_not_come_up_gets_its_old_binary_back() {
        let dir = tempfile::tempdir().unwrap();

        // It fails to start: back to the old one, restarted on it.
        let (adapter, archive, sums) = adapter_at(dir.path(), "0.2.11");
        let fake = Fake {
            failing: vec!["test.service"],
            ..Fake::new(&adapter.binary)
        };
        let failed = fails(&fake, &adapter, &archive, &sums).await;
        assert!(
            failed.contains("test.service is failed") && failed.ends_with("old binary is back"),
            "{failed}"
        );
        assert_eq!(fake.installed(), "0.2.9");
        assert_eq!(
            *fake.restarted.borrow(),
            vec!["test.service", "test.service"]
        );

        // systemd restarts it on its own.
        let (adapter, archive, sums) = adapter_at(dir.path(), "0.2.11");
        let fake = Fake {
            flapping: true,
            ..Fake::new(&adapter.binary)
        };
        let failed = fails(&fake, &adapter, &archive, &sums).await;
        assert!(failed.contains("systemd restarted it"), "{failed}");
        assert_eq!(fake.installed(), "0.2.9");

        // It runs but does not connect, as the old one had.
        let (adapter, archive, sums) = adapter_at(dir.path(), "0.2.11");
        let fake = Fake {
            connects: false,
            ..Fake::new(&adapter.binary)
        };
        let failed = fails(&fake, &adapter, &archive, &sums).await;
        assert!(
            failed.contains("did not connect to the gateway"),
            "{failed}"
        );
        assert_eq!(fake.installed(), "0.2.9");

        // The unit runs another binary (a drop-in, say).
        let (adapter, archive, sums) = adapter_at(dir.path(), "0.2.11");
        let fake = Fake {
            elsewhere: Some("/usr/bin/lanting-channel-test".into()),
            ..Fake::new(&adapter.binary)
        };
        let failed = fails(&fake, &adapter, &archive, &sums).await;
        assert!(
            failed.contains("runs /usr/bin/lanting-channel-test, not"),
            "{failed}"
        );
        assert_eq!(fake.installed(), "0.2.9");

        // Another file at the same path: the one in the unit's own root.
        let (adapter, archive, sums) = adapter_at(dir.path(), "0.2.11");
        let fake = Fake {
            elsewhere: Some(adapter.binary.clone()),
            ..Fake::new(&adapter.binary)
        };
        let failed = fails(&fake, &adapter, &archive, &sums).await;
        assert!(failed.contains("than this machine has there"), "{failed}");
        assert_eq!(fake.installed(), "0.2.9");

        // Still systemd's when it has had its time: not the binary.
        let (adapter, archive, sums) = adapter_at(dir.path(), "0.2.11");
        let fake = Fake {
            executor: u32::MAX,
            ..Fake::new(&adapter.binary)
        };
        let watch = Watch {
            settle: Duration::from_millis(20),
            within: Duration::from_millis(500),
            poll: Duration::from_millis(1),
            restarts: 0,
        };
        let started = Instant::now();
        let failed = install_on(&fake, &adapter, &archive, &sums, true, watch)
            .await
            .unwrap_err();
        assert!(
            failed.contains(&format!("runs {EXECUTOR}, not")),
            "{failed}"
        );
        assert!(started.elapsed() >= watch.settle, "not before the settle");
        assert_eq!(fake.installed(), "0.2.9");

        // A unit of its own root listed under it is left alone, going back
        // too.
        let (mut adapter, archive, sums) = adapter_at(dir.path(), "0.2.11");
        adapter.units.push("jail.service".into());
        let fake = Fake {
            failing: vec!["test.service"],
            execs: vec![("jail.service", "jail.service", "")],
            roots: vec![("jail.service", "RootDirectory=/srv/jail")],
            apart: vec!["jail.service"],
            ..Fake::new(&adapter.binary)
        };
        let failed = fails(&fake, &adapter, &archive, &sums).await;
        assert!(
            failed.starts_with("test.service is failed") && failed.ends_with("old binary is back"),
            "{failed}"
        );
        assert_eq!(
            *fake.restarted.borrow(),
            vec!["test.service", "test.service"]
        );

        // The second unit fails after the first came up: both go back.
        let (mut adapter, archive, sums) = adapter_at(dir.path(), "0.2.11");
        adapter.units.push("second.service".into());
        let fake = Fake {
            failing: vec!["second.service"],
            ..Fake::new(&adapter.binary)
        };
        let failed = fails(&fake, &adapter, &archive, &sums).await;
        assert!(failed.starts_with("second.service is failed"), "{failed}");
        assert_eq!(fake.installed(), "0.2.9");
        assert_eq!(
            *fake.restarted.borrow(),
            vec![
                "test.service",
                "second.service",
                "test.service",
                "second.service"
            ]
        );

        // The old binary cannot be put back.
        let (adapter, archive, sums) = adapter_at(dir.path(), "0.2.11");
        let fake = Fake {
            failing: vec!["test.service"],
            lose_old: true,
            ..Fake::new(&adapter.binary)
        };
        let failed = fails(&fake, &adapter, &archive, &sums).await;
        assert!(
            failed.contains("putting the old binary back failed"),
            "{failed}"
        );
        assert_eq!(fake.restarted.borrow().len(), 1, "not restarted again");

        // Not the release it should be: put back before any restart.
        let (adapter, archive, sums) = adapter_at(dir.path(), "0.2.10");
        let fake = Fake::new(&adapter.binary);
        let failed = fails(&fake, &adapter, &archive, &sums).await;
        assert!(failed.contains("says it is 0.2.10"), "{failed}");
        assert_eq!(fake.installed(), "0.2.9");
        assert!(fake.restarted.borrow().is_empty());

        // A download that is not the release's: nothing is touched.
        let (adapter, archive, _) = adapter_at(dir.path(), "0.2.11");
        let fake = Fake::new(&adapter.binary);
        fails(&fake, &adapter, &archive, "00").await;
        assert_eq!(fake.installed(), "0.2.9");
        assert!(fake.restarted.borrow().is_empty());
    }

    #[tokio::test]
    async fn the_adapters_in_the_list_are_updated_and_the_list_kept() {
        let dir = tempfile::tempdir().unwrap();
        let (adapter, archive, sums) = adapter_at(dir.path(), "0.2.11");
        let bin = adapter.binary.parent().unwrap().to_path_buf();
        for name in ["gone", "empty", "later", "held"] {
            std::fs::write(bin.join(format!("lanting-channel-{name}")), "0.2.9").unwrap();
        }
        let arch = release::archive_for(std::env::consts::ARCH)
            .unwrap()
            .strip_prefix("lanting-")
            .unwrap()
            .strip_suffix(".tar.gz")
            .unwrap();
        let download = format!(
            "/amplimit/lanting-channel-test/releases/download/v0.2.11/lanting-channel-test-{arch}.tar.gz"
        );
        let base = crate::download::serve(vec![
            (
                "/repos/amplimit/lanting-channel-test/releases/latest".into(),
                200,
                br#"{"tag_name":"v0.2.11","body":"Requires Lanting >= 0.2.12"}"#.to_vec(),
            ),
            (download.clone(), 200, archive),
            (
                format!("{download}.sha256"),
                200,
                format!("{sums}  lanting-channel-test.tar.gz\n").into_bytes(),
            ),
            ("/repos/amplimit/empty".into(), 200, b"{}".to_vec()),
            (
                "/repos/amplimit/later/releases/latest".into(),
                200,
                br#"{"tag_name":"v0.3.0","body":"Requires Lanting >= 0.3.0"}"#.to_vec(),
            ),
        ])
        .await;
        let github = Github {
            api: base.clone(),
            downloads: base,
        };
        let path = dir.path().join("etc/components.toml");
        std::fs::create_dir(dir.path().join("etc")).unwrap();
        let entry = |name: &str, repo: &str, extra: &str| {
            format!(
                "[[adapter]]\nname = \"{name}\"\nrepo = \"{repo}\"\nbinary = \"{}\"\n{extra}\n",
                bin.join(format!("lanting-channel-{name}")).display()
            )
        };
        std::fs::write(
            &path,
            [
                entry(
                    "test",
                    "amplimit/lanting-channel-test",
                    "units = [\"test.service\", \"old.service\"]",
                ),
                entry("gone", "amplimit/gone", ""),
                entry("empty", "amplimit/empty", ""),
                entry("later", "amplimit/later", ""),
                entry(
                    "held",
                    "amplimit/held",
                    "units = [\"image.service\"]\nskip = true",
                ),
            ]
            .concat(),
        )
        .unwrap();
        let units = tempfile::tempdir().unwrap();
        for (unit, binary) in [
            ("odd.service", "/opt/lanting-channel-odd"),
            ("jail.service", "/usr/local/bin/lanting-channel-test"),
            ("image.service", "/usr/local/bin/lanting-channel-held"),
            ("disk.service", "/usr/local/bin/lanting-channel-disk"),
        ] {
            std::fs::write(units.path().join(unit), format!("ExecStart={binary}\n")).unwrap();
        }
        let fake = Fake {
            execs: vec![
                ("odd.service", "odd.service", "/opt/lanting-channel-odd"),
                (
                    "jail.service",
                    "jail.service",
                    "/usr/local/bin/lanting-channel-test",
                ),
                (
                    "image.service",
                    "image.service",
                    "/usr/local/bin/lanting-channel-held",
                ),
                (
                    "disk.service",
                    "disk.service",
                    "/usr/local/bin/lanting-channel-disk",
                ),
                ("old.service", "old.service", ""),
            ],
            roots: vec![
                ("jail.service", "RootDirectory=/srv/jail"),
                ("image.service", "RootImage=/srv/held.raw"),
                ("disk.service", "RootImage=/srv/disk.raw"),
                ("old.service", "RootDirectory=/srv/old"),
            ],
            apart: vec!["old.service"],
            ..Fake::new(&adapter.binary)
        };
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let nothing = Path::new("/nonexistent");

        let gathered = gather(&path, &[units.path()], nothing, &fake, false).unwrap();
        let rows = update_components(
            &http,
            &github,
            gathered,
            "0.2.12",
            true,
            false,
            &fake,
            QUICK,
            &[],
            &crate::channel::Machine::in_dir(Path::new("/nonexistent"), &[]),
            false,
        )
        .await;
        let got: Vec<(&str, &str, &str, &str, bool)> = rows
            .iter()
            .map(|r| {
                (
                    r.name.as_str(),
                    r.from.as_str(),
                    r.to.as_str(),
                    r.result.as_str(),
                    r.failed(),
                )
            })
            .collect();
        assert_eq!(
            got,
            vec![
                ("test", "0.2.9", "v0.2.11", "updated", false),
                (
                    "test",
                    "-",
                    "-",
                    "not managed: old.service runs another binary under RootDirectory=/srv/old, \
                     though /etc/lanting/components.toml lists it under test; list it in \
                     /etc/lanting/components.toml on its own, with its binary as this machine has \
                     it, to update it",
                    false
                ),
                (
                    "gone",
                    "0.2.9",
                    "-",
                    "failed: repository amplimit/gone not found",
                    true
                ),
                ("empty", "0.2.9", "-", "skipped: it has no release", false),
                (
                    "later",
                    "0.2.9",
                    "v0.3.0",
                    "skipped: v0.3.0 needs Lanting 0.3.0 or later",
                    false
                ),
                (
                    "held",
                    "-",
                    "-",
                    "skipped: skip = true in /etc/lanting/components.toml",
                    false
                ),
                (
                    "lanting-channel-odd",
                    "-",
                    "-",
                    "not managed: /opt/lanting-channel-odd is not in /usr/local/bin; list it in \
                     /etc/lanting/components.toml to update it",
                    false
                ),
                (
                    "lanting-channel-disk",
                    "-",
                    "-",
                    "not managed: disk.service runs it under RootImage=/srv/disk.raw; lanting \
                     update cannot change a binary inside an image: list it in \
                     /etc/lanting/components.toml with skip = true to leave it alone",
                    false
                ),
                (
                    "lanting-channel-test",
                    "-",
                    "-",
                    "not managed: jail.service runs it under RootDirectory=/srv/jail; list it \
                     in /etc/lanting/components.toml, with its binary as this machine has it, to \
                     update it",
                    false
                ),
            ]
        );
        let statuses: Vec<Status> = rows.iter().map(|r| r.status).collect();
        assert_eq!(
            statuses,
            [
                Status::Updated,
                Status::LeftAlone,
                Status::Failed,
                Status::Skipped,
                Status::Skipped,
                Status::Skipped,
                Status::NotManaged,
                Status::NotManaged,
                Status::NotManaged,
            ]
        );
        assert_eq!(
            *fake.restarted.borrow(),
            vec!["test.service"],
            "not the unit of its own root"
        );
        let kept = Components::read(&path).unwrap();
        let versions: Vec<Option<&str>> =
            kept.adapters.iter().map(|a| a.version.as_deref()).collect();
        assert_eq!(
            versions,
            vec![
                Some("0.2.11"),
                Some("0.2.9"),
                Some("0.2.9"),
                Some("0.2.9"),
                None
            ]
        );
        assert_eq!(kept.adapters.len(), 5, "the unmanaged one is not added");

        // Checked again: the recorded versions, and nothing written.
        let before = std::fs::read_to_string(&path).unwrap();
        let gathered = gather(&path, &[units.path()], nothing, &fake, true).unwrap();
        let rows = update_components(
            &http,
            &github,
            gathered,
            "0.2.12",
            false,
            true,
            &fake,
            QUICK,
            &[],
            &crate::channel::Machine::in_dir(Path::new("/nonexistent"), &[]),
            false,
        )
        .await;
        assert_eq!(rows[0].result, "current");
        assert_eq!(rows[0].status, Status::Current);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);

        // A list that cannot be read stops an update, not a check.
        let unreadable = dir.path().join("etc");
        assert!(gather(&unreadable, &[], nothing, &fake, false).is_err());
        let gathered = gather(&unreadable, &[], nothing, &fake, true).unwrap();
        let rows = update_components(
            &http,
            &github,
            gathered,
            "0.2.12",
            false,
            true,
            &fake,
            QUICK,
            &[],
            &crate::channel::Machine::in_dir(Path::new("/nonexistent"), &[]),
            false,
        )
        .await;
        assert!(rows[0].result.starts_with("not read: reading"), "{rows:?}");
        assert_eq!(rows[0].status, Status::NotRead);
    }
}
