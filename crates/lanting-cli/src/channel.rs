//! `lanting channel` (issue #519, step 5): install, update and remove the
//! adapter of a kind of chat app (telegram, lark, discord), as root, for
//! the gateway to run.
//!
//! The gateway runs one instance of the template unit
//! `lanting-channel-<kind>@<account>.service` for each chat app it keeps of
//! that kind, which runs [`BINARY_DIR`]`/lanting-channel-<kind>` as a user
//! of its own and hands it the chat app's secrets. What it runs is
//! installed here, on the command line, so that whoever installs it is
//! someone who can look at what it is first: the adapter's release from
//! `amplimit/lanting-channel-<kind>` (`lanting-channel-<kind>-<target>.tar.gz`
//! with its `.sha256` and its minisign `.minisig`), or such an archive
//! someone brings (`--file`), with those beside it if they have them.
//!
//! The archive is checked against its checksum and its signature verified
//! with a key Lanting ships ([`crate::signature`]); one not verified is
//! installed only with `--unsigned-ok`, as `lanting pack` takes a pack: a
//! file, or an official release while Lanting ships no release key; never
//! over a version that verified. Its binary must run here and say, as
//! nobody, the release's version (`--version`) and that it runs in managed
//! mode (`--capabilities` prints the JSON object `{"managed": 1}`; an
//! adapter older than managed mode fails it): one that does not would be
//! started by the gateway and never get its settings.
//!
//! Then the binary is put in place (root's, mode 0755, in one rename; the
//! one before kept as `<name>.old`), the template unit this Lanting ships
//! (`contrib/systemd/lanting-channel@.service`, built into this binary, so
//! it comes with Lanting's release and never from anywhere else) written as
//! [`TEMPLATE_DIR`]`/lanting-channel-<kind>@.service`, systemd told, and the
//! units that run the binary restarted and watched: the gateway's instances
//! of the kind (those whose file it wrote in `/run/lanting/channels/<kind>`),
//! and the units config.toml's accounts run it with, as `lanting update`
//! finds them. One that does not come up puts the binary and the template
//! before back. What was installed is recorded in [`RECORDS_DIR`]`/<kind>.toml`.
//!
//! `lanting update` updates each kind recorded so from its latest release,
//! by the same steps; it takes no `--unsigned-ok`: an official release not
//! verified is installed only over one installed so while Lanting ships no
//! release key. One installed from a file is left to `lanting channel
//! update --file`.
//!
//! One run at a time: `lanting channel` holds the lock of `lanting update`
//! (the same file beside the binaries), as both replace the adapters'
//! binaries.

use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, anyhow, bail};
use lanting_core::channel_units::{
    BINARY_DIR, ENV_DIR, KINDS, RUNTIME_DIR, TEMPLATE_DIR, adapter_name, template_name, unit_name,
};
use lanting_core::pack::{PackSource as Source, Signature};
use lanting_core::release;
use lanting_core::upgrade::ComponentStatus as Status;

use crate::download::{self, Github};
use crate::lock::Lock;
use crate::signature::{self, Checked};
use crate::update::{self, Host, Plan, Row, Watch};
use crate::{pack, progress};

/// The template unit of every kind's adapter, as this Lanting ships it.
const TEMPLATE: &str = include_str!("../../../contrib/systemd/lanting-channel@.service");
/// Of [`TEMPLATE`], what keeps an adapter off this host's loopback.
const LOOPBACK_DENIED: &str = "IPAddressDeny=localhost\n";
const LOOPBACK_ALLOWED: &str = "IPAddressAllow=127.0.0.53 127.0.0.54\n";
/// Where systemd reads its settings and units.
const SYSTEMD_DIRS: &[&str] = &[
    "/etc/systemd",
    "/run/systemd",
    "/usr/local/lib/systemd",
    "/usr/lib/systemd",
];

/// The version of managed mode this Lanting speaks, as an adapter's
/// `--capabilities` says it under `managed`.
const MANAGED: u64 = 1;

/// Where what `lanting channel` installed is recorded, `<kind>.toml` each.
pub const RECORDS_DIR: &str = "/etc/lanting/channels";

/// The format of a record.
const RECORD_FORMAT: u32 = 1;

/// Bytes of an archive, at most.
const MAX_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;

/// Bytes of a `.sha256`, a `.minisig` or a record, at most.
const MAX_SIDE_BYTES: u64 = 64 * 1024;

/// What the messages name the command.
const COMMAND: &str = "lanting channel";

/// Set by `lanting update` for the `lanting channel templates` it runs: its
/// pid, as it holds the lock already.
const LOCK_HELD_BY: &str = "LANTING_UPDATE_LOCK_HELD_BY";

/// What is installed: the latest release, a release by its version, or an
/// archive someone brings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Wanted {
    Latest,
    Version(String),
    File(PathBuf),
}

/// The record of a kind's adapter installed, `/etc/lanting/channels/<kind>.toml`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    /// [`RECORD_FORMAT`].
    pub format: u32,
    pub kind: String,
    /// The version its binary says it is.
    pub version: String,
    /// SHA-256 of the archive, in lowercase hex.
    pub sha256: String,
    pub installed_at: chrono::DateTime<chrono::Utc>,
    pub source: Source,
    pub signature: Signature,
}

/// An adapter's archive, checked against its checksum, and what its
/// signature showed.
#[derive(Debug)]
struct Fetched {
    archive: Vec<u8>,
    sha256: String,
    source: Source,
    checked: Checked,
    /// For a release: the version its binary must say.
    tag_version: Option<String>,
    /// For a release: its notes, which may say what Lanting it needs.
    notes: String,
}

/// An adapter's binary unpacked, and the version it says it is.
#[derive(Debug)]
struct Staged {
    dir: tempfile::TempDir,
    version: String,
}

/// What [`Machine::apply`] did.
#[derive(Debug, Default)]
struct Applied {
    restarted: Vec<String>,
    template_changed: bool,
    /// The gateway's instances not restarted as the gateway is not running:
    /// each starts on what is in place as it starts again.
    waiting: Vec<String>,
}

/// How many times a restarted instance of the gateway's may be started
/// again while it is watched, as it asks ([`update::TEMPFAIL`]) or as the
/// gateway restarts it, without that being taken for a failure.
const INSTANCE_RESTARTS: u32 = 2;

/// The machine adapters are installed on: `/`, or in tests a directory
/// standing in for it.
#[derive(Debug, Clone)]
pub struct Machine {
    root: PathBuf,
    /// Whether the commands need root.
    as_root: bool,
    /// The minisign keys signatures are verified with.
    keys: Vec<String>,
    /// Where the lock of `lanting update` is: beside the binaries.
    lock_dir: PathBuf,
    /// The Lanting an adapter must run with.
    lanting: String,
}

impl Machine {
    /// This machine, with `lanting update`'s lock in `lock_dir` (where
    /// this `lanting` is).
    pub fn system(lock_dir: PathBuf) -> Self {
        Self {
            root: PathBuf::from("/"),
            as_root: true,
            keys: signature::TRUSTED_KEYS
                .iter()
                .map(|key| (*key).to_string())
                .collect(),
            lock_dir,
            lanting: env!("CARGO_PKG_VERSION").to_string(),
        }
    }

    /// A machine in `root`, as whoever runs the tests, verifying with `keys`.
    #[cfg(test)]
    pub(crate) fn in_dir(root: &Path, keys: &[&str]) -> Self {
        Self {
            root: root.to_path_buf(),
            as_root: false,
            keys: keys.iter().map(|k| (*k).to_string()).collect(),
            lock_dir: root.join("usr/local/bin"),
            lanting: "0.5.0".into(),
        }
    }

    /// Where the absolute `path` is on this machine.
    fn at(&self, path: &str) -> PathBuf {
        self.root.join(path.trim_start_matches('/'))
    }

    /// The binary of `kind`'s adapter.
    pub(crate) fn binary(&self, kind: &str) -> PathBuf {
        self.at(BINARY_DIR).join(adapter_name(kind))
    }

    fn template(&self, kind: &str) -> PathBuf {
        self.at(TEMPLATE_DIR).join(template_name(kind))
    }

    /// [`TEMPLATE`] as `kind`'s adapter can run on this machine: let to the
    /// resolver on loopback that `/etc/resolv.conf` names, and to all of
    /// loopback where a drop-in of its unit, or systemd's settings, have it use
    /// something there.
    fn template_text(&self, kind: &str) -> String {
        if self.uses_loopback(kind) {
            return TEMPLATE
                .replace(
                    LOOPBACK_DENIED,
                    "# Not denied here: a drop-in or systemd's settings may name a loopback address.\n",
                )
                .replace(LOOPBACK_ALLOWED, "");
        }
        let conf = std::fs::read_to_string(self.at("/etc/resolv.conf")).unwrap_or_default();
        let mut allowed = LOOPBACK_ALLOWED.trim_end().to_string();
        for ip in loopback_resolvers(&conf) {
            let ip = ip.to_string();
            if !allowed.split([' ', '=']).any(|known| known == ip) {
                allowed.push(' ');
                allowed.push_str(&ip);
            }
        }
        allowed.push('\n');
        TEMPLATE.replace(LOOPBACK_ALLOWED, &allowed)
    }

    /// Whether a drop-in of `kind`'s template, of an instance of it or of
    /// every service, or systemd's own settings, whose `DefaultEnvironment=`
    /// services get, name a loopback address, or a file of settings that
    /// could.
    fn uses_loopback(&self, kind: &str) -> bool {
        let template = format!("{}@", adapter_name(kind));
        // Those of its manager.
        let settings = SYSTEMD_DIRS.iter().flat_map(|dir| {
            let dir = self.at(dir);
            [dir.join("system.conf"), dir.join("system.conf.d")]
        });
        // Those of its units.
        let drop_ins = ["system", "system.control"]
            .iter()
            .flat_map(|units| SYSTEMD_DIRS.iter().map(move |dir| self.at(dir).join(units)))
            .filter_map(|dir| std::fs::read_dir(dir).ok())
            .flatten()
            .filter_map(Result::ok)
            .filter(|entry| {
                // systemd reads those of a name's prefixes, up to a `-`, too.
                entry.file_name().to_str().is_some_and(|name| {
                    name == "service.d"
                        || name.strip_suffix(".service.d").is_some_and(|unit| {
                            unit.starts_with(&template)
                                || (unit.ends_with('-') && template.starts_with(unit))
                        })
                })
            })
            .map(|entry| entry.path());
        settings
            .chain(drop_ins)
            .flat_map(|path| match std::fs::read_dir(&path) {
                Ok(files) => files
                    .filter_map(Result::ok)
                    .map(|file| file.path())
                    .collect(),
                Err(_) => vec![path],
            })
            .filter(|path| path.extension().is_some_and(|e| e == "conf"))
            .any(|path| match std::fs::read_to_string(&path) {
                Ok(text) => names_loopback(&text),
                // One that cannot be read may name one.
                Err(e) => e.kind() != std::io::ErrorKind::NotFound,
            })
    }

