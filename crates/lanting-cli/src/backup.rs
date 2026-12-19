//! `lanting backup` and `lanting restore` (issue #163): what a gateway holds, in
//! one archive, and back.
//!
//! The archive holds a consistent copy of the gateway's database and of
//! each agent's (SQLite's `VACUUM INTO`, which a running gateway allows),
//! every agent's directory (workspace, outbox) with owners, modes and
//! times, the skills for every agent with the rules on skills, and
//! `config.toml`. Credentials stay encrypted as they are at
//! rest: restoring needs the same `LANTING_AGE_KEY`, which the archive does
//! not hold.
//!
//! The backup reads agents' workspaces as root while agents may change
//! them, so it never follows a link: each directory is opened without
//! following links and its entries are reached through that open
//! directory (`/proc/self/fd`), so an agent swapping a file or directory
//! for a link to the host's files cannot put them in the archive (and,
//! restored, in its workspace). An agent's database is copied the same
//! way before SQLite reads the copy.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _};
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::os::unix::io::AsRawFd as _;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, bail};
use serde::{Deserialize, Serialize};
use sqlx::Connection as _;
use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection};

use crate::paths::CliConfig;

const FORMAT: u32 = 1;
const MANIFEST: &str = "manifest.json";
const GATEWAY_DB: &str = "lanting.db";
const CONFIG: &str = "config.toml";
const AGENTS: &str = "agents";
const SHARED: &str = lanting_core::skill::SHARED_DIR;
/// The directories an agent's database is in, in its directory: its own,
/// or, until the agent starts on a lanting that moves it there, its
/// workspace.
const AGENT_DB_DIRS: [&str; 2] = ["db", "workspace"];
/// A file at least this large with holes in it is sparse: left out, as
/// restoring it would write all of it out.
const SPARSE_BYTES: u64 = 64 * 1024 * 1024;

/// Whether open file `file`, `len` bytes long, has a hole before its end.
/// A file a filesystem stores compressed has fewer blocks than bytes but
/// no holes.
/// The file's offset is back at its start afterwards, where reading it
/// begins.
fn has_hole(file: &File, len: u64) -> io::Result<bool> {
    // SAFETY: lseek on a descriptor this function borrows open; the offset
    // it moves is set back to the start below, before anything reads.
    let hole = unsafe { libc::lseek(file.as_raw_fd(), 0, libc::SEEK_HOLE) };
    io::Seek::seek(&mut &*file, io::SeekFrom::Start(0))?;
    Ok(u64::try_from(hole).is_ok_and(|hole| hole < len))
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Manifest {
    pub format: u32,
    pub lanting_version: String,
    pub created_at: String,
    pub agents: Vec<String>,
    /// The newest migration of the gateway's database, and of any agent's:
    /// a lanting that knows them can restore it.
    pub gateway_schema: i64,
    pub agent_schema: i64,
    /// What is not in it, and why.
    #[serde(default)]
    pub incomplete: Vec<String>,
    /// What the credentials it holds need to be read.
    pub key: String,
}

/// Where an installation keeps what a backup holds.
#[derive(Debug, Clone)]
pub struct Install {
    pub db: PathBuf,
    pub workspaces: PathBuf,
    /// `config.toml`, where it is or would be.
    pub config: PathBuf,
}

/// The gateway's data directory by default, under `home`.
fn default_data_dir(home: Option<&std::ffi::OsStr>) -> PathBuf {
    home.map_or_else(
        || PathBuf::from("./lanting-data"),
        |h| PathBuf::from(h).join(".local/share/lanting"),
    )
}

impl Install {
    /// The installation as the gateway finds it: `config.toml` at
    /// `$LANTING_CONFIG` or `~/.config/lanting/config.toml`, and the paths it sets.
    pub fn from_config() -> anyhow::Result<Self> {
        Self::in_env(
            std::env::var_os("LANTING_CONFIG").as_deref(),
            std::env::var_os("HOME").as_deref(),
        )
    }

    /// The installation a gateway with `LANTING_CONFIG` = `config` and `HOME`
    /// = `home` finds (`lanting update` reads them from the running gateway).
    pub fn in_env(
        config: Option<&std::ffi::OsStr>,
        home: Option<&std::ffi::OsStr>,
    ) -> anyhow::Result<Self> {
        let config = config.map_or_else(
            || {
                home.map_or_else(
                    || PathBuf::from("./lanting.toml"),
                    |h| PathBuf::from(h).join(".config/lanting/config.toml"),
                )
            },
            PathBuf::from,
        );
        let cfg = if config.exists() {
            let text = fs::read_to_string(&config)
                .with_context(|| format!("reading {}", config.display()))?;
            toml::from_str(&text).with_context(|| format!("parsing {}", config.display()))?
        } else {
            CliConfig::default()
        };
        Ok(Self::of(&cfg, config, home))
    }

    /// The skills for every agent: beside the database, as the gateway has
    /// them.
    fn shared(&self) -> PathBuf {
        self.db
            .parent()
            .unwrap_or_else(|| Path::new(""))
            .join(SHARED)
    }

    /// Whether there is anything in [`Self::shared`] but what a gateway makes
    /// there as it starts.
    fn shares(&self) -> bool {
        let shared = self.shared();
        let holds = |dir: &Path| fs::read_dir(dir).is_ok_and(|mut d| d.next().is_some());
        holds(&shared.join("skills"))
            || fs::read_dir(&shared).is_ok_and(|d| d.flatten().any(|e| e.file_name() != "skills"))
    }

    fn of(cfg: &CliConfig, config: PathBuf, home: Option<&std::ffi::OsStr>) -> Self {
        Self {
            db: cfg
                .db_path
                .clone()
                .unwrap_or_else(|| default_data_dir(home).join(GATEWAY_DB)),
            workspaces: cfg
                .workspace_root
                .clone()
                .unwrap_or_else(|| default_data_dir(home).join(AGENTS)),
            config,
        }
    }

    /// This installation with the paths `cfg` sets in place of its own.
    fn with_paths_of(&self, cfg: &CliConfig) -> Self {
        Self {
            db: cfg.db_path.clone().unwrap_or_else(|| self.db.clone()),
            workspaces: cfg
                .workspace_root
                .clone()
                .unwrap_or_else(|| self.workspaces.clone()),
            config: self.config.clone(),
        }
    }
}

/// The newest migration database `db` has run, 0 for none.
async fn schema(db: &Path) -> anyhow::Result<i64> {
    let opts = SqliteConnectOptions::new().filename(db).read_only(true);
    let mut conn = SqliteConnection::connect_with(&opts).await?;
    let version: Option<(i64,)> =
        sqlx::query_as("SELECT COALESCE(MAX(version), 0) FROM _sqlx_migrations")
            .fetch_optional(&mut conn)
            .await
            .ok()
            .flatten();
    conn.close().await.ok();
    Ok(version.map_or(0, |(v,)| v))
}

/// Copy database `db` to `into`, consistent even while it is written, and
/// check the copy.
async fn snapshot(db: &Path, into: &Path) -> anyhow::Result<()> {
    let opts = SqliteConnectOptions::new().filename(db).read_only(true);
    let mut conn = SqliteConnection::connect_with(&opts)
        .await
        .with_context(|| format!("opening {}", db.display()))?;
    sqlx::query("VACUUM INTO ?")
        .bind(into.to_string_lossy().into_owned())
        .execute(&mut conn)
        .await
        .with_context(|| format!("copying {}", db.display()))?;
    conn.close().await.ok();
    let opts = SqliteConnectOptions::new().filename(into).read_only(true);
    let mut copy = SqliteConnection::connect_with(&opts).await?;
    let (check,): (String,) = sqlx::query_as("PRAGMA integrity_check")
        .fetch_one(&mut copy)
        .await?;
    copy.close().await.ok();
    if check != "ok" {
        bail!("the copy of {} is not sound: {check}", db.display());
    }
    Ok(())
}

/// Take the browsers signed in to the dashboard, and the links to choose a
/// password by, out of `copy` of the gateway's database: who holds one is not
/// let in by restoring it.
async fn forget_browsers(copy: &Path) -> anyhow::Result<()> {
    let opts = SqliteConnectOptions::new().filename(copy);
    let mut conn = SqliteConnection::connect_with(&opts).await?;
    for table in ["login_sessions", "login_links", "login_browsers"] {
        // Not in a database this lanting has not migrated yet.
        let there: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        )
        .bind(table)
        .fetch_one(&mut conn)
        .await?;
        if there {
            sqlx::query(sqlx::AssertSqlSafe(format!("DELETE FROM {table}")))
                .execute(&mut conn)
                .await?;
        }
    }
    conn.close().await.ok();
    Ok(())
}

/// What a regular file of open directory `base` is now: inode, size and
/// change time; `None` when it is not there or not a regular file.
type Stamp = Option<(u64, u64, i64, i64)>;

fn stamp(base: &Path, name: &str) -> io::Result<Stamp> {
    match fs::symlink_metadata(base.join(name)) {
        Ok(m) if m.is_file() => Ok(Some((m.ino(), m.len(), m.ctime(), m.ctime_nsec()))),
        Ok(_) => Ok(None),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Copy regular file `src` to `dst` (only this user can read it), never
/// what a link at `src` names.
fn copy_regular(src: &Path, dst: &Path) -> io::Result<()> {
    let mut from = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(src)?;
    if !from.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a regular file",
        ));
    }
    let mut to = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(dst)?;
    io::copy(&mut from, &mut to)?;
    Ok(())
}

/// Copy an agent's database and its write-ahead log out of open directory
/// `dir` into `into` and `into-wal`: byte for byte, never through a link
/// (the directory is the agent's, and it could put one there to another
/// tenant's database). Copied again, a while later, when the database
/// changed or the log started over meanwhile; a log that only grew still
/// holds a whole prefix. False when the directory has no database file.
async fn copy_agent_db(dir: &File, into: &Path) -> anyhow::Result<bool> {
    let base = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
    let wal_copy = PathBuf::from(format!("{}-wal", into.display()));
    for attempt in 0..6u64 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(250 * attempt)).await;
        }
        let (db, wal) = (stamp(&base, "agent.db")?, stamp(&base, "agent.db-wal")?);
        if db.is_none() {
            return Ok(false);
        }
        copy_regular(&base.join("agent.db"), into)?;
        if wal.is_some() {
            copy_regular(&base.join("agent.db-wal"), &wal_copy)?;
        } else {
            let _ = fs::remove_file(&wal_copy);
        }
        let (db_after, wal_after) = (stamp(&base, "agent.db")?, stamp(&base, "agent.db-wal")?);
        let wal_grew = match (wal, wal_after) {
            (Some(a), Some(b)) => a.0 == b.0 && b.1 >= a.1,
            (a, b) => a == b,
        };
        if db_after == db && wal_grew {
            return Ok(true);
        }
    }
    bail!("it kept changing while it was copied")
}

/// A directory only this user can read, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(near: &Path) -> anyhow::Result<Self> {
        let dir = near.join(format!(".lanting-backup-{}", std::process::id()));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .with_context(|| format!("creating {}", dir.display()))?;
        Ok(Self(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// An archive being written under a temporary name: renamed to its own
/// once whole, removed otherwise.
struct Partial {
    path: PathBuf,
    done: bool,
}

impl Drop for Partial {
    fn drop(&mut self) {
        if !self.done {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// `lanting backup`: write the archive to `output`, which must not exist and
/// must not lie among what it backs up.
pub async fn backup(install: &Install, output: &Path) -> anyhow::Result<Manifest> {
    if !install.db.exists() {
        bail!("there is no gateway database at {}", install.db.display());
    }
    if fs::symlink_metadata(output).is_ok() {
        bail!("{} exists already", output.display());
    }
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent =
        fs::canonicalize(parent).with_context(|| format!("finding {}", parent.display()))?;
    let workspaces = fs::canonicalize(&install.workspaces).ok();
    if workspaces.as_ref().is_some_and(|w| parent.starts_with(w)) {
        bail!(
            "write the backup outside {}, which it backs up",
            install.workspaces.display()
        );
    }
    let scratch = Scratch::new(&parent)?;
    let gateway_copy = scratch.0.join(GATEWAY_DB);
    snapshot(&install.db, &gateway_copy).await?;
    forget_browsers(&gateway_copy).await?;
    let gateway_schema = schema(&gateway_copy).await?;

    // Each agent's database, copied as it is now; the archive takes the
    // copy in its place. One that cannot be copied is left out (its
    // agent's other files are not), and the backup says so.
    let mut agents = Vec::new();
    let mut incomplete = Vec::new();
    let mut agent_schema = 0;
    let mut copies: HashMap<PathBuf, PathBuf> = HashMap::new();
    let mut left_out: HashSet<PathBuf> = HashSet::new();
    if let Some(root) = &workspaces {
        let mut names: Vec<OsString> = fs::read_dir(root)?
            .map(|e| e.map(|e| e.file_name()))
            .collect::<io::Result<_>>()?;
        names.sort();
        for name in names {
            let dir = root.join(&name);
            if !fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
                continue;
            }
            let id = name.to_string_lossy().into_owned();
            // `<id>` is the gateway's; `db` and `workspace` in it the
            // agent's. The first that has a database file holds it.
            let find = || {
                AGENT_DB_DIRS.into_iter().find_map(|sub| {
                    let held = open_dir(&dir.join(sub)).ok()?;
                    let base = PathBuf::from(format!("/proc/self/fd/{}", held.as_raw_fd()));
                    stamp(&base, "agent.db").ok().flatten()?;
                    Some((sub, held))
                })
            };
            let mut found = None;
            // An agent that starts meanwhile, the first time on a lanting that
            // moves its database, moves it from its workspace while it is
            // copied: copied again from where it went.
            for _ in 0..2 {
                let Some((sub, held)) = find() else {
                    break;
                };
                let raw = scratch.0.join(format!("{id}.raw.db"));
                let copy = scratch.0.join(format!("{id}.db"));
                // `VACUUM INTO` writes only a file that is not there.
                let _ = fs::remove_file(&copy);
                let copied = match copy_agent_db(&held, &raw).await {
                    Ok(true) => snapshot(&raw, &copy).await.map(|()| true),
                    other => other,
                };
                for f in ["", "-wal", "-shm"] {
                    let _ = fs::remove_file(format!("{}{f}", raw.display()));
                }
                let moved = sub != AGENT_DB_DIRS[0]
                    && fs::symlink_metadata(dir.join(AGENT_DB_DIRS[0]).join("agent.db")).is_ok();
                found = Some((sub, copied, copy));
                if !moved {
                    break;
                }
            }
            if let Some((sub, copied, copy)) = found {
                let entry = Path::new(AGENTS).join(&name).join(sub).join("agent.db");
                match copied {
                    Ok(true) => {
                        agent_schema = agent_schema.max(schema(&copy).await.unwrap_or(0));
                        copies.insert(entry, copy);
                    }
                    Ok(false) => {}
                    Err(e) => {
                        crate::progress::warn(format!(
                            "warning: the database of agent {id} is not in the backup: {e:#}"
                        ));
                        incomplete.push(format!("agent {id}: database not copied ({e:#})"));
                        left_out.insert(entry);
                    }
                }
            }
            agents.push(id);
            crate::progress::beat();
        }
    }

    let mut manifest = Manifest {
        format: FORMAT,
        lanting_version: env!("CARGO_PKG_VERSION").to_string(),
        created_at: chrono::Utc::now().to_rfc3339(),
        agents,
        gateway_schema,
        agent_schema,
        incomplete,
        key: "Credentials and agent secrets are encrypted with the gateway's LANTING_AGE_KEY, \
              which this archive \
              does not hold; restoring needs the same key."
            .into(),
    };
    let mut partial_name = output.as_os_str().to_os_string();
    partial_name.push(".partial");
    let mut partial = Partial {
        path: PathBuf::from(partial_name),
        done: false,
    };
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&partial.path)
        .with_context(|| format!("creating {}", partial.path.display()))?;
    let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
        file,
        flate2::Compression::default(),
    ));
    tar.follow_symlinks(false);

    let json = serde_json::to_vec_pretty(&manifest)?;
    let mut header = tar::Header::new_gnu();
    header.set_mode(0o600);
    header.set_size(json.len() as u64);
    header.set_mtime(chrono::Utc::now().timestamp().try_into().unwrap_or(0));
    header.set_entry_type(tar::EntryType::Regular);
    tar.append_data(&mut header, MANIFEST, json.as_slice())?;

    // The gateway's database: its copy, with the original's owner and mode.
    let mut header = tar::Header::new_gnu();
    header.set_metadata_in_mode(&fs::metadata(&install.db)?, tar::HeaderMode::Complete);
    header.set_size(fs::metadata(&gateway_copy)?.len());
    tar.append_data(&mut header, GATEWAY_DB, File::open(&gateway_copy)?)?;

    if install.config.is_file() {
        let mut header = tar::Header::new_gnu();
        header.set_metadata_in_mode(&fs::metadata(&install.config)?, tar::HeaderMode::Complete);
        tar.append_data(&mut header, CONFIG, File::open(&install.config)?)?;
    }

    let walk = Walk {
        copies: &copies,
        left_out: &left_out,
        skipped: std::cell::RefCell::new(Vec::new()),
    };
    if let Some(root) = &workspaces {
        walk.add_tree(&mut tar, &open_dir(root)?, Path::new(AGENTS))?;
    }
    // The gateway follows a link to where they are kept.
    let shared = install.shared();
    match open_dir(&fs::canonicalize(&shared).unwrap_or(shared)) {
        Ok(shared) => walk.add_tree(&mut tar, &shared, Path::new(SHARED))?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).context("reading the skills for every agent"),
    }
    // Found after the manifest went in: reported, not in the archive's.
    manifest.incomplete.extend(walk.skipped.into_inner());
    let file = tar.into_inner()?.finish()?;
    file.sync_all()?;
    fs::rename(&partial.path, output)?;
    partial.done = true;
    Ok(manifest)
}