    fn record_path(&self, kind: &str) -> PathBuf {
        self.at(RECORDS_DIR).join(format!("{kind}.toml"))
    }

    /// Where the gateway writes what each instance of `kind` is given.
    fn env_dir(&self, kind: &str) -> PathBuf {
        self.at(RUNTIME_DIR).join(ENV_DIR).join(kind)
    }

    fn keys(&self) -> Vec<&str> {
        self.keys.iter().map(String::as_str).collect()
    }

    /// An error unless this runs as root, for `command`.
    fn need_root(&self, command: &str) -> anyhow::Result<()> {
        // SAFETY: geteuid has no preconditions and cannot fail.
        if self.as_root && unsafe { libc::geteuid() } != 0 {
            bail!(
                "{command} installs what the gateway runs with its chat apps' secrets: run it as \
                 root (sudo {command})"
            );
        }
        Ok(())
    }

    /// The lock of `lanting update`, beside the binaries.
    fn lock(&self) -> anyhow::Result<Lock> {
        // SAFETY: umask has no preconditions and cannot fail.
        unsafe { libc::umask(0o022) };
        Lock::take(
            &self.lock_dir.join(update::LOCK_FILE),
            COMMAND,
            update::LOCK_WAIT,
        )
    }

    /// The record of `kind`'s adapter; `None` when there is none.
    pub(crate) fn record(&self, kind: &str) -> anyhow::Result<Option<Record>> {
        let path = self.record_path(kind);
        match std::fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
            Ok(_) => {}
        }
        let text = pack::read_regular(&path, MAX_SIDE_BYTES)?;
        let record: Record =
            toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        if record.format != RECORD_FORMAT || record.kind != kind {
            bail!(
                "{} is not a record of {kind}'s adapter that this Lanting reads",
                path.display()
            );
        }
        Ok(Some(record))
    }

    /// The kinds `lanting channel` installed: those it keeps a record of.
    pub(crate) fn installed(&self) -> Vec<&'static str> {
        KINDS
            .iter()
            .copied()
            .filter(|kind| self.record_path(kind).exists())
            .collect()
    }

    /// The gateway's instances of `kind`: those whose file it wrote.
    fn instances(&self, kind: &str) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(self.env_dir(kind)) else {
            return Vec::new();
        };
        let mut units: Vec<String> = entries
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter_map(|name| name.strip_suffix(".env").map(str::to_string))
            .filter(|account| !account.is_empty())
            .map(|account| unit_name(kind, &account))
            .collect();
        units.sort();
        units
    }

    /// The units, not the template's instances, that run `kind`'s binary:
    /// those of config.toml's accounts, as `lanting update` finds them.
    fn other_units(&self, kind: &str, host: &impl Host) -> Vec<String> {
        let dirs: Vec<PathBuf> = update::UNIT_DIRS.iter().map(|d| self.at(d)).collect();
        let dirs: Vec<&Path> = dirs.iter().map(PathBuf::as_path).collect();
        update::units_running(
            &self.at(update::COMPONENTS),
            &dirs,
            &self.binary(kind),
            host,
        )
    }

    /// The units restarted when `kind`'s binary or template changes: the
    /// gateway's instances, then `others`.
    fn units(&self, kind: &str, others: &[String]) -> Vec<String> {
        let mut units = self.instances(kind);
        for unit in others {
            if !units.contains(unit) {
                units.push(unit.clone());
            }
        }
        units
    }

    /// The release of `kind`'s adapter of `version`, its latest when `None`:
    /// its tag and notes.
    async fn release_of(
        &self,
        http: &reqwest::Client,
        github: &Github,
        kind: &str,
        version: Option<&str>,
    ) -> anyhow::Result<(String, String)> {
        let repository = repository(kind);
        match version {
            Some(version) => {
                let tag = format!("v{}", version.trim_start_matches('v'));
                if release::parse_version(&tag).is_none() {
                    bail!("{version} is not a release's version, such as v0.4.0");
                }
                Ok((tag, String::new()))
            }
            None => download::latest(http, &github.latest_of(&repository))
                .await?
                .ok_or_else(|| anyhow!("{repository} has no release")),
        }
    }

    /// The archive of release `tag` of `kind`'s adapter (with `notes`) for
    /// this machine, downloaded and checked.
    async fn download(
        &self,
        http: &reqwest::Client,
        github: &Github,
        kind: &str,
        tag: &str,
        notes: String,
    ) -> anyhow::Result<Fetched> {
        let repository = repository(kind);
        let target = release::archive_for(std::env::consts::ARCH)
            .and_then(|a| a.strip_prefix("lanting-"))
            .and_then(|a| a.strip_suffix(".tar.gz"))
            .ok_or_else(|| anyhow!("there is no release for {}", std::env::consts::ARCH))?;
        let file = format!("{}-{target}.tar.gz", adapter_name(kind));
        let url = github.download(&repository, tag, &file);
        progress::say(format!("Downloading {file} of {tag} from {repository}…"));
        let archive =
            download::fetch(http, &url, MAX_ARCHIVE_BYTES, "an adapter's archive").await?;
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
            source: Source::Release {
                repository,
                tag: tag.to_string(),
            },
            checked,
            tag_version: Some(tag.trim_start_matches('v').to_string()),
            notes,
        })
    }

    /// The archive at `path`, checked against the `.sha256` beside it if
    /// there is one, its signature the `.minisig` beside it.
    fn read_file(&self, path: &Path) -> anyhow::Result<Fetched> {
        use std::io::Read as _;
        let absolute =
            std::path::absolute(path).with_context(|| format!("finding {}", path.display()))?;
        let shown = absolute
            .to_str()
            .ok_or_else(|| anyhow!("{} is not a path of UTF-8", absolute.display()))?
            .to_string();
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&absolute)
            .with_context(|| format!("opening {shown}"))?;
        if !file.metadata()?.is_file() {
            bail!("{shown} is not a file");
        }
        let mut archive = Vec::new();
        file.take(MAX_ARCHIVE_BYTES + 1)
            .read_to_end(&mut archive)
            .with_context(|| format!("reading {shown}"))?;
        if archive.len() as u64 > MAX_ARCHIVE_BYTES {
            bail!("{shown} is larger than an adapter's archive can be");
        }
        let beside = |extension: &str| -> anyhow::Result<Option<String>> {
            let path = PathBuf::from(format!("{shown}.{extension}"));
            match std::fs::symlink_metadata(&path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                _ => pack::read_regular(&path, MAX_SIDE_BYTES).map(Some),
            }
        };
        if let Some(sums) = beside("sha256")? {
            download::check_sha256(&archive, &sums)?;
        }
        let checked = signature::check(&archive, beside("minisig")?.as_deref(), &self.keys())?;
        Ok(Fetched {
            sha256: download::sha256_hex(&archive),
            archive,
            source: Source::File { path: shown },
            checked,
            tag_version: None,
            notes: String::new(),
        })
    }

    /// Refuse `fetched` unless its signature verified or `unsigned_ok` lets
    /// it in, which it does for a file, and for an official release only
    /// while this Lanting has no release key. Checked before anything of it
    /// is unpacked.
    fn may_install(&self, fetched: &Fetched, unsigned_ok: bool) -> anyhow::Result<()> {
        let Checked::Unverified(why) = &fetched.checked else {
            return Ok(());
        };
        let official = matches!(fetched.source, Source::Release { .. });
        if official && !self.keys.is_empty() {
            bail!(
                "{why}: an official release is installed only when its signature verifies with a \
                 key this Lanting ships, --unsigned-ok or not: refusing it"
            );
        }
        let until = if official {
            " That lasts only until a release of Lanting ships its release key: from then on an \
             official release that does not verify is refused, --unsigned-ok or not."
        } else {
            ""
        };
        if !unsigned_ok {
            bail!(
                "{why}: not installed. --unsigned-ok installs it all the same, if you trust where \
                 it came from: the gateway runs it with its chat apps' secrets.{until}"
            );
        }
        if official {
            eprintln!("warning: {why}: going on, as --unsigned-ok asks.{until}");
        }
        Ok(())
    }

    /// Whether `lanting update`, which takes no `--unsigned-ok`, installs
    /// `fetched` over `previous`: verified, or not while Lanting ships no
    /// release key and `previous` was installed so (with `--unsigned-ok`),
    /// said in the result. Why not, when not.
    fn may_update(&self, fetched: &Fetched, previous: &Record) -> Result<Option<String>, String> {
        let Checked::Unverified(why) = &fetched.checked else {
            return Ok(None);
        };
        if !self.keys.is_empty() {
            return Err(format!(
                "{why}: an official release is installed only when its signature verifies with \
                 a key this Lanting ships"
            ));
        }
        keeps_verified(&fetched.checked, Some(previous)).map_err(|e| format!("{e:#}"))?;
        Ok(Some(format!(
            "not verified ({why}), as the version before was installed with --unsigned-ok"
        )))
    }

    /// Refuse an adapter that needs a newer Lanting, as `notes` say.
    fn runs_with_this(&self, kind: &str, fetched: &Fetched) -> anyhow::Result<()> {
        match update::requires(&fetched.notes) {
            Some(Ok(min)) if release::newer(&min, &self.lanting) => bail!(
                "{} {} needs Lanting {min} or later, and this is {}: update Lanting first (sudo \
                 lanting update)",
                adapter_name(kind),
                fetched.tag_version.as_deref().unwrap_or("-"),
                self.lanting
            ),
            Some(Err(line)) => {
                bail!("the release says it needs a Lanting whose version cannot be read: {line:?}")
            }
            _ => Ok(()),
        }
    }

    /// Unpack `kind`'s binary from `fetched` and ask it, as nobody, its
    /// version, which must be the release's, and whether it runs in managed
    /// mode, which it must.
    fn stage(&self, kind: &str, fetched: &Fetched, host: &impl Host) -> anyhow::Result<Staged> {
        let name = adapter_name(kind);
        // Beside the binaries, root's, rather than in a temporary directory
        // anyone may write to or that may not let anything run.
        let binaries = self.at(BINARY_DIR);
        make_dir(&binaries, 0o755)?;
        let dir = tempfile::Builder::new()
            .prefix(&format!(".{name}-"))
            .tempdir_in(&binaries)
            .with_context(|| {
                format!(
                    "making a directory in {} to unpack into",
                    binaries.display()
                )
            })?;
        // Nobody runs it from there.
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755))?;
        update::unpack(&fetched.archive, dir.path(), &[name.as_str()])?;
        let staged = dir.path().join(&name);
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))?;
        let version = host.version(&staged, true).ok_or_else(|| {
            anyhow!(
                "{name} of {} does not run here, or `{name} --version` says no version: refusing \
                 it",
                shown_source(&fetched.source)
            )
        })?;
        if let Some(tag) = &fetched.tag_version
            && release::parse_version(tag) != release::parse_version(&version)
        {
            bail!("the release is v{tag}, but its {name} says it is {version}: refusing it");
        }
        if !runs_managed(host.capabilities(&staged).as_deref()) {
            bail!(
                "{name} {version} does not run in managed mode, in which the gateway runs \
                 adapters (`{name} --capabilities` does not say {{\"managed\": {MANAGED}}}): \
                 install a release that does, or run this one as before, with a config file of \
                 its own (docs/en/channels.md)"
            );
        }
        Ok(Staged { dir, version })
    }

    /// Put the binary `staged` (when there is one) and, with `template`, the
    /// template this Lanting ships in place of `kind`'s, tell systemd, and
    /// restart and watch those of `units` that are active; when one does
    /// not come up, put back the binary and the template there were and
    /// restart them again. One whose run had connected to the gateway, when
    /// `gateway_up`, must connect again. The gateway's instances are not
    /// restarted while the gateway's unit is not active: without it they
    /// cannot run, and each starts on what is in place as it starts again.
    async fn apply(
        &self,
        kind: &str,
        staged: Option<&Path>,
        template: bool,
        units: &[String],
        gateway_up: bool,
        host: &impl Host,
        watch: Watch,
    ) -> Result<Applied, String> {
        let error = |e: anyhow::Error| format!("{e:#}");
        let name = adapter_name(kind);
        let dir = self.at(BINARY_DIR);
        let instances = self.instances(kind);
        let gateway_runs = host.show(update::UNIT).state == "active";
        let mut running: Vec<(&str, bool, bool)> = Vec::new();
        let mut waiting = Vec::new();
        for unit in units {
            let instance = instances.contains(unit);
            if instance && !gateway_runs {
                waiting.push(unit.clone());
                continue;
            }
            // One starting, or started again and again by systemd, is
            // left to start on what is in place.
            let shown = host.show(unit);
            if shown.state == "active" {
                let connect = gateway_up && host.logged(&shown.invocation, update::CONNECTED);
                running.push((unit.as_str(), connect, instance));
            }
        }
        if staged.is_some() {
            make_dir(&dir, 0o755).map_err(error)?;
        }
        let swapped = match staged {
            Some(from) => {
                Some(update::swap(&dir, from, std::slice::from_ref(&name), false).map_err(error)?)
            }
            None => None,
        };
        let put_back_binary = |why: String| -> String {
            match swapped.as_ref().map(|s| update::restore(&dir, s)) {
                Some(Err(e)) => format!("{why}; putting the binary before back failed: {e:#}"),
                _ => why,
            }
        };
        let path = self.template(kind);
        let before = match read_text(&path) {
            Ok(before) => before,
            Err(e) => return Err(put_back_binary(error(e))),
        };
        let text = self.template_text(kind);
        let template_changed = template && before.as_deref() != Some(text.as_str());
        if template_changed {
            let written = write_whole(&path, text.as_bytes(), 0o644, 0o755)
                .and_then(|()| host.daemon_reload());
            if let Err(e) = written {
                let why = put_back_binary(error(e));
                let _ = put_template(&path, before.as_deref());
                let _ = host.daemon_reload();
                return Err(why);
            }
        }
        if swapped.is_none() && !template_changed {
            return Ok(Applied::default());
        }
        // Watched as `watch` says; an instance may be started again as it
        // asks, or as the gateway restarts it.
        let watch_of = |instance: bool| {
            if instance {
                Watch {
                    restarts: INSTANCE_RESTARTS,
                    ..watch
                }
            } else {
                watch
            }
        };
        let binary = dir.join(&name);
        let binary = binary.canonicalize().unwrap_or(binary);
        let mut restarted = Vec::new();
        let mut failure = None;
        for (unit, connect, instance) in &running {
            restarted.push((*unit).to_string());
            if let Err(down) =
                update::restart_watched(host, unit, &binary, *connect, watch_of(*instance)).await
            {
                failure = Some(down.why);
                break;
            }
        }
        let Some(failure) = failure else {
            return Ok(Applied {
                restarted,
                template_changed,
                waiting,
            });
        };
        let mut why = put_back_binary(failure);
        if template_changed {
            if let Err(e) = put_template(&path, before.as_deref()) {
                why = format!("{why}; putting the template before back failed: {e:#}");
            }
            if let Err(e) = host.daemon_reload() {
                why = format!("{why}; {e:#}");
            }
        }
        let mut down = Vec::new();
        for unit in &restarted {
            let watch = watch_of(instances.contains(unit));
            if update::restart_watched(host, unit, &binary, false, watch)
                .await
                .is_err()
            {
                down.push(unit.as_str());
            }
        }
        Err(if down.is_empty() {
            format!("{why}; the adapter before is back")
        } else {
            format!(
                "{why}; the adapter before is back, but {} does not run",
                down.join(", ")
            )
        })
    }

    /// Record `staged`, from `fetched`, as `kind`'s adapter.
    fn write_record(&self, kind: &str, fetched: &Fetched, version: &str) -> anyhow::Result<()> {
        let record = Record {
            format: RECORD_FORMAT,
            kind: kind.to_string(),
            version: version.to_string(),
            sha256: fetched.sha256.clone(),
            installed_at: chrono::Utc::now(),
            source: fetched.source.clone(),
            signature: match &fetched.checked {
                Checked::Verified { key_id } => Signature::Verified {
                    key_id: key_id.clone(),
                },
                Checked::Unverified(_) => Signature::Unsigned,
            },
        };
        let text = format!(
            "# {} as `lanting channel` installed it; it rewrites this file.\n\n{}",
            adapter_name(kind),
            toml::to_string(&record).context("writing the record")?
        );
        write_whole(&self.record_path(kind), text.as_bytes(), 0o600, 0o700)
    }

    /// What installing `staged` from `fetched` over `previous` does, before
    /// it is agreed to.
    fn describe(
        &self,
        kind: &str,
        fetched: &Fetched,
        staged: &Staged,
        previous: Option<&str>,
        units: &[String],
    ) -> String {
        let name = adapter_name(kind);
        let binary = self.binary(kind);
        let mut out = format!(
            "{name} {}, from {} (sha256 {})\n",
            staged.version,
            shown_source(&fetched.source),
            fetched.sha256
        );
        out.push_str(&match &fetched.checked {
            Checked::Verified { key_id } => format!("  signature: verified, key {key_id}\n"),
            Checked::Unverified(why) => format!("  signature: NOT verified: {why}\n"),
        });
        out.push_str(&format!(
            "  binary:    {}{}\n",
            binary.display(),
            match previous {
                Some(v) => format!(" (over {v}, kept as {name}.old)"),
                None if binary.exists() => format!(" (over the one there, kept as {name}.old)"),
                None => String::new(),
            }
        ));
        out.push_str(&format!("  template:  {}\n", self.template(kind).display()));
        if !units.is_empty() {
            out.push_str(&format!("  restarted: {}\n", units.join(", ")));
        }
        if let Some(why) = dir_not_root_s(&self.at(BINARY_DIR), self.as_root) {
            out.push_str(&format!("  warning:   {why}\n"));
        }
        out.push_str(&format!(
            "The gateway runs it for each {kind} chat app it keeps, as a user of its own, and \
             hands it that chat app's secrets.\n"
        ));
        out
    }

    /// Install `staged` from `fetched` over `previous`, once agreed to (or
    /// with `yes`), restarting what runs the binary.
    async fn offer(
        &self,
        kind: &str,
        fetched: Fetched,
        staged: Staged,
        previous: Option<&Record>,
        host: &impl Host,
        yes: bool,
    ) -> anyhow::Result<()> {
        let name = adapter_name(kind);
        let units = self.units(kind, &self.other_units(kind, host));
        print!(
            "{}",
            self.describe(
                kind,
                &fetched,
                &staged,
                previous.map(|r| r.version.as_str()),
                &units
            )
        );
        let verb = if previous.is_some() {
            "Update"
        } else {
            "Install"
        };
        pack::confirm(&format!("{verb} {name} {}?", staged.version), yes)?;
        let applied = self
            .apply(
                kind,
                Some(staged.dir.path()),
                true,
                &units,
                false,
                host,
                update::WATCH,
            )
            .await
            .map_err(|why| anyhow!("{name} {} was not installed: {why}", staged.version))?;
        self.write_record(kind, &fetched, &staged.version)
            .with_context(|| {
                format!(
                    "{name} {} is in place, but its record was not written",
                    staged.version
                )
            })?;
        let done = if previous.is_some() {
            "Updated"
        } else {
            "Installed"
        };
        println!(
            "{done} {name} {} in {} and its template {}.",
            staged.version,
            self.at(BINARY_DIR).display(),
            self.template(kind).display()
        );
        if !applied.restarted.is_empty() {
            println!("Restarted: {}.", applied.restarted.join(", "));
        }
        if !applied.waiting.is_empty() {
            println!(
                "The gateway is not running: {} start on it as they start again.",
                applied.waiting.join(", ")
            );
        }
        println!(
            "The gateway starts the adapter of each {kind} chat app it keeps within a minute: \
             `journalctl -u 'lanting-channel-{kind}@*'` shows their logs."
        );
        Ok(())
    }

    /// The archive `wanted` names, of `kind`'s adapter: for a release, with
    /// its tag.
    async fn fetch(
        &self,
        http: &reqwest::Client,
        github: &Github,
        kind: &str,
        wanted: &Wanted,
    ) -> anyhow::Result<Fetched> {
        let version = match wanted {
            Wanted::File(path) => return self.read_file(path),
            Wanted::Latest => None,
            Wanted::Version(version) => Some(version.as_str()),
        };
        let (tag, notes) = self.release_of(http, github, kind, version).await?;
        self.download(http, github, kind, &tag, notes).await
    }
}