/// How many backups `lanting update` keeps where it writes them, as `cfg`
/// sets it.
pub fn kept(cfg: &CliConfig) -> anyhow::Result<u32> {
    let kept = cfg.backups_kept.unwrap_or(lanting_core::backup::KEPT);
    lanting_core::backup::check_kept(kept).map_err(anyhow::Error::msg)?;
    Ok(kept)
}

/// The bytes of the databases `install` holds, as they are on disk with
/// their write-ahead logs: the gateway's and each agent's. A backup copies
/// each beside the archive while it is written.
pub fn databases_bytes(install: &Install) -> u64 {
    let size = |db: &Path| -> u64 {
        ["", "-wal"]
            .iter()
            .map(|suffix| {
                let mut name = db.as_os_str().to_os_string();
                name.push(suffix);
                fs::symlink_metadata(PathBuf::from(name))
                    .ok()
                    .filter(fs::Metadata::is_file)
                    .map_or(0, |m| m.len())
            })
            .sum()
    };
    let mut total = size(&install.db);
    if let Ok(agents) = fs::read_dir(&install.workspaces) {
        for agent in agents.flatten() {
            total += AGENT_DB_DIRS
                .iter()
                .map(|sub| size(&agent.path().join(sub).join("agent.db")))
                .find(|n| *n > 0)
                .unwrap_or(0);
        }
    }
    total
}

/// The bytes of what a backup of `install` holds, as it is on disk: the
/// gateway's database, every file of every agent and the skills for every
/// agent (links not followed). The archive holds them compressed.
pub fn contents_bytes(install: &Install) -> u64 {
    let db: u64 = ["", "-wal"]
        .iter()
        .map(|suffix| {
            let mut name = install.db.as_os_str().to_os_string();
            name.push(suffix);
            fs::symlink_metadata(PathBuf::from(name))
                .ok()
                .filter(fs::Metadata::is_file)
                .map_or(0, |m| m.len())
        })
        .sum();
    db + tree_bytes(&install.workspaces) + tree_bytes(&install.shared())
}

/// The bytes of the regular files under `root` as a backup takes them,
/// never through a link: the blocks a file has on disk, at most its length,
/// and nothing of one a backup leaves out as sparse (an agent could make
/// one of a terabyte, and no update would find room for it).
fn tree_bytes(root: &Path) -> u64 {
    let mut total = 0;
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            // A walk of every agent's files can take a while.
            crate::progress::beat();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                dirs.push(entry.path());
            } else if kind.is_file()
                && let Ok(meta) = entry.metadata()
            {
                total += archived_bytes(&entry.path(), &meta);
            }
        }
    }
    total
}

/// The bytes of regular file `path`, `meta` as it is, that a backup holds:
/// none of one [`Walk`] leaves out as sparse, else what it has on disk, at
/// most its length.
fn archived_bytes(path: &Path, meta: &fs::Metadata) -> u64 {
    let (len, on_disk) = (meta.len(), meta.blocks().saturating_mul(512));
    if len >= SPARSE_BYTES && on_disk < len / 2 {
        let sparse = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .and_then(|file| has_hole(&file, len))
            .unwrap_or(false);
        if sparse {
            return 0;
        }
    }
    len.min(on_disk)
}

/// The size of the newest backup in `dir`, as [`prune`] counts backups.
pub fn newest_bytes(dir: &Path) -> Option<u64> {
    fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let meta = entry.metadata().ok().filter(fs::Metadata::is_file)?;
            let name = entry.file_name().into_string().ok()?;
            let stamp = lanting_core::backup::stamp_of(&name)?.to_string();
            Some((stamp, name, meta.len()))
        })
        .max()
        .map(|(_, _, bytes)| bytes)
}

/// The start of the name of a note being written.
const NOTE_PARTIAL: &str = ".lanting-backup-note-";

/// How old a note being written must be to be taken for one left by a
/// `lanting` that was killed meanwhile.
const NOTE_PARTIAL_AGE: Duration = Duration::from_secs(60 * 60);