/// `kind` when it is one whose adapter the gateway runs.
fn check_kind(kind: &str) -> anyhow::Result<&'static str> {
    KINDS
        .iter()
        .copied()
        .find(|k| *k == kind)
        .ok_or_else(|| anyhow!("a chat app is one of {}, not {kind}", KINDS.join(", ")))
}

/// The repository of `kind`'s adapter.
fn repository(kind: &str) -> String {
    format!("amplimit/{}", adapter_name(kind))
}

/// Where `source` is, as said to a person.
fn shown_source(source: &Source) -> String {
    match source {
        Source::Release { repository, tag } => format!("{repository} {tag}"),
        Source::File { path } => path.clone(),
    }
}

/// Whether an adapter whose `--capabilities` printed `printed` (`None`:
/// it failed, as one older than managed mode does) runs in the managed
/// mode this Lanting speaks: a JSON object whose `managed` is [`MANAGED`].
fn runs_managed(printed: Option<&str>) -> bool {
    printed
        .and_then(|text| serde_json::from_str::<serde_json::Value>(text.trim()).ok())
        .and_then(|said| said.get("managed").and_then(serde_json::Value::as_u64))
        == Some(MANAGED)
}

/// Refuse what `checked` shows when it is not verified and `previous`, the
/// adapter installed, was: one verified is replaced only by one that is.
fn keeps_verified(checked: &Checked, previous: Option<&Record>) -> anyhow::Result<()> {
    if let (Checked::Unverified(why), Some(previous)) = (checked, previous)
        && let Signature::Verified { key_id } = &previous.signature
    {
        let name = adapter_name(&previous.kind);
        bail!(
            "{why}: {name} {} is installed, and its signature verified (key {key_id}): an \
             adapter verified is not replaced by one that is not, --unsigned-ok or not. Remove \
             it first (sudo lanting channel remove {}) if you mean to install this one",
            previous.version,
            previous.kind
        );
    }
    Ok(())
}

/// Why `dir` is not one the gateway runs an adapter from: not root's alone
/// to change (`as_root`: owned by root; else by whoever runs this).
fn dir_not_root_s(dir: &Path, as_root: bool) -> Option<String> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = std::fs::metadata(dir).ok()?;
    // SAFETY: geteuid has no preconditions and cannot fail.
    let owner = if as_root {
        0
    } else {
        unsafe { libc::geteuid() }
    };
    (meta.uid() != owner || meta.mode() & 0o022 != 0).then(|| {
        format!(
            "{} is mode {:o}, owned by uid {}: the gateway runs no adapter from a directory \
             others can change (chown root:root and chmod 0755 it)",
            dir.display(),
            meta.mode() & 0o7777,
            meta.uid()
        )
    })
}

/// Make `dir` with `mode` if it is not there, and the directories above it.
fn make_dir(dir: &Path, mode: u32) -> anyhow::Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(mode)
        .create(dir)
        .with_context(|| format!("making {}", dir.display()))
}

/// The text of the file at `path`; `None` when there is none.
fn read_text(path: &Path) -> anyhow::Result<Option<String>> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        Ok(_) => pack::read_regular(path, MAX_ARCHIVE_BYTES).map(Some),
    }
}

/// Write `bytes` to `path` in one rename, with `mode`; its directory, if
/// missing, made with `dir_mode`.
fn write_whole(path: &Path, bytes: &[u8], mode: u32, dir_mode: u32) -> anyhow::Result<()> {
    use std::io::Write as _;
    let dir = path
        .parent()
        .ok_or_else(|| anyhow!("{} is in no directory", path.display()))?;
    make_dir(dir, dir_mode)?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| anyhow!("{} names no file", path.display()))?;
    let fresh = dir.join(format!(".{name}.new"));
    let _ = std::fs::remove_file(&fresh);
    let written = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&fresh)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::set_permissions(&fresh, std::fs::Permissions::from_mode(mode))?;
        std::fs::rename(&fresh, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&fresh);
    }
    written.with_context(|| format!("writing {}", path.display()))
}

/// Whether a line of the drop-in `text` that is not a comment names a
/// loopback address or an `EnvironmentFile=`.
fn names_loopback(text: &str) -> bool {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.starts_with(['#', ';']))
        .any(|line| {
            line.starts_with("EnvironmentFile")
                || ["127.", "localhost", "::1"]
                    .iter()
                    .any(|address| line.contains(address))
        })
}

/// The name servers on loopback in `conf`, `/etc/resolv.conf`'s text; with
/// none at all, a resolver asks 127.0.0.1.
fn loopback_resolvers(conf: &str) -> Vec<std::net::IpAddr> {
    let servers: Vec<std::net::IpAddr> = conf
        .lines()
        .filter_map(|line| line.trim().strip_prefix("nameserver")?.trim().parse().ok())
        .collect();
    if servers.is_empty() {
        return vec![std::net::Ipv4Addr::LOCALHOST.into()];
    }
    servers.into_iter().filter(|ip| ip.is_loopback()).collect()
}

/// Put the template `text` back at `path`; none, removed.
fn put_template(path: &Path, text: Option<&str>) -> anyhow::Result<()> {
    match text {
        Some(text) => write_whole(path, text.as_bytes(), 0o644, 0o755),
        None => remove_if_there(path),
    }
}

/// Remove the file at `path` if it is there.
fn remove_if_there(path: &Path) -> anyhow::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("removing {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// The chat apps of `kind` in the gateway's database at `db`, by id, and
/// whether each is paused. Read without migrating it: a database of another
/// release is read as it is.
pub(crate) async fn chat_apps(db: &Path, kind: &str) -> anyhow::Result<Vec<(String, bool)>> {
    use sqlx::ConnectOptions as _;
    if !db.exists() {
        return Ok(Vec::new());
    }
    let mut conn = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(db)
        .create_if_missing(false)
        .busy_timeout(Duration::from_secs(5))
        .connect()
        .await
        .with_context(|| format!("opening the gateway's database {}", db.display()))?;
    let table: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'channel_accounts'",
    )
    .fetch_optional(&mut conn)
    .await
    .context("reading the gateway's database")?;
    if table.is_none() {
        return Ok(Vec::new());
    }
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT account_id, paused FROM channel_accounts WHERE channel = ?1 ORDER BY account_id",
    )
    .bind(kind)
    .fetch_all(&mut conn)
    .await
    .context("reading the chat apps in the gateway's database")?;
    Ok(rows
        .into_iter()
        .map(|(id, paused)| (id, paused != 0))
        .collect())
}

/// `lanting channel install <kind>`: install `wanted` as `kind`'s adapter.
pub async fn install(
    machine: &Machine,
    host: &impl Host,
    http: &reqwest::Client,
    github: &Github,
    kind: &str,
    wanted: &Wanted,
    unsigned_ok: bool,
    yes: bool,
) -> anyhow::Result<()> {
    let kind = check_kind(kind)?;
    machine.need_root("lanting channel install")?;
    let _lock = machine.lock()?;
    let previous = machine.record(kind)?;
    if let Some(previous) = &previous
        && machine.binary(kind).exists()
    {
        bail!(
            "{} {} is installed: `sudo lanting channel update {kind}` installs a newer release",
            adapter_name(kind),
            previous.version
        );
    }
    let fetched = machine.fetch(http, github, kind, wanted).await?;
    machine.may_install(&fetched, unsigned_ok)?;
    keeps_verified(&fetched.checked, previous.as_ref())?;
    machine.runs_with_this(kind, &fetched)?;
    let staged = machine.stage(kind, &fetched, host)?;
    machine
        .offer(kind, fetched, staged, previous.as_ref(), host, yes)
        .await
}

/// `lanting channel update <kind>`: install `wanted` over `kind`'s
/// adapter; the latest release only when it is newer, the template brought
/// up to date otherwise.
pub async fn update(
    machine: &Machine,
    host: &impl Host,
    http: &reqwest::Client,
    github: &Github,
    kind: &str,
    wanted: &Wanted,
    unsigned_ok: bool,
    yes: bool,
) -> anyhow::Result<()> {
    let kind = check_kind(kind)?;
    let name = adapter_name(kind);
    machine.need_root("lanting channel update")?;
    let _lock = machine.lock()?;
    let binary = machine.binary(kind);
    if !binary.exists() {
        bail!("{name} is not installed: sudo lanting channel install {kind}");
    }
    let previous = machine.record(kind)?;
    let installed = previous
        .as_ref()
        .map(|r| r.version.clone())
        .or_else(|| host.version(&binary, true));
    let fetched = match wanted {
        Wanted::Latest => {
            let (tag, notes) = machine.release_of(http, github, kind, None).await?;
            if let Some(installed) = &installed
                && !release::newer(&tag, installed)
            {
                println!("{name} {installed} is the latest release.");
                return refresh(machine, host, kind).await;
            }
            machine.download(http, github, kind, &tag, notes).await?
        }
        wanted => machine.fetch(http, github, kind, wanted).await?,
    };
    machine.may_install(&fetched, unsigned_ok)?;
    keeps_verified(&fetched.checked, previous.as_ref())?;
    machine.runs_with_this(kind, &fetched)?;
    let staged = machine.stage(kind, &fetched, host)?;
    machine
        .offer(kind, fetched, staged, previous.as_ref(), host, yes)
        .await
}

/// Bring `kind`'s template up to date, restarting what runs on it when it
/// changes.
async fn refresh(machine: &Machine, host: &impl Host, kind: &str) -> anyhow::Result<()> {
    let units = machine.units(kind, &machine.other_units(kind, host));
    let applied = machine
        .apply(kind, None, true, &units, false, host, update::WATCH)
        .await
        .map_err(|why| {
            anyhow!(
                "the template of {} was not updated: {why}",
                adapter_name(kind)
            )
        })?;
    if applied.template_changed {
        println!(
            "Updated the template {}{}.",
            machine.template(kind).display(),
            if applied.restarted.is_empty() {
                String::new()
            } else {
                format!("; restarted {}", applied.restarted.join(", "))
            }
        );
    }
    Ok(())
}