/// Write the note of backup `archive`, which `manifest` describes, beside
/// it ([`lanting_core::backup::note_path`]): only this user reads it, and it
/// is whole or not there, as the dashboard reads it while a backup may be
/// written.
pub fn write_note(
    archive: &Path,
    manifest: &Manifest,
    kind: lanting_core::backup::Kind,
    for_release: Option<&str>,
) -> anyhow::Result<()> {
    let note = lanting_core::backup::Note {
        format: lanting_core::backup::NOTE_FORMAT,
        lanting_version: manifest.lanting_version.clone(),
        created_at: manifest.created_at.clone(),
        agents: manifest.agents.len(),
        incomplete: manifest.incomplete.clone(),
        kind,
        for_release: for_release.map(str::to_string),
    };
    let path = lanting_core::backup::note_path(archive);
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    // A temporary file is made 0600.
    let mut file = tempfile::Builder::new()
        .prefix(NOTE_PARTIAL)
        .tempfile_in(dir)
        .with_context(|| format!("writing {}", path.display()))?;
    serde_json::to_writer_pretty(&mut file, &note)?;
    file.as_file().sync_all()?;
    file.persist(&path)
        .with_context(|| format!("writing {}", path.display()))?;
    // The rename, kept through a crash too; the note is there either way.
    if let Err(e) = File::open(dir).and_then(|d| d.sync_all()) {
        crate::progress::warn(format!(
            "warning: {} was written, but its directory could not be synced: {e}",
            path.display()
        ));
    }
    Ok(())
}

/// After backup `just_made`, which `manifest` describes, [`prune`] its
/// directory to the newest `keep`: not when it is incomplete, as each older
/// backup may hold what it does not, nor when its path names no directory.
pub fn prune_after(just_made: &Path, manifest: &Manifest, keep: u32) -> Vec<PathBuf> {
    if keep == 0 {
        return Vec::new();
    }
    if !manifest.incomplete.is_empty() {
        crate::progress::warn(
            "warning: no older backup is removed, as this one is incomplete (above): each may \
             hold what this one does not",
        );
        return Vec::new();
    }
    match just_made.parent().filter(|d| !d.as_os_str().is_empty()) {
        Some(dir) => prune(dir, keep, just_made),
        None => Vec::new(),
    }
}

/// Remove the backups in `dir` beyond the newest `keep`, each with its note;
/// `just_made` is kept whatever its time. Backups are the regular files
/// named as [`lanting_core::backup::stamp_of`] reads, newest by the time in
/// their name: a link, a directory or a file named otherwise is not
/// touched. Notes whose backup is not there go too, as do notes left half
/// written an hour ago or more. 0 removes nothing. A file that cannot be
/// removed is warned of and stays. The backups removed.
pub fn prune(dir: &Path, keep: u32, just_made: &Path) -> Vec<PathBuf> {
    if keep == 0 {
        return Vec::new();
    }
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) => {
            crate::progress::warn(format!(
                "warning: older backups in {} not removed: {e}",
                dir.display()
            ));
            return Vec::new();
        }
    };
    let remove = |path: &Path| match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            crate::progress::warn(format!("warning: {} not removed: {e}", path.display()));
            false
        }
        _ => true,
    };
    // Every name there, and whether it is a regular file. A name that could
    // not be read may be a backup's: no note is taken for one without it.
    let mut names: HashMap<String, Option<fs::Metadata>> = HashMap::new();
    let mut unread = false;
    for entry in entries {
        let Ok(entry) = entry else {
            unread = true;
            continue;
        };
        // Not a name any backup has.
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let regular = entry.metadata().ok().filter(|m| m.file_type().is_file());
        names.insert(name, regular);
    }
    let made = |name: &str| just_made.file_name() == Some(std::ffi::OsStr::new(name));
    let mut found: Vec<(&str, &str)> = names
        .iter()
        .filter(|(_, meta)| meta.is_some())
        .filter_map(|(name, _)| Some((lanting_core::backup::stamp_of(name)?, name.as_str())))
        .collect();
    // Newest first.
    found.sort_unstable();
    found.reverse();
    let mut left = keep as usize;
    if found.iter().any(|(_, name)| made(name)) {
        left -= 1;
    }
    let mut removed = Vec::new();
    for (_, name) in found {
        if made(name) {
            continue;
        }
        if left > 0 {
            left -= 1;
            continue;
        }
        let path = dir.join(name);
        if !remove(&path) {
            continue;
        }
        remove(&lanting_core::backup::note_path(&path));
        removed.push(path);
    }
    let stale = |meta: &fs::Metadata| {
        meta.modified()
            .ok()
            .and_then(|at| at.elapsed().ok())
            .is_some_and(|age| age >= NOTE_PARTIAL_AGE)
    };
    for (name, meta) in &names {
        let Some(meta) = meta.as_ref().filter(|_| !unread) else {
            continue;
        };
        let orphan = name.strip_suffix(".json").is_some_and(|archive| {
            lanting_core::backup::stamp_of(archive).is_some() && !names.contains_key(archive)
        });
        if orphan || (name.starts_with(NOTE_PARTIAL) && stale(meta)) {
            remove(&dir.join(name));
        }
    }
    removed
}

/// Open directory `path` itself, never what a link there names.
fn open_dir(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}

/// Exactly `len` bytes of a file that may change while it is read: what
/// it holds, cut at `len` or made up to it with zeros, so the archive
/// stays whole whatever an agent does to the file meanwhile.
struct Exactly {
    inner: io::Take<File>,
    left: u64,
}

impl io::Read for Exactly {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.left == 0 {
            return Ok(0);
        }
        let mut n = self.inner.read(buf)?;
        if n == 0 {
            n = usize::try_from(self.left)
                .unwrap_or(usize::MAX)
                .min(buf.len());
            buf[..n].fill(0);
        }
        self.left -= n as u64;
        Ok(n)
    }
}

/// What the walk of the agents' directories puts in place of what.
struct Walk<'a> {
    /// Agents' database copies, by their entry.
    copies: &'a HashMap<PathBuf, PathBuf>,
    /// Agents' databases that could not be copied: not archived as they
    /// are on disk either.
    left_out: &'a HashSet<PathBuf>,
    /// What the walk left out, and why.
    skipped: std::cell::RefCell<Vec<String>>,
}