/// `lanting channel templates`, which `lanting update` runs once it has put
/// a release of Lanting in place: the template of each kind installed
/// brought up to date with the one this Lanting ships.
pub async fn templates(machine: &Machine, host: &impl Host) -> anyhow::Result<()> {
    machine.need_root("lanting channel templates")?;
    // SAFETY: getppid has no preconditions and cannot fail.
    let parent = unsafe { libc::getppid() };
    let held = std::env::var(LOCK_HELD_BY).is_ok_and(|pid| pid == parent.to_string());
    let _lock = if held { None } else { Some(machine.lock()?) };
    let mut failed = Vec::new();
    for kind in machine.installed() {
        if let Err(e) = refresh(machine, host, kind).await {
            eprintln!("{e:#}");
            failed.push(kind);
        }
    }
    if !failed.is_empty() {
        bail!("not updated: the template of {}", failed.join(", "));
    }
    Ok(())
}

/// Have the `lanting` at `lanting` (the one `lanting update` just put in
/// place) bring the templates up to date with the one it ships, under the
/// lock this process holds.
pub(crate) fn refresh_by(lanting: &Path) {
    let ran = std::process::Command::new(lanting)
        .args(["channel", "templates"])
        .env(LOCK_HELD_BY, std::process::id().to_string())
        .stdin(std::process::Stdio::null())
        .status();
    match ran {
        Ok(status) if status.success() => {}
        Ok(status) => progress::warn(format!(
            "{} channel templates failed ({status}): the adapters' templates are as they were",
            lanting.display()
        )),
        Err(e) => progress::warn(format!(
            "running {} channel templates: {e}: the adapters' templates are as they were",
            lanting.display()
        )),
    }
}

/// `lanting channel remove <kind>`: remove `kind`'s adapter, its template
/// and its record, unless a chat app of the kind in the gateway's database
/// at `db` is not paused, the gateway runs an instance of it, or another
/// unit runs its binary.
pub async fn remove(
    machine: &Machine,
    host: &impl Host,
    kind: &str,
    db: &Path,
    yes: bool,
) -> anyhow::Result<()> {
    let kind = check_kind(kind)?;
    let name = adapter_name(kind);
    machine.need_root("lanting channel remove")?;
    let _lock = machine.lock()?;
    let binary = machine.binary(kind);
    let template = machine.template(kind);
    let record = machine.record_path(kind);
    if !binary.exists() && !template.exists() && !record.exists() {
        bail!("{name} is not installed");
    }
    let apps = chat_apps(db, kind).await?;
    let running: Vec<&str> = apps
        .iter()
        .filter(|(_, paused)| !*paused)
        .map(|(id, _)| id.as_str())
        .collect();
    if !running.is_empty() {
        bail!(
            "the gateway keeps {kind} chat apps that are not paused: {}. Pause or delete them \
             first (the dashboard's Settings, Chat apps), then remove the adapter",
            running.join(", ")
        );
    }
    let instances = machine.instances(kind);
    if !instances.is_empty() {
        bail!(
            "the gateway runs {}: it stops them within a minute of their chat apps being paused \
             or deleted; try again then",
            instances.join(", ")
        );
    }
    let others = machine.other_units(kind, host);
    if !others.is_empty() {
        bail!(
            "{} runs {}, with a config file of its own: stop and disable it, or have it run \
             another binary, first",
            others.join(", "),
            binary.display()
        );
    }
    println!(
        "Removing {}, {name}.old, {} and {}.",
        binary.display(),
        template.display(),
        record.display()
    );
    let paused: Vec<&str> = apps.iter().map(|(id, _)| id.as_str()).collect();
    if !paused.is_empty() {
        println!(
            "Paused {kind} chat apps stay as they are: {}. Resumed, the gateway says the adapter \
             is not installed.",
            paused.join(", ")
        );
    }
    pack::confirm(&format!("Remove {name}?"), yes)?;
    remove_if_there(&template)?;
    host.daemon_reload()?;
    remove_if_there(&binary)?;
    remove_if_there(&binary.with_file_name(format!("{name}.old")))?;
    remove_if_there(&record)?;
    println!("Removed {name}.");
    Ok(())
}

/// The step of `kind`'s adapter in `lanting update`: its latest release
/// installed over it as `lanting channel update` would, restarting the
/// gateway's instances and `others` (config.toml's units of its binary);
/// with `check`, only whether a newer one is out. With `template` the
/// template is brought up to date too (`lanting update` has the `lanting`
/// it put in place do that otherwise). `skip` when the list of components
/// says to leave its binary alone.
pub(crate) async fn update_step(
    machine: &Machine,
    http: &reqwest::Client,
    github: &Github,
    kind: &str,
    others: &[String],
    skip: bool,
    template: bool,
    gateway: &str,
    check: bool,
    gateway_up: bool,
    host: &impl Host,
    watch: Watch,
) -> Row {
    let name = adapter_name(kind);
    let row = Row::new(&name, "-", "-", Status::Skipped, "");
    let failed = |row: Row, why: String| row.now(Status::Failed, format!("failed: {why}"));
    let skipped = |row: Row, why: String| row.now(Status::Skipped, format!("skipped: {why}"));
    let previous = match machine.record(kind) {
        Ok(Some(previous)) => previous,
        Ok(None) => return skipped(row, "not installed by lanting channel".into()),
        Err(e) => return failed(row, format!("{e:#}")),
    };
    let mut row = Row::new(&name, &previous.version, "-", Status::Skipped, "");
    if skip {
        return skipped(row, format!("skip = true in {}", update::COMPONENTS));
    }
    let binary = machine.binary(kind);
    if !binary.exists() {
        let why = format!(
            "{} is not there: sudo lanting channel install {kind}",
            binary.display()
        );
        return skipped(row, why);
    }
    let units = machine.units(kind, others);
    if let Source::File { .. } = &previous.source {
        return row.now(
            Status::NotUpdated,
            format!(
                "installed from a file: sudo lanting channel update {kind} --file <a newer archive>"
            ),
        );
    }
    let (tag, notes) = match machine.release_of(http, github, kind, None).await {
        Ok(found) => found,
        Err(e) => return failed(row, format!("{e:#}")),
    };
    row.to.clone_from(&tag);
    match update::plan(Some(&previous.version), &tag, &notes, gateway) {
        Plan::Current if check || !template => return row.now(Status::Current, "current"),
        Plan::Current => {
            return match machine
                .apply(kind, None, true, &units, gateway_up, host, watch)
                .await
            {
                Ok(applied) if applied.template_changed => {
                    row.now(Status::Current, "current; its template updated")
                }
                Ok(_) => row.now(Status::Current, "current"),
                Err(why) => failed(row, format!("updating its template: {why}")),
            };
        }
        Plan::Skip(why) => return skipped(row, why),
        Plan::Install if check => return row.now(Status::Newer, "newer release out"),
        Plan::Install => {}
    }
    let fetched = match machine.download(http, github, kind, &tag, notes).await {
        Ok(fetched) => fetched,
        Err(e) => return failed(row, format!("{e:#}")),
    };
    let unverified = match machine.may_update(&fetched, &previous) {
        Ok(unverified) => unverified,
        Err(why) => {
            return skipped(
                row,
                format!("{why}: sudo lanting channel update {kind} to see what it is"),
            );
        }
    };
    let staged = match machine.stage(kind, &fetched, host) {
        Ok(staged) => staged,
        Err(e) => return failed(row, format!("{e:#}")),
    };
    let applied = match machine
        .apply(
            kind,
            Some(staged.dir.path()),
            template,
            &units,
            gateway_up,
            host,
            watch,
        )
        .await
    {
        Ok(applied) => applied,
        Err(why) => return failed(row, why),
    };
    let mut said = if !applied.restarted.is_empty() {
        "updated".to_string()
    } else if !applied.waiting.is_empty() {
        "installed; the gateway is not running: its instances start on it as they start again"
            .to_string()
    } else {
        "installed; no instance of it runs".to_string()
    };
    if let Some(unverified) = unverified {
        said = format!("{said}; {unverified}");
    }
    if let Err(e) = machine.write_record(kind, &fetched, &staged.version) {
        said = format!("{said}; its record was not written: {e:#}");
    }
    let status = if applied.restarted.is_empty() {
        Status::Installed
    } else {
        Status::Updated
    };
    row.now(status, said)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use std::cell::RefCell;

    use super::*;
    use crate::update::{Exec, Shown};

    /// A machine in `dir`, with the keys `keys`.
    fn machine_in(dir: &Path, keys: &[&str]) -> Machine {
        let root = dir.canonicalize().unwrap();
        std::fs::create_dir_all(root.join("usr/local/bin")).unwrap();
        Machine::in_dir(&root, keys)
    }

    /// systemd and the adapters as the tests say: the binary holds its
    /// version as text; units in `up` run (the gateway's, `lanting`, among
    /// them), those in `starting` are activating; those in `failing` do not
    /// come up on a binary of version `bad`; those in `exits`, once
    /// restarted, exit `exit_times` times with `exit`, each started again
    /// by systemd.
    #[derive(Default)]
    struct Fake {
        binary: PathBuf,
        up: Vec<String>,
        starting: Vec<String>,
        failing: Vec<String>,
        bad: Option<String>,
        exits: Vec<String>,
        exit: Option<i32>,
        exit_times: u64,
        /// Looks at a unit since it was last restarted.
        shows: RefCell<u64>,
        restarted: RefCell<Vec<String>>,
        reloads: RefCell<u32>,
        execs: Vec<(String, PathBuf)>,
    }

    impl Fake {
        fn on(machine: &Machine, kind: &str) -> Self {
            Self {
                binary: machine.binary(kind),
                ..Self::default()
            }
        }

        fn installed(&self) -> String {
            std::fs::read_to_string(&self.binary)
                .unwrap_or_default()
                .trim()
                .to_string()
        }
    }

    impl Host for Fake {
        fn version(&self, binary: &Path, _unprivileged: bool) -> Option<String> {
            let text = std::fs::read_to_string(binary).ok()?;
            update::version_in(&format!("x {}", text.trim()))
        }

        /// A binary whose text has a line `old` fails `--capabilities`, as
        /// an adapter older than managed mode does.
        fn capabilities(&self, binary: &Path) -> Option<String> {
            let text = std::fs::read_to_string(binary).ok()?;
            (!text.lines().any(|line| line == "old")).then(|| "{\"managed\":1}\n".to_string())
        }

        fn exec(&self, unit: &str) -> Exec {
            self.execs
                .iter()
                .find(|(u, _)| u == unit)
                .map_or_else(Exec::default, |(u, binary)| Exec {
                    id: u.clone(),
                    binaries: vec![binary.clone()],
                    root: None,
                })
        }

        fn show(&self, unit: &str) -> Shown {
            let up = self.up.iter().any(|u| u == unit);
            let bad = self.bad.as_deref() == Some(self.installed().as_str())
                && self.failing.iter().any(|u| u == unit);
            let restarted = self.restarted.borrow().len();
            // Every third look, it has exited and been started again.
            let exited = if restarted > 0 && self.exits.iter().any(|u| u == unit) {
                let mut shows = self.shows.borrow_mut();
                *shows += 1;
                (*shows / 3).min(self.exit_times)
            } else {
                0
            };
            Shown {
                state: if self.starting.iter().any(|u| u == unit) {
                    "activating"
                } else if !up {
                    "inactive"
                } else if bad && restarted > 0 {
                    "failed"
                } else {
                    "active"
                }
                .into(),
                restarts: exited,
                invocation: format!("{restarted:016x}{exited:016x}"),
                pid: 42,
            }
        }

        fn restart(&self, unit: &str) -> anyhow::Result<u64> {
            self.restarted.borrow_mut().push(unit.to_string());
            *self.shows.borrow_mut() = 0;
            Ok(0)
        }

        fn exit_status(&self, unit: &str, _invocation: &str) -> Option<i32> {
            self.exit.filter(|_| self.exits.iter().any(|u| u == unit))
        }

        fn logged(&self, _invocation: &str, _line: &str) -> bool {
            false
        }

        fn exe(&self, _pid: u32, binary: &Path) -> Option<(PathBuf, bool)> {
            Some((binary.to_path_buf(), binary == self.binary))
        }

        fn daemon_reload(&self) -> anyhow::Result<()> {
            *self.reloads.borrow_mut() += 1;
            Ok(())
        }
    }

    const QUICK: Watch = Watch {
        settle: Duration::ZERO,
        within: Duration::from_millis(30),
        poll: Duration::from_millis(1),
        restarts: 0,
    };

    /// The archive of `kind`'s adapter whose binary says `version`.
    fn archive_of(kind: &str, version: &str) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let gz = flate2::write::GzEncoder::new(&mut out, flate2::Compression::fast());
            let mut tar = tar::Builder::new(gz);
            for (path, body) in [
                (adapter_name(kind), version.to_string()),
                ("README.md".to_string(), "x".to_string()),
            ] {
                let mut header = tar::Header::new_gnu();
                header.set_size(body.len() as u64);
                header.set_mode(0o755);
                header.set_path(&path).unwrap();
                header.set_cksum();
                tar.append(&header, body.as_bytes()).unwrap();
            }
            tar.into_inner().unwrap().finish().unwrap();
        }
        out
    }

    /// `archive` at `dir/name`, with its checksum beside it.
    fn file_of(dir: &Path, name: &str, archive: &[u8]) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, archive).unwrap();
        std::fs::write(
            dir.join(format!("{name}.sha256")),
            format!("{}  {name}\n", download::sha256_hex(archive)),
        )
        .unwrap();
        path
    }

    fn offline() -> (reqwest::Client, Github) {
        (
            reqwest::Client::builder().no_proxy().build().unwrap(),
            Github {
                api: "http://127.0.0.1:9".into(),
                downloads: "http://127.0.0.1:9".into(),
            },
        )
    }

    /// GitHub as a server: `kind`'s adapter has a latest release `version`
    /// whose archive is `archive`, signed with `minisig` when given.
    async fn releases_with(
        kind: &str,
        version: &str,
        notes: &str,
        archive: &[u8],
        minisig: Option<&str>,
    ) -> (reqwest::Client, Github) {
        let name = adapter_name(kind);
        let target = release::archive_for(std::env::consts::ARCH)
            .unwrap()
            .strip_prefix("lanting-")
            .unwrap()
            .strip_suffix(".tar.gz")
            .unwrap();
        let file = format!("/amplimit/{name}/releases/download/v{version}/{name}-{target}.tar.gz");
        let mut routes = vec![
            (
                format!("/repos/amplimit/{name}/releases/latest"),
                200,
                serde_json::json!({"tag_name": format!("v{version}"), "body": notes})
                    .to_string()
                    .into_bytes(),
            ),
            (file.clone(), 200, archive.to_vec()),
            (
                format!("{file}.sha256"),
                200,
                download::sha256_hex(archive).into_bytes(),
            ),
        ];
        if let Some(minisig) = minisig {
            routes.push((format!("{file}.minisig"), 200, minisig.as_bytes().to_vec()));
        }
        let base = download::serve(routes).await;
        (
            reqwest::Client::builder().no_proxy().build().unwrap(),
            Github {
                api: base.clone(),
                downloads: base,
            },
        )
    }

    #[test]
    fn the_template_is_the_one_contrib_ships_for_every_kind() {
        assert!(TEMPLATE.contains("ExecStart=/usr/local/bin/%p"));
        assert!(TEMPLATE.contains("EnvironmentFile=/run/lanting/channels/%j/%I.env"));
        assert!(TEMPLATE.contains("DynamicUser=yes"));
        assert!(TEMPLATE.contains(&format!(
            "as\n# {TEMPLATE_DIR}/lanting-channel-<kind>@.service"
        )));
    }

    #[test]
    fn only_an_adapter_that_says_it_runs_in_managed_mode_is_taken() {
        assert!(runs_managed(Some("{\"managed\":1}")));
        assert!(runs_managed(Some("{\"managed\": 1, \"files\": true}\n")));
        for printed in [
            None,
            Some(""),
            Some("{\"managed\":2}"),
            Some("{\"managed\":\"1\"}"),
            Some("{\"managed\":0}"),
            Some("[1]"),
            Some("managed=1"),
            Some("{\"other\":1}"),
        ] {
            assert!(!runs_managed(printed), "{printed:?}");
        }
        assert!(check_kind("slack").is_err());
        assert_eq!(check_kind("lark").unwrap(), "lark");
    }

    #[test]
    fn the_template_denies_loopback_but_for_what_this_host_uses_there() {
        let dir = tempfile::tempdir().unwrap();
        let machine = machine_in(dir.path(), &[]);
        let resolv = |text: &str| {
            let path = machine.at("/etc/resolv.conf");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
            machine.template_text("telegram")
        };
        assert!(TEMPLATE.contains(LOOPBACK_DENIED) && TEMPLATE.contains(LOOPBACK_ALLOWED));
        // systemd-resolved, and a resolver elsewhere.
        for conf in ["nameserver 127.0.0.53\n", "# x\nnameserver 192.0.2.1\n"] {
            assert_eq!(resolv(conf), TEMPLATE, "{conf}");
        }
        let dnsmasq = resolv("nameserver 127.0.0.1\nnameserver ::1\nnameserver 192.0.2.1\n");
        assert!(dnsmasq.contains("IPAddressDeny=localhost\n"));
        assert!(dnsmasq.contains("IPAddressAllow=127.0.0.53 127.0.0.54 127.0.0.1 ::1\n"));
        assert!(resolv("").contains("127.0.0.54 127.0.0.1\n"));

        resolv("nameserver 127.0.0.53\n");
        let drop_in = |unit: &str, text: &str| {
            let dir = machine.at(&format!("/etc/systemd/system/{unit}.service.d"));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("override.conf"), text).unwrap();
        };
        // Another unit's, and one that names nothing there.
        drop_in(
            "lanting-channel-lark@",
            "Environment=X=http://localhost:1\n",
        );
        drop_in("lanting-channel-telegram@", "# 127.0.0.1\nMemoryMax=1G\n");
        assert_eq!(machine.template_text("telegram"), TEMPLATE);
        for (unit, text) in [
            (
                "lanting-channel-telegram@",
                "[Service]\nEnvironment=HTTPS_PROXY=http://127.0.0.1:7890\n",
            ),
            ("lanting-channel-telegram@a", "EnvironmentFile=/etc/x\n"),
            ("lanting-channel-", "Environment=ALL_PROXY=http://[::1]:1\n"),
        ] {
            drop_in(unit, text);
            let text = machine.template_text("telegram");
            assert!(!text.contains("\nIPAddress"), "{unit}");
            drop_in(unit, "");
        }
        assert_eq!(machine.template_text("telegram"), TEMPLATE);

        // What every service gets.
        for (path, text) in [
            (
                "/etc/systemd/system/service.d/proxy.conf",
                "[Service]\nEnvironment=ALL_PROXY=socks5://127.0.0.1:1080\n",
            ),
            (
                "/etc/systemd/system.conf",
                "[Manager]\nDefaultEnvironment=HTTPS_PROXY=http://localhost:7890\n",
            ),
            (
                "/usr/lib/systemd/system.conf.d/10-proxy.conf",
                "[Manager]\nDefaultEnvironment=\"HTTPS_PROXY=http://127.0.0.1:7890\"\n",
            ),
        ] {
            let path = machine.at(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            let text = machine.template_text("telegram");
            assert!(!text.contains("\nIPAddress"), "{}", path.display());
            std::fs::write(&path, "[Manager]\n#DefaultEnvironment=X=127.0.0.1\n").unwrap();
            assert_eq!(machine.template_text("telegram"), TEMPLATE);
        }
    }

    #[tokio::test]
    async fn an_adapter_from_a_file_needs_the_flag_and_is_installed_with_its_template() {
        let dir = tempfile::tempdir().unwrap();
        let machine = machine_in(dir.path(), &[]);
        let fake = Fake::on(&machine, "telegram");
        let (http, github) = offline();
        let file = file_of(dir.path(), "a.tar.gz", &archive_of("telegram", "0.4.0"));
        let wanted = Wanted::File(file.clone());
        let err = install(
            &machine, &fake, &http, &github, "telegram", &wanted, false, true,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("no signature") && err.contains("--unsigned-ok"),
            "{err}"
        );
        assert!(!machine.binary("telegram").exists());

        install(
            &machine, &fake, &http, &github, "telegram", &wanted, true, true,
        )
        .await
        .unwrap();
        assert_eq!(fake.installed(), "0.4.0");
        let mode = std::fs::metadata(machine.binary("telegram"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o7777, 0o755);
        let template = machine.template("telegram");
        assert_eq!(
            std::fs::read_to_string(&template).unwrap(),
            machine.template_text("telegram")
        );
        assert_eq!(
            std::fs::metadata(&template).unwrap().permissions().mode() & 0o777,
            0o644
        );
        assert_eq!(*fake.reloads.borrow(), 1);
        let record = machine.record("telegram").unwrap().unwrap();
        assert_eq!(record.version, "0.4.0");
        assert_eq!(record.signature, Signature::Unsigned);
        assert_eq!(
            record.source,
            Source::File {
                path: file.to_str().unwrap().into()
            }
        );
        assert_eq!(machine.installed(), vec!["telegram"]);

        let err = install(
            &machine, &fake, &http, &github, "telegram", &wanted, true, true,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("sudo lanting channel update telegram"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn an_adapter_that_does_not_run_in_managed_mode_or_is_not_the_release_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let machine = machine_in(dir.path(), &[]);
        let fake = Fake::on(&machine, "lark");
        let (http, github) = offline();
        let old = file_of(dir.path(), "old.tar.gz", &archive_of("lark", "0.3.0\nold"));
        let err = install(
            &machine,
            &fake,
            &http,
            &github,
            "lark",
            &Wanted::File(old),
            true,
            true,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("does not run in managed mode"), "{err}");
        let none = file_of(dir.path(), "none.tar.gz", &archive_of("telegram", "0.4.0"));
        let err = install(
            &machine,
            &fake,
            &http,
            &github,
            "lark",
            &Wanted::File(none),
            true,
            true,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("has no lanting-channel-lark"), "{err}");
        assert!(!machine.binary("lark").exists());
        assert!(!machine.template("lark").exists());

        // The latest release is older than managed mode.
        let archive = archive_of("lark", "0.3.0\nold");
        let (http, github) = releases_with("lark", "0.3.0", "", &archive, None).await;
        let err = install(
            &machine,
            &fake,
            &http,
            &github,
            "lark",
            &Wanted::Latest,
            true,
            true,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("does not run in managed mode"), "{err}");
        // A release whose binary says another version.
        let archive = archive_of("lark", "0.4.1");
        let (http, github) = releases_with("lark", "0.4.0", "", &archive, None).await;
        let err = install(
            &machine,
            &fake,
            &http,
            &github,
            "lark",
            &Wanted::Latest,
            true,
            true,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("the release is v0.4.0, but"), "{err}");
        // One that needs a newer Lanting.
        let archive = archive_of("lark", "0.4.0");
        let notes = "Requires Lanting >= 0.6.0";
        let (http, github) = releases_with("lark", "0.4.0", notes, &archive, None).await;
        let err = install(
            &machine,
            &fake,
            &http,
            &github,
            "lark",
            &Wanted::Latest,
            true,
            true,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("needs Lanting 0.6.0 or later"), "{err}");
        assert!(machine.record("lark").unwrap().is_none());
    }

    #[tokio::test]
    async fn an_official_release_takes_the_flag_only_while_lanting_ships_no_key() {
        let dir = tempfile::tempdir().unwrap();
        let archive = archive_of("discord", "0.4.0");
        let (http, github) = releases_with("discord", "0.4.0", "", &archive, None).await;
        let keyed = machine_in(dir.path(), &[signature::TEST_KEY]);
        let fake = Fake::on(&keyed, "discord");
        let err = install(
            &keyed,
            &fake,
            &http,
            &github,
            "discord",
            &Wanted::Latest,
            true,
            true,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("--unsigned-ok or not: refusing it"), "{err}");
        assert!(!keyed.binary("discord").exists());

        let machine = machine_in(dir.path(), &[]);
        let err = install(
            &machine,
            &fake,
            &http,
            &github,
            "discord",
            &Wanted::Latest,
            false,
            true,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("lasts only until"), "{err}");
        install(
            &machine,
            &fake,
            &http,
            &github,
            "discord",
            &Wanted::Latest,
            true,
            true,
        )
        .await
        .unwrap();
        let record = machine.record("discord").unwrap().unwrap();
        assert_eq!(
            record.source,
            Source::Release {
                repository: "amplimit/lanting-channel-discord".into(),
                tag: "v0.4.0".into()
            }
        );
        assert_eq!(record.sha256, download::sha256_hex(&archive));
    }

    #[test]
    fn an_adapter_verified_is_not_replaced_by_one_that_is_not() {
        let previous = Record {
            format: RECORD_FORMAT,
            kind: "telegram".into(),
            version: "0.4.0".into(),
            source: Source::Release {
                repository: repository("telegram"),
                tag: "v0.4.0".into(),
            },
            sha256: String::new(),
            signature: Signature::Verified {
                key_id: signature::TEST_KEY_ID.into(),
            },
            installed_at: chrono::Utc::now(),
        };
        let unverified = Checked::Unverified("it has no signature (.minisig)".into());
        let err = keeps_verified(&unverified, Some(&previous))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("sudo lanting channel remove telegram"),
            "{err}"
        );
        keeps_verified(&unverified, None).unwrap();
        let verified = Checked::Verified {
            key_id: signature::TEST_KEY_ID.into(),
        };
        keeps_verified(&verified, Some(&previous)).unwrap();

        let dir = tempfile::tempdir().unwrap();
        let fetched = Fetched {
            archive: Vec::new(),
            sha256: String::new(),
            source: previous.source.clone(),
            checked: unverified,
            tag_version: Some("0.4.1".into()),
            notes: String::new(),
        };
        // lanting update: not over one verified; while Lanting has no key,
        // over one installed with --unsigned-ok; never once it has one.
        let machine = machine_in(dir.path(), &[]);
        assert!(machine.may_update(&fetched, &previous).is_err());
        let unsigned = Record {
            signature: Signature::Unsigned,
            ..previous
        };
        assert!(
            machine
                .may_update(&fetched, &unsigned)
                .unwrap()
                .unwrap()
                .contains("--unsigned-ok")
        );
        let keyed = machine_in(dir.path(), &[signature::TEST_KEY]);
        assert!(keyed.may_update(&fetched, &unsigned).is_err());
    }

    /// `kind`'s adapter of `version` installed in `machine` from a file.
    async fn installed_at(machine: &Machine, fake: &Fake, kind: &str, version: &str) {
        let dir = tempfile::tempdir().unwrap();
        let file = file_of(dir.path(), "a.tar.gz", &archive_of(kind, version));
        let (http, github) = offline();
        install(
            machine,
            fake,
            &http,
            &github,
            kind,
            &Wanted::File(file),
            true,
            true,
        )
        .await
        .unwrap();
    }

    /// The gateway's instance of `kind`'s chat app `account`: its file.
    fn instance(machine: &Machine, kind: &str, account: &str) -> String {
        let dir = machine.env_dir(kind);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{account}.env")), "x").unwrap();
        unit_name(kind, account)
    }

    #[tokio::test]
    async fn an_update_restarts_the_gateway_s_instances_that_run_and_keeps_the_one_before() {
        let dir = tempfile::tempdir().unwrap();
        let machine = machine_in(dir.path(), &[]);
        let mut fake = Fake::on(&machine, "telegram");
        installed_at(&machine, &fake, "telegram", "0.4.0").await;
        let up = instance(&machine, "telegram", "eu-bot");
        let paused = instance(&machine, "telegram", "sales");
        fake.up = vec![
            up.clone(),
            "lanting-channel-telegram@other.service".into(),
            update::UNIT.into(),
        ];
        assert_eq!(up, "lanting-channel-telegram@eu\\x2dbot.service");
        assert_eq!(machine.instances("telegram"), vec![up.clone(), paused]);

        let file = file_of(dir.path(), "b.tar.gz", &archive_of("telegram", "0.4.2"));
        let (http, github) = offline();
        update(
            &machine,
            &fake,
            &http,
            &github,
            "telegram",
            &Wanted::File(file),
            true,
            true,
        )
        .await
        .unwrap();
        assert_eq!(fake.installed(), "0.4.2");
        let old = machine
            .binary("telegram")
            .with_file_name("lanting-channel-telegram.old");
        assert_eq!(std::fs::read_to_string(old).unwrap(), "0.4.0");
        assert_eq!(*fake.restarted.borrow(), vec![up]);
        assert_eq!(
            machine.record("telegram").unwrap().unwrap().version,
            "0.4.2"
        );
        // The template was the same: systemd was told once, at install.
        assert_eq!(*fake.reloads.borrow(), 1);
    }

    #[tokio::test]
    async fn an_update_whose_adapter_does_not_come_up_puts_the_one_before_back() {
        let dir = tempfile::tempdir().unwrap();
        let machine = machine_in(dir.path(), &[]);
        let mut fake = Fake::on(&machine, "telegram");
        installed_at(&machine, &fake, "telegram", "0.4.0").await;
        // The template there is an older one: it is put back too.
        std::fs::write(machine.template("telegram"), "[Unit]\n").unwrap();
        let unit = instance(&machine, "telegram", "eu");
        fake.up = vec![unit.clone(), update::UNIT.into()];
        fake.failing = vec![unit.clone()];
        fake.bad = Some("0.4.2".into());
        let file = file_of(dir.path(), "b.tar.gz", &archive_of("telegram", "0.4.2"));
        let fetched = machine.read_file(&file).unwrap();
        let staged = machine.stage("telegram", &fetched, &fake).unwrap();
        let units = machine.units("telegram", &[]);
        let err = machine
            .apply(
                "telegram",
                Some(staged.dir.path()),
                true,
                &units,
                false,
                &fake,
                QUICK,
            )
            .await
            .unwrap_err();
        assert!(
            err.contains("failed") && err.contains("the adapter before is back"),
            "{err}"
        );
        assert_eq!(fake.installed(), "0.4.0");
        assert_eq!(
            std::fs::read_to_string(machine.template("telegram")).unwrap(),
            "[Unit]\n"
        );
        assert_eq!(*fake.restarted.borrow(), vec![unit.clone(), unit]);
        assert_eq!(*fake.reloads.borrow(), 3, "installed, updated, put back");
    }

    /// `kind`'s adapter at `version` installed, then `next` staged and put
    /// in place over it, restarting the gateway's instance of `fake` as
    /// `fake` says: what that did, and the instance.
    async fn applied_with(
        dir: &Path,
        fake: impl FnOnce(&mut Fake, &str),
    ) -> (Result<Applied, String>, Fake, String) {
        let machine = machine_in(dir, &[]);
        let mut host = Fake::on(&machine, "telegram");
        installed_at(&machine, &host, "telegram", "0.4.0").await;
        let unit = instance(&machine, "telegram", "eu");
        host.up = vec![unit.clone(), update::UNIT.into()];
        fake(&mut host, &unit);
        host.restarted.borrow_mut().clear();
        let file = file_of(dir, "b.tar.gz", &archive_of("telegram", "0.4.2"));
        let fetched = machine.read_file(&file).unwrap();
        let staged = machine.stage("telegram", &fetched, &host).unwrap();
        let units = machine.units("telegram", &[]);
        let watch = Watch {
            settle: Duration::from_millis(20),
            within: Duration::from_secs(2),
            poll: Duration::from_millis(1),
            restarts: 0,
        };
        let applied = machine
            .apply(
                "telegram",
                Some(staged.dir.path()),
                true,
                &units,
                false,
                &host,
                watch,
            )
            .await;
        (applied, host, unit)
    }

    #[tokio::test]
    async fn an_instance_that_asks_to_be_started_again_is_watched_on_its_next_run() {
        let dir = tempfile::tempdir().unwrap();
        let (applied, fake, unit) = applied_with(dir.path(), |fake, unit| {
            fake.exits = vec![unit.to_string()];
            fake.exit = Some(update::TEMPFAIL);
            fake.exit_times = 1;
        })
        .await;
        let applied = applied.expect("exit 75 is the adapter's own");
        assert_eq!(applied.restarted, vec![unit.clone()]);
        assert_eq!(fake.installed(), "0.4.2");
        assert_eq!(*fake.restarted.borrow(), vec![unit]);

        // Not more than twice in a row.
        let dir = tempfile::tempdir().unwrap();
        let (applied, fake, _) = applied_with(dir.path(), |fake, unit| {
            fake.exits = vec![unit.to_string()];
            fake.exit = Some(update::TEMPFAIL);
            fake.exit_times = 10;
        })
        .await;
        let err = applied.unwrap_err();
        assert!(
            err.contains("exited with status 75 and systemd restarted it")
                && err.contains("the adapter before is back"),
            "{err}"
        );
        assert_eq!(fake.installed(), "0.4.0");

        // Any other exit is a failure.
        let dir = tempfile::tempdir().unwrap();
        let (applied, fake, _) = applied_with(dir.path(), |fake, unit| {
            fake.exits = vec![unit.to_string()];
            fake.exit = Some(1);
            fake.exit_times = 1;
        })
        .await;
        let err = applied.unwrap_err();
        assert!(
            err.contains("exited with status 1 and systemd restarted it"),
            "{err}"
        );
        assert_eq!(fake.installed(), "0.4.0");
    }

    #[tokio::test]
    async fn instances_are_not_restarted_while_the_gateway_or_they_are_not_running() {
        // The gateway is stopped: its instance starts on the new binary as
        // it starts again; nothing is put back.
        let dir = tempfile::tempdir().unwrap();
        let (applied, fake, unit) = applied_with(dir.path(), |fake, unit| {
            fake.up = vec![unit.to_string()];
        })
        .await;
        let applied = applied.expect("installed");
        assert!(fake.restarted.borrow().is_empty());
        assert_eq!(applied.waiting, vec![unit]);
        assert_eq!(fake.installed(), "0.4.2");

        // The gateway runs, but the instance is starting (systemd starting
        // it again and again, say): left to start on the new binary.
        let dir = tempfile::tempdir().unwrap();
        let (applied, fake, _) = applied_with(dir.path(), |fake, unit| {
            fake.starting = vec![unit.to_string()];
        })
        .await;
        let applied = applied.expect("installed");
        assert!(fake.restarted.borrow().is_empty());
        assert!(applied.restarted.is_empty() && applied.waiting.is_empty());
        assert_eq!(fake.installed(), "0.4.2");
    }

    #[tokio::test]
    async fn the_template_is_brought_up_to_date_and_what_runs_on_it_restarted() {
        let dir = tempfile::tempdir().unwrap();
        let machine = machine_in(dir.path(), &[]);
        let mut fake = Fake::on(&machine, "lark");
        installed_at(&machine, &fake, "lark", "0.4.0").await;
        let unit = instance(&machine, "lark", "a");
        fake.up = vec![unit.clone(), update::UNIT.into()];
        templates(&machine, &fake).await.unwrap();
        assert!(fake.restarted.borrow().is_empty(), "nothing changed");
        std::fs::write(machine.template("lark"), "[Unit]\n").unwrap();
        templates(&machine, &fake).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(machine.template("lark")).unwrap(),
            machine.template_text("lark")
        );
        assert_eq!(*fake.restarted.borrow(), vec![unit]);
    }

    #[tokio::test]
    async fn an_adapter_is_removed_only_once_nothing_keeps_or_runs_it() {
        let dir = tempfile::tempdir().unwrap();
        let machine = machine_in(dir.path(), &[]);
        let mut fake = Fake::on(&machine, "telegram");
        installed_at(&machine, &fake, "telegram", "0.4.0").await;
        let db = dir.path().join("lanting.db");
        let pool = lanting_db::connect(&db).await.unwrap();
        for (account, paused) in [("eu-bot", 0), ("sales", 1)] {
            sqlx::query(
                "INSERT INTO channel_accounts (channel, account_id, paused) VALUES ('telegram', ?1, ?2)",
            )
            .bind(account)
            .bind(paused)
            .execute(&pool)
            .await
            .unwrap();
        }
        sqlx::query("INSERT INTO channel_accounts (channel, account_id) VALUES ('lark', 'x')")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            chat_apps(&db, "telegram").await.unwrap(),
            vec![("eu-bot".to_string(), false), ("sales".to_string(), true)]
        );
        let err = remove(&machine, &fake, "telegram", &db, true)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("not paused: eu-bot."), "{err}");
        sqlx::query("UPDATE channel_accounts SET paused = 1 WHERE account_id = 'eu-bot'")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;

        let unit = instance(&machine, "telegram", "eu-bot");
        let err = remove(&machine, &fake, "telegram", &db, true)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains(&format!("the gateway runs {unit}")), "{err}");
        std::fs::remove_dir_all(machine.env_dir("telegram")).unwrap();

        // A unit of config.toml's runs the same binary.
        let units = machine.at("/etc/systemd/system");
        std::fs::create_dir_all(&units).unwrap();
        std::fs::write(
            units.join("lanting-channel-telegram.service"),
            "[Service]\nExecStart=/usr/local/bin/lanting-channel-telegram\n",
        )
        .unwrap();
        fake.execs = vec![(
            "lanting-channel-telegram.service".into(),
            machine.binary("telegram"),
        )];
        let err = remove(&machine, &fake, "telegram", &db, true)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("lanting-channel-telegram.service runs"),
            "{err}"
        );
        fake.execs.clear();

        remove(&machine, &fake, "telegram", &db, true)
            .await
            .unwrap();
        assert!(!machine.binary("telegram").exists());
        assert!(!machine.template("telegram").exists());
        assert!(machine.record("telegram").unwrap().is_none());
        let err = remove(&machine, &fake, "telegram", &db, true)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("is not installed"), "{err}");
        assert!(
            chat_apps(&dir.path().join("none.db"), "telegram")
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn lanting_update_updates_a_kind_installed_from_a_release_and_restarts_its_instances() {
        let dir = tempfile::tempdir().unwrap();
        let machine = machine_in(dir.path(), &[]);
        let mut fake = Fake::on(&machine, "telegram");
        let archive = archive_of("telegram", "0.4.0");
        let (http, github) = releases_with("telegram", "0.4.0", "", &archive, None).await;
        install(
            &machine,
            &fake,
            &http,
            &github,
            "telegram",
            &Wanted::Latest,
            true,
            true,
        )
        .await
        .unwrap();
        let unit = instance(&machine, "telegram", "eu");
        fake.up = vec![unit.clone(), "legacy.service".into(), update::UNIT.into()];
        let step = |http: reqwest::Client, github: Github| {
            let (machine, fake) = (&machine, &fake);
            async move {
                update_step(
                    machine,
                    &http,
                    &github,
                    "telegram",
                    &["legacy.service".to_string()],
                    false,
                    true,
                    "0.5.0",
                    false,
                    false,
                    fake,
                    QUICK,
                )
                .await
            }
        };
        let row = step(http.clone(), github.clone()).await;
        assert_eq!(
            (row.status, row.result.as_str()),
            (Status::Current, "current")
        );

        let archive = archive_of("telegram", "0.4.1");
        let (http, github) = releases_with("telegram", "0.4.1", "", &archive, None).await;
        let row = step(http.clone(), github.clone()).await;
        assert_eq!(row.status, Status::Updated, "{row:?}");
        assert!(row.result.contains("--unsigned-ok"), "{row:?}");
        assert_eq!((row.from.as_str(), row.to.as_str()), ("0.4.0", "v0.4.1"));
        assert_eq!(fake.installed(), "0.4.1");
        assert_eq!(
            *fake.restarted.borrow(),
            vec![unit, "legacy.service".to_string()]
        );
        assert_eq!(
            machine.record("telegram").unwrap().unwrap().version,
            "0.4.1"
        );

        // Installed from a file: left to lanting channel update --file.
        let file = file_of(dir.path(), "c.tar.gz", &archive_of("telegram", "0.4.2"));
        update(
            &machine,
            &fake,
            &http,
            &github,
            "telegram",
            &Wanted::File(file),
            true,
            true,
        )
        .await
        .unwrap();
        let (http, github) = offline();
        let row = update_step(
            &machine,
            &http,
            &github,
            "telegram",
            &[],
            false,
            true,
            "0.5.0",
            true,
            false,
            &fake,
            QUICK,
        )
        .await;
        assert_eq!(row.status, Status::NotUpdated, "{row:?}");
        assert!(row.result.contains("--file"), "{row:?}");
        let row = update_step(
            &machine,
            &http,
            &github,
            "lark",
            &[],
            false,
            true,
            "0.5.0",
            true,
            false,
            &fake,
            QUICK,
        )
        .await;
        assert_eq!(row.status, Status::Skipped);
    }
}