impl Walk<'_> {
    /// Archive open directory `dir` as `name`, and what it holds:
    /// directories, files and links (as links). Sockets, pipes, devices
    /// and sparse giants are left out, and an agent's database and its
    /// journal files give way to its copy.
    fn add_tree<W: io::Write>(
        &self,
        tar: &mut tar::Builder<W>,
        dir: &File,
        name: &Path,
    ) -> io::Result<()> {
        let dir_meta = dir.metadata()?;
        let mut header = tar::Header::new_gnu();
        header.set_metadata_in_mode(&dir_meta, tar::HeaderMode::Complete);
        header.set_size(0);
        tar.append_data(&mut header, name, io::empty())?;

        // Through the open directory: its path may have changed since.
        let base = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
        let mut children: Vec<OsString> = fs::read_dir(&base)?
            .map(|e| e.map(|e| e.file_name()))
            .collect::<io::Result<_>>()?;
        children.sort();
        for child in children {
            let path = base.join(&child);
            let entry = name.join(&child);
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                let Ok(target) = fs::read_link(&path) else {
                    continue;
                };
                let mut header = tar::Header::new_gnu();
                header.set_metadata_in_mode(&meta, tar::HeaderMode::Complete);
                header.set_size(0);
                tar.append_link(&mut header, &entry, &target)?;
            } else if meta.is_dir() {
                let Ok(sub) = open_dir(&path) else {
                    continue;
                };
                if sub.metadata()?.ino() != meta.ino() {
                    continue;
                }
                self.add_tree(tar, &sub, &entry)?;
            } else if meta.is_file() {
                self.add_file(tar, &path, &entry, &meta, &dir_meta)?;
            }
        }
        Ok(())
    }

    fn add_file<W: io::Write>(
        &self,
        tar: &mut tar::Builder<W>,
        path: &Path,
        entry: &Path,
        meta: &fs::Metadata,
        dir_meta: &fs::Metadata,
    ) -> io::Result<()> {
        // Alive while large directories are archived; written once a
        // second at most.
        crate::progress::beat();
        if let Some(copy) = self.copies.get(entry) {
            let mut header = tar::Header::new_gnu();
            header.set_metadata_in_mode(meta, tar::HeaderMode::Complete);
            header.set_size(fs::metadata(copy)?.len());
            tar.append_data(&mut header, entry, File::open(copy)?)?;
            return Ok(());
        }
        let named = entry.to_string_lossy();
        let of_db = |suffix: &str| {
            named.strip_suffix(suffix).is_some_and(|db| {
                let db = Path::new(db);
                self.copies.contains_key(db) || self.left_out.contains(db)
            })
        };
        if self.left_out.contains(entry) || ["-wal", "-shm", "-journal"].into_iter().any(of_db) {
            return Ok(());
        }
        let Ok(file) = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
        else {
            return Ok(());
        };
        let opened = file.metadata()?;
        if !opened.is_file() || opened.ino() != meta.ino() {
            return Ok(());
        }
        // A second name of another owner's file: not the agent's to keep.
        if opened.nlink() > 1 && opened.uid() != dir_meta.uid() {
            return Ok(());
        }
        let len = opened.len();
        // Holes, and most of it: a hole or two in a large file (a
        // preallocated download) keeps it.
        if len >= SPARSE_BYTES
            && opened.blocks().saturating_mul(512) < len / 2
            && has_hole(&file, len)?
        {
            crate::progress::warn(format!("warning: {} is sparse, left out", entry.display()));
            self.skipped
                .borrow_mut()
                .push(format!("{}: sparse, {len} bytes", entry.display()));
            return Ok(());
        }
        let mut header = tar::Header::new_gnu();
        header.set_metadata_in_mode(&opened, tar::HeaderMode::Complete);
        header.set_size(len);
        let body = Exactly {
            inner: file.take(len),
            left: len,
        };
        tar.append_data(&mut header, entry, body)?;
        Ok(())
    }
}

/// What a restore did.
#[derive(Debug)]
pub struct Restored {
    pub manifest: Manifest,
    /// Where it put things.
    pub install: Install,
    /// Where an existing installation's files were moved, with `--force`.
    pub moved: Vec<PathBuf>,
    /// Where the archive's `config.toml` went: in place, or beside the one
    /// there.
    pub config: Option<PathBuf>,
}

/// What reading an archive through found.
struct Contents {
    manifest: Manifest,
    has_db: bool,
    /// Skills for every agent and rules on skills: not one from before them.
    has_shared: bool,
    config: Option<Vec<u8>>,
}

fn open_archive(archive: &Path) -> anyhow::Result<tar::Archive<flate2::read::GzDecoder<File>>> {
    let file = File::open(archive).with_context(|| format!("opening {}", archive.display()))?;
    Ok(tar::Archive::new(flate2::read::GzDecoder::new(file)))
}

/// Read `archive` through without unpacking it: its manifest (first),
/// whether it holds the gateway's database, its config.
fn inspect(archive: &Path) -> anyhow::Result<Contents> {
    let mut tar = open_archive(archive)?;
    let mut manifest: Option<Manifest> = None;
    let mut has_db = false;
    let mut has_shared = false;
    let mut config = None;
    for entry in tar
        .entries()
        .with_context(|| format!("{} is not a lanting backup", archive.display()))?
    {
        let mut entry = entry.with_context(|| format!("reading {}", archive.display()))?;
        let path = entry.path()?.into_owned();
        if !path.components().all(|c| matches!(c, Component::Normal(_))) {
            bail!(
                "the archive names a path outside its place: {}",
                path.display()
            );
        }
        if entry.header().entry_type().is_hard_link() {
            bail!(
                "the archive holds a hard link, which no lanting backup does: {}",
                path.display()
            );
        }
        if manifest.is_none() {
            if path != Path::new(MANIFEST) {
                bail!(
                    "{} is not a lanting backup: it starts with {}",
                    archive.display(),
                    path.display()
                );
            }
            let mut json = Vec::new();
            entry.read_to_end(&mut json)?;
            manifest = Some(serde_json::from_slice(&json).context("reading the manifest")?);
        } else if path == Path::new(GATEWAY_DB) {
            has_db = true;
        } else if path.starts_with(SHARED) {
            has_shared = true;
        } else if path == Path::new(CONFIG) {
            let mut text = Vec::new();
            entry.read_to_end(&mut text)?;
            config = Some(text);
        }
    }
    Ok(Contents {
        manifest: manifest.context("the archive is empty")?,
        has_db,
        has_shared,
        config,
    })
}

/// Where `path` goes aside to before a restore with `--force`.
fn aside(path: &Path, stamp: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(format!(".pre-restore-{stamp}"));
    PathBuf::from(name)
}

/// `rel` of `root`, its directories made as they are missing and none of
/// them a link or other non-directory: nothing an archive put there is
/// gone through.
fn within(root: &Path, rel: &Path) -> anyhow::Result<PathBuf> {
    let mut at = root.to_path_buf();
    let mut parts = rel.components().peekable();
    while let Some(part) = parts.next() {
        let Component::Normal(part) = part else {
            bail!(
                "the archive names a path outside its place: {}",
                rel.display()
            );
        };
        at.push(part);
        if parts.peek().is_none() {
            break;
        }
        match fs::symlink_metadata(&at) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => bail!("the archive names a path through a link: {}", rel.display()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                fs::DirBuilder::new().mode(0o755).create(&at)?;
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(at)
}

/// `lanting restore`: put `archive` in place of `install`, which must hold no
/// installation unless `force` moves its files aside. The gateway must be
/// stopped. A host with no `config.toml` takes the archive's, and its
/// paths. Nothing is moved before the archive has been read through.
pub fn restore(install: &Install, archive: &Path, force: bool) -> anyhow::Result<Restored> {
    let contents = inspect(archive)?;
    let manifest = contents.manifest;
    if manifest.format != FORMAT {
        bail!(
            "the backup's format {} is not one this lanting reads",
            manifest.format
        );
    }
    if !contents.has_db {
        bail!("{} holds no gateway database", archive.display());
    }
    let known =
        |migrator: &sqlx::migrate::Migrator| migrator.iter().map(|m| m.version).max().unwrap_or(0);
    if manifest.gateway_schema > known(&lanting_db::MIGRATOR)
        || manifest.agent_schema > known(&lanting_db::AGENT_MIGRATOR)
    {
        bail!(
            "the backup's databases are newer than this lanting ({}) knows: install lanting {} or later first",
            env!("CARGO_PKG_VERSION"),
            manifest.lanting_version
        );
    }
    let target = match &contents.config {
        Some(text) if !install.config.exists() => {
            let cfg: CliConfig = toml::from_str(&String::from_utf8_lossy(text))
                .context("parsing the backup's config.toml")?;
            install.with_paths_of(&cfg)
        }
        _ => install.clone(),
    };

    // Held through the restore: no gateway starts on it meanwhile.
    let _lock = match crate::gateway::lock_db(&target.db) {
        Ok(lock) => lock,
        Err(e) => bail!("{e}: stop the gateway before restoring"),
    };
    let mut target = target;
    // A link to where the agents are is where they are.
    if let Ok(real) = fs::canonicalize(&target.workspaces) {
        target.workspaces = real;
    }
    let db_files = ["", "-wal", "-shm"].map(|f| {
        let mut p = target.db.as_os_str().to_os_string();
        p.push(f);
        PathBuf::from(p)
    });
    // Rules on skills that the archive has none to take the place of stay.
    let shared = contents.has_shared.then(|| target.shared());
    if let Some(link) = shared
        .as_ref()
        .filter(|p| fs::symlink_metadata(p).is_ok_and(|m| m.is_symlink()))
    {
        bail!(
            "{} is a link, which the backup's skills for every agent would not go through: \
             remove it first (what it leads to stays). To link there again after, move what is \
             restored to where it leads first",
            link.display()
        );
    }
    if shared.is_none() && target.shares() {
        eprintln!(
            "note: the backup is from before the skills for every agent; those in {} stay",
            target.shared().display()
        );
    }
    let occupied = db_files.iter().any(|p| fs::symlink_metadata(p).is_ok())
        || fs::read_dir(&target.workspaces).is_ok_and(|mut d| d.next().is_some())
        || (shared.is_some() && target.shares());
    let mut moved = Vec::new();
    if occupied {
        if !force {
            bail!(
                "{} already holds an installation; `--force` moves its database and agents aside first",
                target.db.display()
            );
        }
        // A mount point cannot be moved aside: found out before anything
        // is, not half way.
        for dir in std::iter::once(&target.workspaces).chain(&shared) {
            if let (Ok(root), Some(up)) = (fs::metadata(dir), dir.parent())
                && fs::metadata(up).is_ok_and(|parent| parent.dev() != root.dev())
            {
                bail!(
                    "{} is a mount point, which `--force` cannot move aside: empty it first",
                    dir.display()
                );
            }
        }
        let stamp = format!(
            "{}-{}",
            chrono::Utc::now().format("%Y%m%d-%H%M%S"),
            std::process::id()
        );
        for path in db_files.iter().chain([&target.workspaces]).chain(&shared) {
            if fs::symlink_metadata(path).is_ok() {
                let to = aside(path, &stamp);
                fs::rename(path, &to).with_context(|| {
                    format!(
                        "moving {} aside (moved so far: {})",
                        path.display(),
                        list(&moved)
                    )
                })?;
                eprintln!("moved aside: {} -> {}", path.display(), to.display());
                moved.push(to);
            }
        }
    }

    let placed = place(archive, &target, contents.config.as_deref());
    match placed {
        Ok(config) => Ok(Restored {
            manifest,
            install: target,
            moved,
            config,
        }),
        Err(e) if moved.is_empty() => Err(e),
        Err(e) => Err(e.context(format!(
            "the restore stopped part way; the installation that was there is at {}",
            list(&moved)
        ))),
    }
}

fn list(paths: &[PathBuf]) -> String {
    if paths.is_empty() {
        return "nothing".into();
    }
    paths
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Unpack `archive` into `target`, and write its config; where the config
/// went.
fn place(
    archive: &Path,
    target: &Install,
    config_text: Option<&[u8]>,
) -> anyhow::Result<Option<PathBuf>> {
    let data = target
        .db
        .parent()
        .context("the database path names no directory")?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(data)?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(&target.workspaces)?;
    let db_name = target
        .db
        .file_name()
        .context("the database path names no file")?;

    let mut tar = open_archive(archive)?;
    tar.set_preserve_permissions(true);
    // Nothing restored runs as its owner for whoever starts it.
    tar.set_mask(0o6000);
    tar.set_preserve_ownerships(true);
    tar.set_preserve_mtime(true);
    tar.set_unpack_xattrs(false);
    tar.set_overwrite(false);
    for entry in tar.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        if path == Path::new(GATEWAY_DB) {
            entry.unpack(data.join(db_name))?;
        } else if let Ok(rel) = path.strip_prefix(AGENTS) {
            if rel.as_os_str().is_empty() {
                continue;
            }
            let at = within(&target.workspaces, rel)?;
            entry
                .unpack(&at)
                .with_context(|| format!("restoring {}", path.display()))?;
        } else if path.starts_with(SHARED) {
            let at = within(data, &path)?;
            entry
                .unpack(&at)
                .with_context(|| format!("restoring {}", path.display()))?;
        }
    }

    let mut config = None;
    if let Some(text) = config_text {
        let to = if target.config.exists() {
            target.config.with_extension("toml.restored")
        } else {
            if let Some(up) = target.config.parent() {
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(up)?;
            }
            target.config.clone()
        };
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&to)
            .and_then(|mut f| io::Write::write_all(&mut f, text))
            .with_context(|| format!("writing {}", to.display()))?;
        config = Some(to);
    }
    Ok(config)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    async fn database(path: &Path, value: &str) -> SqliteConnection {
        let opts = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal);
        let mut conn = SqliteConnection::connect_with(&opts).await.expect("db");
        sqlx::query("PRAGMA wal_autocheckpoint = 0")
            .execute(&mut conn)
            .await
            .expect("no checkpoint");
        sqlx::query("CREATE TABLE t (v TEXT)")
            .execute(&mut conn)
            .await
            .expect("table");
        sqlx::query("INSERT INTO t VALUES (?)")
            .bind(value)
            .execute(&mut conn)
            .await
            .expect("row");
        conn
    }

    #[tokio::test]
    async fn a_copy_lets_no_browser_in() {
        let dir = tempfile::tempdir().expect("dir");
        let (live, copy) = (dir.path().join("lanting.db"), dir.path().join("copy.db"));
        let pool = lanting_db::connect(&live).await.expect("db");
        let user = lanting_db::repo::users::ensure_default(&pool)
            .await
            .unwrap()
            .id;
        let logins = lanting_db::repo::logins::turn_on(&pool, user, "ada", Some("h")).await;
        logins.expect("on");
        let token = lanting_db::repo::logins::sign_in(&pool, user, "h", "b").await;
        let link = lanting_db::repo::logins::new_link(&pool, user).await;
        let (token, link) = (token.expect("in"), link.expect("link"));
        snapshot(&live, &copy).await.expect("copied");
        forget_browsers(&copy).await.expect("forgot");
        let copied = lanting_db::connect(&copy).await.expect("copy");
        let there = lanting_db::repo::logins::signed_in(&copied, &token).await;
        assert!(there.expect("read").is_none());
        let there = lanting_db::repo::logins::link_user(&copied, &link).await;
        assert!(there.expect("read").is_none());
        let hash = lanting_db::repo::logins::password_hash(&copied, user).await;
        assert_eq!(hash.expect("read").as_deref(), Some("h"));
        let here = lanting_db::repo::logins::signed_in(&pool, &token).await;
        assert!(here.expect("read").is_some(), "as it was");
        // Of a release before accounts there is nothing to take out.
        let old = dir.path().join("old.db");
        drop(database(&old, "v").await);
        forget_browsers(&old).await.expect("nothing");
    }

    async fn read(path: &Path) -> String {
        let opts = SqliteConnectOptions::new().filename(path).read_only(true);
        let mut conn = SqliteConnection::connect_with(&opts).await.expect("db");
        let (v,): (String,) = sqlx::query_as("SELECT v FROM t")
            .fetch_one(&mut conn)
            .await
            .expect("row");
        v
    }

    fn install(root: &Path) -> Install {
        Install {
            db: root.join("data/lanting.db"),
            workspaces: root.join("data/agents"),
            config: root.join("config/lanting/config.toml"),
        }
    }

    #[tokio::test]
    async fn a_backup_restores_what_it_held_and_never_follows_a_link() {
        let from = tempfile::tempdir().expect("dir");
        let at = install(from.path());
        fs::create_dir_all(at.workspaces.join("a1/workspace/inbox")).unwrap();
        fs::create_dir_all(at.config.parent().unwrap()).unwrap();
        let gateway = database(&at.db, "gateway").await;
        // Open while the backup runs: its row is only in the log.
        let agent = database(&at.workspaces.join("a1/workspace/agent.db"), "agent").await;
        assert!(at.workspaces.join("a1/workspace/agent.db-wal").exists());
        fs::write(at.workspaces.join("a1/workspace/inbox/notes.txt"), "kept").unwrap();
        fs::write(&at.config, "listen = \"127.0.0.1:8080\"\n").unwrap();
        fs::create_dir_all(at.shared().join("skills/tea")).unwrap();
        fs::write(at.shared().join("skills/tea/SKILL.md"), "for all").unwrap();
        fs::write(at.shared().join("rules.toml"), "only_allowed = true\n").unwrap();
        // A link an agent made to a host file: kept as a link, not read.
        let secret = from.path().join("secret");
        fs::write(&secret, "host secret").unwrap();
        std::os::unix::fs::symlink(&secret, at.workspaces.join("a1/workspace/leak")).unwrap();
        // An agent whose database is a link to the gateway's: the link is
        // kept, the gateway's database is not copied as the agent's.
        fs::create_dir_all(at.workspaces.join("a2/workspace")).unwrap();
        std::os::unix::fs::symlink(&at.db, at.workspaces.join("a2/workspace/agent.db")).unwrap();
        // An agent whose database moved out of its workspace: that one is
        // backed up, not a file the agent named so in its workspace.
        fs::create_dir_all(at.workspaces.join("a3/db")).unwrap();
        fs::create_dir_all(at.workspaces.join("a3/workspace")).unwrap();
        let moved = database(&at.workspaces.join("a3/db/agent.db"), "moved").await;
        fs::write(at.workspaces.join("a3/workspace/agent.db"), "the agent's").unwrap();
        // A setuid file comes back without the bit.
        let suid = at.workspaces.join("a1/workspace/tool");
        fs::write(&suid, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&suid, std::os::unix::fs::PermissionsExt::from_mode(0o4755)).unwrap();

        let archive = from.path().join("backup.tar.gz");
        let manifest = backup(&at, &archive).await.expect("backup");
        drop((gateway, agent, moved));
        assert_eq!(manifest.agents, ["a1", "a2", "a3"]);
        assert!(manifest.incomplete.is_empty(), "{:?}", manifest.incomplete);
        assert_eq!(fs::metadata(&archive).unwrap().mode() & 0o777, 0o600);
        assert!(
            backup(&at, &archive).await.is_err(),
            "an existing archive stays"
        );

        let to = tempfile::tempdir().expect("dir");
        let into = install(to.path());
        let restored = restore(&into, &archive, false).expect("restore");
        assert_eq!(restored.config.as_deref(), Some(into.config.as_path()));
        assert_eq!(read(&into.db).await, "gateway");
        assert_eq!(
            read(&into.workspaces.join("a1/workspace/agent.db")).await,
            "agent"
        );
        assert_eq!(
            fs::read_to_string(into.workspaces.join("a1/workspace/inbox/notes.txt")).unwrap(),
            "kept"
        );
        assert_eq!(read(&into.workspaces.join("a3/db/agent.db")).await, "moved");
        assert_eq!(
            fs::read_to_string(into.shared().join("skills/tea/SKILL.md")).unwrap(),
            "for all"
        );
        assert!(into.shared().join("rules.toml").is_file());
        assert_eq!(
            fs::read_to_string(into.workspaces.join("a3/workspace/agent.db")).unwrap(),
            "the agent's"
        );
        let leak = into.workspaces.join("a1/workspace/leak");
        assert!(
            fs::symlink_metadata(&leak)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_link(&leak).unwrap(), secret);
        let linked = into.workspaces.join("a2/workspace/agent.db");
        assert!(
            fs::symlink_metadata(&linked)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::metadata(into.workspaces.join("a1/workspace/tool"))
                .unwrap()
                .mode()
                & 0o7777,
            0o755
        );

        // Kept elsewhere, they are in the backup, and a restore does not
        // write there.
        let kept = from.path().join("kept");
        fs::rename(at.shared(), &kept).unwrap();
        std::os::unix::fs::symlink(&kept, at.shared()).unwrap();
        let linked = from.path().join("linked.tar.gz");
        backup(&at, &linked).await.expect("backup through a link");
        let fourth = tempfile::tempdir().expect("dir");
        let led = install(fourth.path());
        fs::create_dir_all(led.db.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&kept, led.shared()).unwrap();
        let err = restore(&led, &linked, true).expect_err("a link");
        assert!(err.to_string().contains("is a link"), "{err}");
        assert!(!led.db.exists());
        fs::remove_file(led.shared()).unwrap();
        restore(&led, &linked, false).expect("restore");
        assert!(led.shared().join("rules.toml").is_file());

        // Rules put there by hand are not written over, nor the rest
        // restored around them.
        let third = tempfile::tempdir().expect("dir");
        let ruled = install(third.path());
        fs::create_dir_all(ruled.shared().join("skills")).unwrap();
        assert!(!ruled.shares());
        fs::write(ruled.shared().join("rules.toml"), "mine").unwrap();
        assert!(restore(&ruled, &archive, false).is_err());
        assert!(!ruled.db.exists());

        // A second restore needs --force, and moves the first aside.
        let err = restore(&into, &archive, false).expect_err("occupied");
        assert!(err.to_string().contains("--force"), "{err}");
        let again = restore(&into, &archive, true).expect("forced");
        assert!(
            again
                .moved
                .iter()
                .any(|m| m.to_string_lossy().contains(".pre-restore-"))
        );
        assert_eq!(
            again.config.unwrap(),
            into.config.with_extension("toml.restored")
        );
        assert_eq!(read(&into.db).await, "gateway");
    }

    #[tokio::test]
    async fn a_bad_archive_moves_nothing() {
        let host = tempfile::tempdir().expect("dir");
        let at = install(host.path());
        fs::create_dir_all(&at.workspaces).unwrap();
        drop(database(&at.db, "mine").await);
        let junk = host.path().join("junk.tar.gz");
        fs::write(&junk, "not an archive").unwrap();
        assert!(restore(&at, &junk, true).is_err());
        assert!(restore(&at, &host.path().join("missing.tar.gz"), true).is_err());
        assert_eq!(
            read(&at.db).await,
            "mine",
            "the installation stays in place"
        );
    }

    #[test]
    fn looking_for_holes_leaves_the_file_to_be_read_from_its_start() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("dense");
        fs::write(&path, vec![7u8; 100_000]).unwrap();
        let file = File::open(&path).unwrap();
        assert!(!has_hole(&file, 100_000).unwrap());
        let mut body = Exactly {
            inner: file.take(100_000),
            left: 100_000,
        };
        let mut out = Vec::new();
        body.read_to_end(&mut out).unwrap();
        assert!(
            out.iter().all(|b| *b == 7),
            "read from where the hole search left it"
        );
    }

    #[test]
    fn a_file_read_while_it_changes_keeps_its_length() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("f");
        fs::write(&path, "short").unwrap();
        let mut grown = Exactly {
            inner: File::open(&path).unwrap().take(3),
            left: 3,
        };
        let mut out = Vec::new();
        grown.read_to_end(&mut out).unwrap();
        assert_eq!(out, b"sho");
        let mut shrunk = Exactly {
            inner: File::open(&path).unwrap().take(8),
            left: 8,
        };
        let mut out = Vec::new();
        shrunk.read_to_end(&mut out).unwrap();
        assert_eq!(out, b"short\0\0\0");
    }

    /// The names in `dir`, sorted.
    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn the_newest_backups_are_kept_with_their_notes() {
        let dir = tempfile::tempdir().expect("dir");
        let at = |name: &str| dir.path().join(name);
        let backups = [
            "lanting-backup-20261201-000000.tar.gz",
            "lanting-backup-before-v0.4.1-20261202-000000.tar.gz",
            "lanting-backup-20261203-000000.tar.gz",
            "lanting-backup-before-v0.4.2-20261204-000000.tar.gz",
        ];
        for name in backups {
            fs::write(at(name), "archive").unwrap();
            fs::write(lanting_core::backup::note_path(&at(name)), "{}").unwrap();
        }
        // Not backups, or not files: never removed. Nor the notes of a
        // directory and a link named as backups, a note being written now,
        // or a file named as a note of what is not a backup.
        let others = [
            "lanting-backup-20261101-000000.tar.gz.partial",
            "my-lanting-backup-20261103-000000.tar.gz",
            "my-lanting-backup-20261103-000000.tar.gz.json",
            "notes.txt",
            "lanting-backup-20261104-000000.tar.gz.json",
            "lanting-backup-20261106-000000.tar.gz.json",
            ".lanting-backup-note-fresh",
        ];
        for name in others {
            fs::write(at(name), "other").unwrap();
        }
        fs::create_dir(at("lanting-backup-20261104-000000.tar.gz")).unwrap();
        let elsewhere = tempfile::tempdir().expect("dir");
        let target = elsewhere
            .path()
            .join("lanting-backup-20261105-000000.tar.gz");
        fs::write(&target, "not here").unwrap();
        std::os::unix::fs::symlink(&target, at("lanting-backup-20261106-000000.tar.gz")).unwrap();
        // Removed: the note of a backup that is gone, and a note left half
        // written two hours ago.
        let orphan = at("lanting-backup-20261102-000000.tar.gz.json");
        fs::write(&orphan, "{}").unwrap();
        let half = at(".lanting-backup-note-old");
        fs::write(&half, "{").unwrap();
        let two_hours_ago = std::time::SystemTime::now() - Duration::from_secs(2 * 60 * 60);
        File::options()
            .write(true)
            .open(&half)
            .unwrap()
            .set_modified(two_hours_ago)
            .unwrap();

        let before = names(dir.path());
        assert!(
            prune(dir.path(), 0, &at(backups[3])).is_empty(),
            "0 keeps all"
        );
        assert_eq!(names(dir.path()), before);

        let removed = prune(dir.path(), 2, &at(backups[3]));
        assert_eq!(removed, [at(backups[1]), at(backups[0])]);
        assert!(!orphan.exists(), "a note without its backup");
        assert!(!half.exists(), "a note half written long ago");
        for &name in &backups[..2] {
            assert!(!at(name).exists());
            assert!(!lanting_core::backup::note_path(&at(name)).exists());
        }
        for &name in &backups[2..] {
            assert!(at(name).is_file());
            assert!(lanting_core::backup::note_path(&at(name)).is_file());
        }
        for name in others {
            assert!(at(name).is_file(), "{name}");
        }
        assert!(at("lanting-backup-20261104-000000.tar.gz").is_dir());
        assert!(fs::symlink_metadata(at("lanting-backup-20261106-000000.tar.gz")).is_ok());
        assert!(target.is_file(), "a link is not followed");

        // The one just made stays, older than the rest though it is (a
        // clock set back), and counts among those kept.
        let made = at("lanting-backup-20261001-000000.tar.gz");
        fs::write(&made, "archive").unwrap();
        let removed = prune(dir.path(), 2, &made);
        assert_eq!(removed, [at(backups[2])]);
        assert!(made.is_file());
        assert!(at(backups[3]).is_file());
        assert_eq!(prune(dir.path(), 1, &made), [at(backups[3])]);
        assert!(made.is_file());
        assert!(prune(dir.path(), 1, &made).is_empty());
    }

    #[test]
    fn a_note_is_written_beside_its_backup() {
        let dir = tempfile::tempdir().expect("dir");
        let archive = dir.path().join("lanting-backup-20261219-101500.tar.gz");
        let manifest = Manifest {
            format: FORMAT,
            lanting_version: "0.4.1".into(),
            created_at: "2026-12-19T10:15:00+00:00".into(),
            agents: vec!["a1".into(), "a2".into()],
            gateway_schema: 1,
            agent_schema: 1,
            incomplete: vec!["agent a2: database not copied".into()],
            key: String::new(),
        };
        let kind = lanting_core::backup::Kind::BeforeUpdate;
        write_note(&archive, &manifest, kind, Some("v0.4.2")).expect("note");
        let path = lanting_core::backup::note_path(&archive);
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        let note: lanting_core::backup::Note =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(note.agents, 2);
        assert_eq!(note.kind, kind);
        assert_eq!(note.for_release.as_deref(), Some("v0.4.2"));
        assert_eq!(note.incomplete, manifest.incomplete);
        assert_eq!(note.created_at, manifest.created_at);
        // Written again whole; no temporary file is left.
        let manual = lanting_core::backup::Kind::Manual;
        write_note(&archive, &manifest, manual, None).expect("again");
        let note: lanting_core::backup::Note =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!((note.kind, note.for_release), (manual, None));
        assert_eq!(
            names(dir.path()),
            ["lanting-backup-20261219-101500.tar.gz.json"]
        );
    }

    #[test]
    fn an_incomplete_backup_removes_no_older_one() {
        let dir = tempfile::tempdir().expect("dir");
        let old = dir.path().join("lanting-backup-20261201-000000.tar.gz");
        let made = dir.path().join("lanting-backup-20261202-000000.tar.gz");
        fs::write(&old, "archive").unwrap();
        fs::write(&made, "archive").unwrap();
        let mut manifest = Manifest {
            format: FORMAT,
            lanting_version: "0.4.1".into(),
            created_at: "2026-12-02T00:00:00+00:00".into(),
            agents: vec!["a1".into()],
            gateway_schema: 1,
            agent_schema: 1,
            incomplete: vec!["agent a1: database not copied".into()],
            key: String::new(),
        };
        assert!(prune_after(&made, &manifest, 1).is_empty());
        assert!(old.is_file(), "kept while the new one is incomplete");
        // A path that names no directory (HOME set empty) is not pruned.
        manifest.incomplete.clear();
        let bare = Path::new("lanting-backup-20261202-000000.tar.gz");
        assert!(prune_after(bare, &manifest, 1).is_empty());
        assert!(prune_after(&made, &manifest, 0).is_empty());
        assert!(old.is_file());
        assert_eq!(prune_after(&made, &manifest, 1), std::slice::from_ref(&old));
        assert!(!old.exists());
    }

    #[test]
    fn more_than_a_hundred_backups_kept_is_a_mistake() {
        let set = |kept: Option<u32>| CliConfig {
            backups_kept: kept,
            ..CliConfig::default()
        };
        assert_eq!(kept(&set(None)).unwrap(), 5);
        assert_eq!(kept(&set(Some(0))).unwrap(), 0);
        assert_eq!(kept(&set(Some(100))).unwrap(), 100);
        assert!(kept(&set(Some(101))).is_err());
        let cfg: CliConfig = toml::from_str("backups_kept = 3\n").unwrap();
        assert_eq!(kept(&cfg).unwrap(), 3);
    }
}
