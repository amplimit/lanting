//! Installed capability packs (issue #520): the records `lanting pack
//! install` keeps in `/etc/lanting/packs`, read again whenever they change,
//! and the mounts agents get from them. An installed pack's mounts and
//! tmpfs are every agent's, as `[[extra_mounts]]` and `[[tmpfs_mounts]]`
//! are, from the next start of each agent on: no gateway restart. An agent
//! running keeps the mounts it started with.
//!
//! Here too, the files of installed packs that enabling one for an agent
//! and its settings touch ([`crate::api::packs`]): its skills, read as root
//! from [`pack::FILES_DIR`] and placed in a workspace, and its settings
//! files, in its mounts. Neither is reached through a symbolic link.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use lanting_core::UserId;
use lanting_core::pack::{
    self, InstalledPack, PackManifest, PackSetting, PackSource, PackTmpfs, SettingKind,
    SettingValue, Signature,
};
use lanting_core::skill;
use lanting_db::DbError;
use lanting_spawner::{ExtraMount, MountMode, TmpfsMount};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use tracing::{debug, info, warn};

use crate::agent_files::WorkspaceDir;
use crate::skill_install;

/// How often the records are read again whatever the watcher says: a
/// change it missed (the directory made, removed and made again between
/// two looks) is picked up this late at the most.
const RESCAN: Duration = Duration::from_secs(60);

/// An installed pack, as the packs page will show it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackSummary {
    pub name: String,
    pub version: String,
    pub source: PackSource,
    pub signature: Signature,
}

impl PackSummary {
    fn of(record: &InstalledPack) -> Self {
        Self {
            name: record.manifest.name.clone(),
            version: record.manifest.version.clone(),
            source: record.source.clone(),
            signature: record.signature.clone(),
        }
    }

    fn source_text(&self) -> String {
        match &self.source {
            PackSource::Release { repository, tag } => format!("{repository} {tag}"),
            PackSource::File { path } => format!("the file {path}"),
        }
    }

    fn signature_text(&self) -> String {
        match &self.signature {
            Signature::Verified { key_id } => format!("verified with key {key_id}"),
            Signature::Unsigned => "unsigned".into(),
        }
    }
}

/// The records of the installed packs, by name, as read at one time.
pub type Installed = BTreeMap<String, InstalledPack>;

/// Why the packs could not be read: `lanting pack` holds its lock for an
/// install, update or removal under way.
pub const BUSY: &str = "lanting pack is changing the installed packs: try again once it is done";

/// The installed packs: the records that read, by name.
#[derive(Debug, Clone)]
pub struct Packs {
    dir: Arc<PathBuf>,
    /// The uid records and their directory are owned by: root's on a host.
    owner: u32,
    /// The host's `/`, where mounts are resolved: a directory in tests.
    root: Arc<PathBuf>,
    installed: Arc<ArcSwap<Installed>>,
    /// Why each record that did not read did not, as last warned of, so a
    /// read that changes nothing warns of nothing again.
    refused: Arc<Mutex<BTreeMap<PathBuf, String>>>,
    reads: Arc<std::sync::atomic::AtomicUsize>,
    /// Told when a read finds the records changed ([`Self::audit`]).
    changed: Arc<tokio::sync::Notify>,
}

impl Packs {
    /// The packs installed on this host.
    pub fn system() -> Self {
        Self::new(PathBuf::from(pack::REGISTRY_DIR), 0, PathBuf::from("/"))
    }

    /// The packs recorded in `dir`, by records owned by `owner`, whose
    /// mounts are resolved below `root`; read once now.
    pub fn new(dir: PathBuf, owner: u32, root: PathBuf) -> Self {
        let packs = Self {
            dir: Arc::new(dir),
            owner,
            root: Arc::new(root),
            installed: Arc::default(),
            refused: Arc::default(),
            reads: Arc::default(),
            changed: Arc::default(),
        };
        let read = packs.read();
        packs.installed.store(Arc::new(read));
        packs
    }

    /// The installed packs, by name.
    pub fn installed(&self) -> Vec<PackSummary> {
        self.installed
            .load()
            .values()
            .map(PackSummary::of)
            .collect()
    }

    /// Read the records again, and say what changed. Whether anything did.
    pub fn reload(&self) -> bool {
        let read = self.read();
        let old = self.installed.load_full();
        let mut changed = false;
        for (name, record) in &read {
            let summary = PackSummary::of(record);
            match old.get(name) {
                None => info!(
                    pack = %name,
                    version = %summary.version,
                    source = %summary.source_text(),
                    signature = %summary.signature_text(),
                    "pack installed: agents started from now on get its mounts"
                ),
                Some(before) if before.text().ok() != record.text().ok() => info!(
                    pack = %name,
                    from = %before.manifest.version,
                    to = %summary.version,
                    source = %summary.source_text(),
                    signature = %summary.signature_text(),
                    "pack updated: agents started from now on get its mounts"
                ),
                Some(_) => continue,
            }
            changed = true;
        }
        for (name, record) in old.iter() {
            if !read.contains_key(name) {
                info!(
                    pack = %name,
                    version = %record.manifest.version,
                    "pack removed: agents started from now on do not get its mounts"
                );
                changed = true;
            }
        }
        if changed {
            self.installed.store(Arc::new(read));
            self.changed.notify_one();
        }
        changed
    }

    fn read(&self) -> Installed {
        self.reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut read = BTreeMap::new();
        let mut refused = BTreeMap::new();
        match pack::read_registry(&self.dir, self.owner) {
            Ok(files) => {
                for file in files {
                    match file.read {
                        Ok(record) => {
                            read.insert(record.manifest.name.clone(), record);
                        }
                        Err(e) => {
                            refused.insert(file.path, e.to_string());
                        }
                    }
                }
            }
            Err(e) => {
                refused.insert(self.dir.as_ref().clone(), e.to_string());
            }
        }
        let mut warned = self
            .refused
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (path, why) in &refused {
            if warned.get(path) != Some(why) {
                warn!(
                    record = %path.display(),
                    error = %why,
                    "pack record ignored: agents do not get its mounts"
                );
            }
        }
        *warned = refused;
        read
    }

    /// The mounts of the packs `installed` that resolve where they may, at
    /// the paths their manifests give, their tmpfs mounts, and why each
    /// mount left out is. Reads the host: not to be run on the runtime.
    fn mounts(&self, installed: &Installed) -> PackMounts {
        let mut found = PackMounts::default();
        for record in installed.values() {
            let name = &record.manifest.name;
            for mount in &record.manifest.mounts {
                // Bound at the path the manifest gives, which agents use
                // (a link there, such as the video pack's, is followed
                // again by the spawner): every link on the way is in a
                // directory only root may write in, as checked here.
                let reason = match pack::resolve_mount(&self.root, &mount.path, self.owner) {
                    Ok(_) => {
                        let path = PathBuf::from(&mount.path);
                        if !found.mounts.iter().any(|m| m.path == path) {
                            found.mounts.push(ExtraMount {
                                path,
                                mode: MountMode::Ro,
                            });
                        }
                        continue;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        "the mount does not exist: agents start without it".to_string()
                    }
                    Err(e) => format!("the mount is refused: {e}; agents start without it"),
                };
                found.problems.push(Problem {
                    pack: name.clone(),
                    mount: mount.path.clone(),
                    reason,
                });
            }
            found.tmpfs.extend(
                record
                    .manifest
                    .tmpfs
                    .iter()
                    .map(|tmpfs| (name.clone(), tmpfs.clone())),
            );
        }
        found
    }

    /// Whether `event` is of the records: made, changed or removed in
    /// their directory, or the directory itself or one above it made or
    /// removed. Opening and reading them, as [`Self::reload`] does, is not.
    fn concerns(dir: &Path, event: &notify::Event) -> bool {
        use notify::EventKind;
        matches!(
            event.kind,
            EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
        ) && event
            .paths
            .iter()
            .any(|path| path.starts_with(dir) || dir.starts_with(path))
    }

    /// What to watch: the records' directory, or, while there is none, the
    /// nearest directory above it, where it will be made.
    fn watch_target(&self) -> Option<(PathBuf, u64)> {
        use std::os::unix::fs::MetadataExt as _;
        self.dir.ancestors().find_map(|dir| {
            std::fs::metadata(dir)
                .ok()
                .filter(std::fs::Metadata::is_dir)
                .map(|meta| (dir.to_path_buf(), meta.ino()))
        })
    }

    /// Read the records again whenever their directory changes (after
    /// `debounce`, which gathers the events of one install), and every
    /// [`RESCAN`] in any case.
    pub fn watch(&self, debounce: Duration) -> tokio::task::JoinHandle<()> {
        let packs = self.clone();
        tokio::spawn(async move { packs.run_watch(debounce).await })
    }

    async fn run_watch(self, debounce: Duration) {
        use notify::{EventKindMask, RecursiveMode, Watcher as _};

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        // Closed when there is no watcher: then only the rescans read.
        let mut open = true;
        let dir = Arc::clone(&self.dir);
        let handler = move |event: notify::Result<notify::Event>| {
            if event.is_ok_and(|event| Self::concerns(&dir, &event)) {
                let _ = tx.send(());
            }
        };
        // No access events: reading the records would wake the watcher.
        let config = notify::Config::default().with_event_kinds(EventKindMask::CORE);
        let mut watcher = match notify::RecommendedWatcher::new(handler, config) {
            Ok(watcher) => Some(watcher),
            Err(e) => {
                warn!(
                    error = %e,
                    dir = %self.dir.display(),
                    "cannot watch the pack records; they are read again every minute"
                );
                None
            }
        };
        info!(dir = %self.dir.display(), "watching the pack records");
        let mut watched: Option<(PathBuf, u64)> = None;
        loop {
            if let Some(watcher) = watcher.as_mut() {
                let target = self.watch_target();
                if target != watched {
                    if let Some((old, _)) = watched.take() {
                        let _ = watcher.unwatch(&old);
                    }
                    if let Some((dir, ino)) = target {
                        match watcher.watch(&dir, RecursiveMode::NonRecursive) {
                            Ok(()) => watched = Some((dir, ino)),
                            Err(e) => debug!(dir = %dir.display(), error = %e, "cannot watch"),
                        }
                    }
                }
            }
            tokio::select! {
                event = rx.recv(), if open => open = event.is_some(),
                () = tokio::time::sleep(RESCAN) => {}
            }
            let deadline = tokio::time::Instant::now() + debounce;
            while matches!(
                tokio::time::timeout_at(deadline, rx.recv()).await,
                Ok(Some(()))
            ) {}
            let packs = self.clone();
            if let Err(e) = tokio::task::spawn_blocking(move || packs.reload()).await {
                warn!(error = %e, "reading the pack records failed");
            }
        }
    }

    /// How many times the records were read.
    #[cfg(test)]
    fn reads(&self) -> usize {
        self.reads.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// Files of one skill of a pack, at most, their bytes in all, and how many
/// directories deep they are.
const MAX_SKILL_FILES: usize = 1000;
const MAX_SKILL_BYTES: u64 = 50 * 1024 * 1024;
const MAX_SKILL_DEPTH: usize = 12;

/// Bytes of a settings file of a pack, at most.
const MAX_SETTINGS_BYTES: u64 = 1024 * 1024;

/// How long reading a pack's skills waits for a `lanting pack` that holds
/// its lock, as one `lanting pack` waits for another.
const LOCK_WAIT: Duration = Duration::from_secs(2);

/// A skill of an installed pack, read from its files, to be placed in a
/// workspace.
#[derive(Debug, Clone)]
pub struct PackSkill {
    /// The folder of the workspace's `skills/` it is placed in.
    pub folder: String,
    pub files: BTreeMap<String, skill_install::File>,
}

/// What placing a pack's skills in a workspace did: the folders of
/// `skills/` written, and those that had something in them already, left
/// as they were.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Placed {
    pub written: Vec<String>,
    pub kept: Vec<String>,
}

/// One of a pack's settings, with the value its file gives it (its default
/// when the file does not, or gives one it may not hold) and whether the
/// file gives it one.
#[derive(Debug, Clone)]
pub struct SettingState {
    pub setting: PackSetting,
    pub value: SettingValue,
    pub set: bool,
}

/// The folders of `skills/` the skills `skills` of the pack `pack` are
/// placed in: `<pack>` for a pack of one skill; for one of several,
/// `<pack>-<directory>`, by the directory the skill is (or its `SKILL.md`
/// is in), `<pack>` for a `SKILL.md` at the top of the pack. Two skills of
/// one folder are refused.
pub fn skill_folders(pack: &str, skills: &[String]) -> Result<Vec<String>, String> {
    if let [_] = skills {
        return Ok(vec![pack.to_string()]);
    }
    let mut folders = Vec::with_capacity(skills.len());
    for path in skills {
        let mut names: Vec<&str> = path.split('/').collect();
        if names.last() == Some(&"SKILL.md") {
            names.pop();
        }
        let folder = match names.last() {
            Some(dir) => format!("{pack}-{dir}"),
            None => pack.to_string(),
        };
        if folders.contains(&folder) {
            return Err(format!(
                "two of the pack's skills would be placed in skills/{folder}/: their \
                 directories need names of their own"
            ));
        }
        folders.push(folder);
    }
    Ok(folders)
}

/// Why the entry of `meta` is not taken as part of a pack's skill.
fn refused_kind(meta: &std::fs::Metadata) -> &'static str {
    use std::os::unix::fs::FileTypeExt as _;
    let kind = meta.file_type();
    if kind.is_symlink() {
        "is a symbolic link: a pack's skills are directories and regular files only"
    } else if kind.is_fifo() || kind.is_socket() || kind.is_block_device() || kind.is_char_device()
    {
        "is a device, a FIFO or a socket: a pack's skills are directories and regular files only"
    } else {
        "is not a directory or a regular file"
    }
}

/// The name and value of a `name=value` line of a settings file, both
/// trimmed; `None` for a line that is blank or a comment (`#`), and for one
/// whose name has a space in it, such as a shell's `export name=value`: a
/// settings file is not a shell's, and sets names only as `name=value`.
fn setting_line(line: &str) -> Option<(&str, &str)> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let (name, value) = line.split_once('=')?;
    let name = name.trim();
    if name.is_empty() || name.contains(char::is_whitespace) {
        return None;
    }
    Some((name, value.trim()))
}

/// The text of a settings file after the byte order mark it may start with,
/// which is no part of its first line.
fn without_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

/// What the text `raw` of a settings file holds, for a setting of `kind`.
pub fn setting_value(kind: SettingKind, raw: &str) -> Option<SettingValue> {
    match kind {
        SettingKind::Int => raw.parse().ok().map(SettingValue::Int),
        SettingKind::Bool => match raw {
            "true" => Some(SettingValue::Bool(true)),
            "false" => Some(SettingValue::Bool(false)),
            _ => None,
        },
        SettingKind::Text => Some(SettingValue::Text(raw.to_string())),
    }
}

/// `value` as a settings file has it.
fn setting_text(value: &SettingValue) -> String {
    match value {
        SettingValue::Bool(b) => b.to_string(),
        SettingValue::Int(n) => n.to_string(),
        SettingValue::Text(text) => text.clone(),
    }
}

/// The text of a settings file, `text`, with each of `values` (by name, as
/// files have them) set: every line that sets one changed, each of them
/// where a name is set twice, and a line added at the end for each no line
/// sets, ending as the file's first line does (`\r\n` or `\n`). Every other
/// line, comments, blank ones and `export name=value` too, is kept as it
/// was, with its line ending, and so is a byte order mark at the start.
pub fn rewrite_settings(text: &str, values: &BTreeMap<String, String>) -> String {
    let lines = without_bom(text);
    let bom = &text[..text.len() - lines.len()];
    let newline = match lines.split_once('\n') {
        Some((first, _)) if first.ends_with('\r') => "\r\n",
        _ => "\n",
    };
    let mut out = String::with_capacity(text.len() + 64);
    out.push_str(bom);
    let mut seen = BTreeSet::new();
    for line in lines.split_inclusive('\n') {
        let (body, ending) = match line.strip_suffix("\r\n") {
            Some(body) => (body, "\r\n"),
            None => match line.strip_suffix('\n') {
                Some(body) => (body, "\n"),
                None => (line, ""),
            },
        };
        match setting_line(body).and_then(|(name, _)| values.get_key_value(name)) {
            Some((name, value)) => {
                out.push_str(&format!("{name}={value}{ending}"));
                seen.insert(name.as_str());
            }
            None => out.push_str(line),
        }
    }
    for (name, value) in values {
        if seen.contains(name.as_str()) {
            continue;
        }
        if out.len() > bom.len() && !out.ends_with('\n') {
            out.push_str(newline);
        }
        out.push_str(&format!("{name}={value}{newline}"));
    }
    out
}

/// `values` checked against the settings `manifest` declares (a name it
/// declares, a value [`PackSetting::accepts`]), as each file is to have
/// them: by file, by name, as text.
pub fn check_settings(
    manifest: &PackManifest,
    values: &BTreeMap<String, SettingValue>,
) -> Result<BTreeMap<String, BTreeMap<String, String>>, String> {
    let mut by_file: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for (name, value) in values {
        let Some(setting) = manifest.settings.iter().find(|s| s.name == *name) else {
            let declared: Vec<&str> = manifest.settings.iter().map(|s| s.name.as_str()).collect();
            return Err(if declared.is_empty() {
                format!("the {} pack has no settings", manifest.name)
            } else {
                format!(
                    "the {} pack has no setting {name:?}; its settings are {}",
                    manifest.name,
                    declared.join(", ")
                )
            });
        };
        setting.accepts(value)?;
        by_file
            .entry(setting.file.clone())
            .or_default()
            .insert(name.clone(), setting_text(value));
    }
    Ok(by_file)
}

impl Packs {
    /// The records of the installed packs as they are now, which stay as
    /// they are whatever is installed, updated or removed after.
    pub fn snapshot(&self) -> Arc<Installed> {
        self.installed.load_full()
    }

    /// The record of the installed pack `name`.
    pub fn record(&self, name: &str) -> Option<InstalledPack> {
        self.installed.load().get(name).cloned()
    }

    /// Why `dir`, at `shown`, may be written by someone but the owner of the
    /// records, if it may.
    fn owned(&self, dir: &WorkspaceDir, shown: &str) -> std::io::Result<()> {
        use std::os::unix::fs::MetadataExt as _;
        let meta = dir.metadata()?;
        if meta.uid() != self.owner || meta.mode() & 0o022 != 0 {
            return Err(std::io::Error::other(format!(
                "{shown} is not a directory owned by uid {} that no one else may write in",
                self.owner
            )));
        }
        Ok(())
    }

    /// The directory `path` (absolute) of the host, opened from its `/` one
    /// name at a time, none of them followed if it is a link (`O_NOFOLLOW`),
    /// each owned by the owner of the records and writable by no one else;
    /// `Ok(None)` when one of them does not exist.
    fn open_dir(&self, path: &str) -> std::io::Result<Option<WorkspaceDir>> {
        let mut dir = WorkspaceDir::open(&self.root)?;
        self.owned(&dir, "/")?;
        let mut at = String::new();
        for name in path.split('/').filter(|name| !name.is_empty()) {
            at.push('/');
            at.push_str(name);
            let next = dir.subdir(name).map_err(|e| {
                std::io::Error::new(
                    e.kind(),
                    format!("{at}: {e} (a link on the way is not followed)"),
                )
            })?;
            let Some(next) = next else {
                return Ok(None);
            };
            self.owned(&next, &at)?;
            dir = next;
        }
        Ok(Some(dir))
    }

    /// The installed pack `name`, by its record as it is now, and its skills
    /// ([`Self::skills_of`]), both read while the lock of `lanting pack` is
    /// held, shared ([`pack::LOCK_FILE`]): an install, update or removal
    /// under way waits, or is waited for, so the skills are of the record's
    /// version. `Ok(None)` when the pack is not installed. Blocks.
    pub fn read_skills(
        &self,
        name: &str,
    ) -> Result<Option<(InstalledPack, Vec<PackSkill>)>, String> {
        let _held = self.lock()?;
        self.reload();
        let Some(record) = self.record(name) else {
            return Ok(None);
        };
        let skills = self.skills_of(&record)?;
        Ok(Some((record, skills)))
    }

    /// The lock of `lanting pack`, shared, waiting up to [`LOCK_WAIT`] for a
    /// run of it to end; `None` while there is no [`pack::FILES_DIR`], which
    /// the first run makes. Let go when the file is closed.
    fn lock(&self) -> Result<Option<std::fs::File>, String> {
        let files = pack::FILES_DIR;
        let Some(dir) = self
            .open_dir(files)
            .map_err(|e| format!("the packs' files: {e}"))?
        else {
            return Ok(None);
        };
        let shown = format!("{files}/{}", pack::LOCK_FILE);
        let file = dir
            .open_lock(pack::LOCK_FILE)
            .map_err(|e| format!("{shown}: {e}"))?;
        let until = Instant::now() + LOCK_WAIT;
        loop {
            match file.try_lock_shared() {
                Ok(()) => return Ok(Some(file)),
                Err(std::fs::TryLockError::WouldBlock) if Instant::now() < until => {
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(std::fs::TryLockError::WouldBlock) => return Err(BUSY.into()),
                Err(std::fs::TryLockError::Error(e)) => {
                    return Err(format!("{shown} cannot be locked: {e}"));
                }
            }
        }
    }

    /// The skills of the installed pack `record`, read as root from its
    /// files in [`pack::FILES_DIR`], each folder of `skills/` it goes in
    /// ([`skill_folders`]). A symbolic link anywhere in them, or anything but
    /// a directory or a regular file, refuses them all, as does a directory
    /// or a file on the way that others than root may write in, or a skill
    /// without a `SKILL.md` that reads. A skill named as a `SKILL.md` is
    /// that file alone, not what is beside it. Blocks.
    pub fn skills_of(&self, record: &InstalledPack) -> Result<Vec<PackSkill>, String> {
        let manifest = &record.manifest;
        if manifest.skills.is_empty() {
            return Ok(Vec::new());
        }
        let folders = skill_folders(&manifest.name, &manifest.skills)?;
        let files_dir = format!("{}/{}", pack::FILES_DIR, manifest.name);
        let top = self
            .open_dir(&files_dir)
            .map_err(|e| format!("the pack's files: {e}"))?
            .ok_or_else(|| {
                format!("the pack's files are not in {files_dir}: install the pack again")
            })?;
        manifest
            .skills
            .iter()
            .zip(folders)
            .map(|(path, folder)| {
                let shown = format!("{files_dir}/{path}");
                let files = self
                    .read_skill(&top, path, &shown)
                    .map_err(|why| format!("{shown}: {why}"))?;
                Ok(PackSkill { folder, files })
            })
            .collect()
    }

    fn read_skill(
        &self,
        top: &WorkspaceDir,
        path: &str,
        shown: &str,
    ) -> Result<BTreeMap<String, skill_install::File>, String> {
        let text = |e: std::io::Error| e.to_string();
        let mut names: Vec<&str> = path.split('/').collect();
        let last = names.pop().ok_or("an empty path")?;
        let mut held: Option<WorkspaceDir> = None;
        for name in names {
            let next = held
                .as_ref()
                .unwrap_or(top)
                .subdir(name)
                .map_err(|e| format!("{name}: {e} (a link on the way is not followed)"))?
                .ok_or_else(|| format!("{name} is not in the pack's files"))?;
            self.owned(&next, shown).map_err(text)?;
            held = Some(next);
        }
        let dir = held.as_ref().unwrap_or(top);
        let meta = dir
            .metadata_of(last)
            .map_err(text)?
            .ok_or("it is not in the pack's files")?;
        let mut files = BTreeMap::new();
        let mut bytes = 0;
        if meta.file_type().is_file() {
            if last != "SKILL.md" {
                return Err("a skill is a SKILL.md or a directory holding one".into());
            }
            self.read_file(dir, last, "SKILL.md", &mut files, &mut bytes)?;
        } else if meta.file_type().is_dir() {
            let sub = dir
                .subdir(last)
                .map_err(|e| format!("{e} (a link is not followed)"))?
                .ok_or("it is gone")?;
            self.owned(&sub, shown).map_err(text)?;
            self.read_tree(&sub, "", 0, &mut files, &mut bytes)?;
        } else {
            return Err(format!("it {}", refused_kind(&meta)));
        }
        let skill_md = files.get("SKILL.md").ok_or("it holds no SKILL.md")?;
        let content =
            std::str::from_utf8(&skill_md.bytes).map_err(|_| "its SKILL.md is not UTF-8")?;
        skill::parse(content).map_err(|e| format!("its SKILL.md: {e}"))?;
        Ok(files)
    }

    fn read_tree(
        &self,
        dir: &WorkspaceDir,
        at: &str,
        depth: usize,
        files: &mut BTreeMap<String, skill_install::File>,
        bytes: &mut u64,
    ) -> Result<(), String> {
        if depth > MAX_SKILL_DEPTH {
            return Err(format!(
                "{at} is more than {MAX_SKILL_DEPTH} directories deep"
            ));
        }
        let (entries, more) = dir
            .entries(MAX_SKILL_FILES)
            .map_err(|e| format!("{at}: {e}"))?;
        if more {
            return Err(format!("more than {MAX_SKILL_FILES} files"));
        }
        for (name, meta) in entries {
            let path = if at.is_empty() {
                name.clone()
            } else {
                format!("{at}/{name}")
            };
            let kind = meta.file_type();
            if kind.is_dir() {
                let sub = dir
                    .subdir(&name)
                    .map_err(|e| format!("{path}: {e} (a link is not followed)"))?
                    .ok_or_else(|| format!("{path} is gone"))?;
                self.owned(&sub, &path).map_err(|e| e.to_string())?;
                self.read_tree(&sub, &path, depth + 1, files, bytes)?;
            } else if kind.is_file() {
                self.read_file(dir, &name, &path, files, bytes)?;
            } else {
                return Err(format!("{path} {}", refused_kind(&meta)));
            }
        }
        Ok(())
    }

    /// Each of the settings `manifest` declares, with what its file gives it,
    /// and why a file could not be read, if one could not. A file that is
    /// not there gives none. Blocks.
    pub fn settings_of(&self, manifest: &PackManifest) -> (Vec<SettingState>, Vec<String>) {
        let mut problems = Vec::new();
        let mut read: BTreeMap<&str, BTreeMap<String, String>> = BTreeMap::new();
        for setting in &manifest.settings {
            if read.contains_key(setting.file.as_str()) {
                continue;
            }
            let lines = match self.read_settings_file(&setting.file) {
                Ok(Some(text)) => without_bom(&text)
                    .lines()
                    .filter_map(setting_line)
                    .map(|(name, value)| (name.to_string(), value.to_string()))
                    .collect(),
                Ok(None) => BTreeMap::new(),
                Err(why) => {
                    problems.push(format!("{}: {why}", setting.file));
                    BTreeMap::new()
                }
            };
            read.insert(setting.file.as_str(), lines);
        }
        let states = manifest
            .settings
            .iter()
            .map(|setting| {
                let given = read
                    .get(setting.file.as_str())
                    .and_then(|lines| lines.get(&setting.name))
                    .and_then(|raw| setting_value(setting.kind, raw))
                    .filter(|value| setting.accepts(value).is_ok());
                SettingState {
                    setting: setting.clone(),
                    set: given.is_some(),
                    value: given.unwrap_or_else(|| setting.default.clone()),
                }
            })
            .collect();
        (states, problems)
    }

    /// The directory of the absolute `file`, and the file's name in it.
    fn file_dir(&self, file: &str) -> Result<(WorkspaceDir, String), String> {
        let (dir, name) = file
            .rsplit_once('/')
            .filter(|(_, name)| !name.is_empty())
            .ok_or_else(|| format!("{file} is not a file's path"))?;
        let opened = self
            .open_dir(dir)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("{dir} is not there: install the pack again"))?;
        Ok((opened, name.to_string()))
    }

    /// What the settings file `file` holds; `None` when it is not there.
    fn read_settings_file(&self, file: &str) -> Result<Option<String>, String> {
        let (dir, name) = self.file_dir(file)?;
        match dir.read_bytes(&name, MAX_SETTINGS_BYTES) {
            Ok(Some(bytes)) => String::from_utf8(bytes)
                .map(Some)
                .map_err(|_| "it is not UTF-8".to_string()),
            Ok(None) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    /// Set `values` in the settings files of the installed pack `name`, as
    /// [`Self::write_settings`] does, while the lock of `lanting pack` is
    /// held, shared ([`pack::LOCK_FILE`]), and by its record as it is read
    /// again under it: a `lanting pack update`, which reads the settings
    /// files before the pack's installer runs and writes them back after,
    /// waits or is waited for, so neither undoes the other, and the values
    /// are checked by the manifest installed. Refused when the pack is not
    /// installed any more, or its record is not `seen` any more (updated or
    /// installed again since). With the record. Blocks.
    pub fn set_settings(
        &self,
        name: &str,
        seen: &InstalledPack,
        values: &BTreeMap<String, SettingValue>,
    ) -> Result<InstalledPack, SettingsRefused> {
        let _held = self.lock().map_err(SettingsRefused::NotWritten)?;
        self.reload();
        let record = self.record(name).ok_or(SettingsRefused::Gone)?;
        if record.manifest.version != seen.manifest.version || record.sha256 != seen.sha256 {
            return Err(SettingsRefused::Updated(record.manifest.version));
        }
        check_settings(&record.manifest, values).map_err(SettingsRefused::Invalid)?;
        self.write_settings(&record.manifest, values)
            .map_err(SettingsRefused::NotWritten)?;
        Ok(record)
    }

    /// Set `values` in the settings files of `manifest`: checked first
    /// ([`check_settings`]), then each file rewritten
    /// ([`rewrite_settings`]) as a new file beside it, renamed over it, and
    /// the rename written to disk. The new file has the old one's owner,
    /// group and permission bits; one there was none of is its directory's
    /// owner's (root's), mode 0644. No link on the way to a file, or the
    /// file, is followed. The pack's tools read them on their next command.
    /// Blocks.
    fn write_settings(
        &self,
        manifest: &PackManifest,
        values: &BTreeMap<String, SettingValue>,
    ) -> Result<(), String> {
        use std::os::unix::fs::MetadataExt as _;
        for (file, values) in check_settings(manifest, values)? {
            let failed = |e: std::io::Error| format!("{file}: {e}");
            let (dir, name) = self.file_dir(&file)?;
            let (text, was) = match dir.read_with_metadata(&name, MAX_SETTINGS_BYTES) {
                Ok(Some((bytes, meta))) => (
                    String::from_utf8(bytes).map_err(|_| format!("{file} is not UTF-8"))?,
                    Some(meta),
                ),
                Ok(None) => (String::new(), None),
                Err(e) => return Err(failed(e)),
            };
            let written = rewrite_settings(&text, &values);
            let part = format!(".{name}.lanting-{}", uuid::Uuid::now_v7().simple());
            let made = match &was {
                Some(meta) => dir.create_owned(
                    &part,
                    written.as_bytes(),
                    meta.mode() & 0o777,
                    meta.uid(),
                    meta.gid(),
                ),
                None => dir.create_with_mode(&part, written.as_bytes(), 0o644),
            };
            if let Err(e) = made.and_then(|()| dir.replace(&part, &name)) {
                let _ = dir.remove(&part);
                return Err(failed(e));
            }
            dir.sync().map_err(failed)?;
        }
        Ok(())
    }
}

impl Packs {
    /// Read the regular file `name` of `dir`, at `path` in its skill, into
    /// `files`, counting its bytes into `bytes`: only a file owned by the
    /// owner of the records that no one else may write, as the file opened
    /// is, not whatever has its name.
    fn read_file(
        &self,
        dir: &WorkspaceDir,
        name: &str,
        path: &str,
        files: &mut BTreeMap<String, skill_install::File>,
        bytes: &mut u64,
    ) -> Result<(), String> {
        use std::os::unix::fs::MetadataExt as _;
        if files.len() >= MAX_SKILL_FILES {
            return Err(format!("more than {MAX_SKILL_FILES} files"));
        }
        let (read, meta) = dir
            .read_with_metadata(name, MAX_SKILL_BYTES)
            .map_err(|e| format!("{path}: {e}"))?
            .ok_or_else(|| format!("{path} is gone"))?;
        if meta.uid() != self.owner || meta.mode() & 0o022 != 0 {
            return Err(format!(
                "{path} is not a file owned by uid {} that no one else may write",
                self.owner
            ));
        }
        *bytes += read.len() as u64;
        if *bytes > MAX_SKILL_BYTES {
            return Err(format!(
                "more than {} MB of files",
                MAX_SKILL_BYTES / (1024 * 1024)
            ));
        }
        files.insert(
            path.to_string(),
            skill_install::File {
                bytes: read.into(),
                executable: meta.mode() & 0o111 != 0,
            },
        );
        Ok(())
    }
}

/// Place `skills` in the workspace `workspace`, each in its folder of
/// `skills/`, written aside and moved into place whole, the agent's owner's
/// (the workspace's) as the agent's own skills are. A folder that has
/// anything in it already is left as it is, not overwritten. Nothing in the
/// workspace is followed if it is a link: it is the agent's to change. On
/// an error the folders written are taken out again. Blocks.
pub fn place_skills(workspace: &Path, skills: &[PackSkill]) -> Result<Placed, String> {
    let failed = |what: &str| {
        let what = what.to_string();
        move |e: std::io::Error| format!("{what}: {e}")
    };
    let ws = WorkspaceDir::open(workspace).map_err(failed("the workspace cannot be opened"))?;
    let bytes: usize = skills
        .iter()
        .flat_map(|s| s.files.values())
        .map(|f| f.bytes.len())
        .sum();
    ws.require_free(bytes as u64 + skill_install::MIN_FREE_BYTES)
        .map_err(|_| "the host is running out of disk space".to_string())?;
    ws.create_subdir_if_missing("skills")
        .map_err(failed("skills/ cannot be made"))?;
    let dir = ws
        .subdir("skills")
        .map_err(failed("skills/ cannot be opened"))?
        .ok_or("skills/ is gone")?;
    let mut placed = Placed::default();
    for skill in skills {
        let folder = &skill.folder;
        let put = dir
            .has(folder)
            .map_err(failed(&format!("skills/{folder}/")))
            .and_then(|there| {
                if there {
                    return Ok(false);
                }
                let part = format!(".part-{}", uuid::Uuid::now_v7().simple());
                let written = skill_install::write_all(&ws, &part, &skill.files)
                    .and_then(|()| ws.move_dir(&part, &dir, folder));
                match written {
                    Ok(()) => Ok(true),
                    Err(e) => {
                        let _ = ws.remove_tree(&part);
                        Err(format!("skills/{folder}/ could not be written: {e}"))
                    }
                }
            });
        match put {
            Ok(true) => placed.written.push(folder.clone()),
            Ok(false) => placed.kept.push(folder.clone()),
            Err(why) => {
                for written in &placed.written {
                    let _ = dir.remove_tree(written);
                }
                return Err(why);
            }
        }
    }
    Ok(placed)
}

/// Why one of a pack's mounts is not as its manifest asks: warned of once,
/// until it changes, not at every start of every agent.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Problem {
    pack: String,
    mount: String,
    reason: String,
}

/// The installed packs' mounts that may be had, their tmpfs mounts by
/// pack, and why the mounts left out are.
#[derive(Debug, Default)]
struct PackMounts {
    mounts: Vec<ExtraMount>,
    tmpfs: Vec<(String, PackTmpfs)>,
    problems: Vec<Problem>,
}

/// The mounts one start of an agent gets, worked out once for it: what the
/// spawner binds and mounts and what the runtime's Welcome says are the
/// same, whatever is installed or removed meanwhile. With the records of
/// the packs they are of, by which the agent's policy is resolved for the
/// spawner and for the Welcome, so the MCP servers of its packs are those
/// of the files it has mounted.
#[derive(Debug, Clone, Default)]
pub struct AgentMounts {
    pub extra_mounts: Vec<ExtraMount>,
    pub tmpfs_mounts: Vec<TmpfsMount>,
    pub packs: Arc<Installed>,
}

impl AgentMounts {
    pub fn extra_wire(&self) -> Vec<lanting_proto::ExtraMountWire> {
        self.extra_mounts
            .iter()
            .map(|m| lanting_proto::ExtraMountWire {
                path: m.path.display().to_string(),
                mode: m.mode.as_wire_str().to_string(),
            })
            .collect()
    }

    pub fn tmpfs_wire(&self) -> Vec<lanting_proto::TmpfsMountWire> {
        self.tmpfs_mounts
            .iter()
            .map(|m| lanting_proto::TmpfsMountWire {
                path: m.path.display().to_string(),
                size_mb: m.size_mb,
            })
            .collect()
    }
}

/// Why a pack's settings were not set ([`Packs::set_settings`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsRefused {
    /// The pack is not installed.
    Gone,
    /// The pack was updated or installed again since its record was read:
    /// its version now.
    Updated(String),
    /// A setting its manifest does not declare, or a value it may not hold.
    Invalid(String),
    /// The lock of `lanting pack` or a file could not be had, or written.
    NotWritten(String),
}

/// The mounts of agents: `[[extra_mounts]]` and the skills for every agent,
/// `[[tmpfs_mounts]]`, and the installed packs'.
#[derive(Debug, Clone)]
pub struct Mounts {
    extra_mounts: Arc<Vec<ExtraMount>>,
    tmpfs_mounts: Arc<Vec<TmpfsMount>>,
    pub packs: Packs,
    /// The problems last warned of.
    warned: Arc<Mutex<BTreeSet<Problem>>>,
}

impl Mounts {
    pub fn new(extra_mounts: Vec<ExtraMount>, tmpfs_mounts: Vec<TmpfsMount>, packs: Packs) -> Self {
        Self {
            extra_mounts: Arc::new(extra_mounts),
            tmpfs_mounts: Arc::new(tmpfs_mounts),
            packs,
            warned: Arc::default(),
        }
    }

    /// The mounts of an agent starting now. Those of `config.toml` win
    /// where a pack names the same path, tmpfs mounts as bind mounts. The
    /// host is read off the runtime's threads.
    pub async fn for_agent(&self) -> Arc<AgentMounts> {
        let mounts = self.clone();
        match tokio::task::spawn_blocking(move || mounts.resolve()).await {
            Ok(resolved) => resolved,
            Err(e) => {
                warn!(
                    error = %e,
                    "working out the packs' mounts failed: the agent starts with config.toml's"
                );
                Arc::new(AgentMounts {
                    extra_mounts: self.extra_mounts.as_ref().clone(),
                    tmpfs_mounts: self.tmpfs_mounts.as_ref().clone(),
                    packs: Arc::default(),
                })
            }
        }
    }

    fn resolve(&self) -> Arc<AgentMounts> {
        let packs = self.packs.snapshot();
        let PackMounts {
            mounts,
            tmpfs,
            mut problems,
        } = self.packs.mounts(&packs);
        let mut extra_mounts = self.extra_mounts.as_ref().clone();
        for mount in mounts {
            if !extra_mounts.iter().any(|m| m.path == mount.path) {
                extra_mounts.push(mount);
            }
        }
        let (tmpfs_mounts, overridden) = merge_tmpfs(&self.tmpfs_mounts, &tmpfs);
        problems.extend(overridden);
        self.warn_once(problems);
        Arc::new(AgentMounts {
            extra_mounts,
            tmpfs_mounts,
            packs,
        })
    }

    fn warn_once(&self, problems: Vec<Problem>) {
        let problems: BTreeSet<Problem> = problems.into_iter().collect();
        let mut warned = self
            .warned
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for problem in problems.difference(&warned) {
            warn!(
                pack = %problem.pack,
                mount = %problem.mount,
                "{}",
                problem.reason
            );
        }
        *warned = problems;
    }
}

/// The tmpfs mounts of an agent: `config.toml`'s as it sets them, then
/// one for each other path the packs name, of the largest size one of them
/// asks for. A pack that asks for more than `config.toml` sets at the same
/// path does not get it, and is said to; `size_mb = 0` in `config.toml`
/// (the kernel's default, half the memory) is its choice too. Packs cannot
/// ask for 0.
fn merge_tmpfs(
    config: &[TmpfsMount],
    packs: &[(String, PackTmpfs)],
) -> (Vec<TmpfsMount>, Vec<Problem>) {
    let mut merged = config.to_vec();
    let mut overridden = Vec::new();
    for (pack, tmpfs) in packs {
        let path = PathBuf::from(&tmpfs.path);
        if let Some(set) = config.iter().find(|m| m.path == path) {
            if set.size_mb != 0 && tmpfs.size_mb > set.size_mb {
                overridden.push(Problem {
                    pack: pack.clone(),
                    mount: tmpfs.path.clone(),
                    reason: format!(
                        "the pack asks for a tmpfs of {} MB; config.toml's [[tmpfs_mounts]] \
                         sets {} MB, which agents get",
                        tmpfs.size_mb, set.size_mb
                    ),
                });
            }
            continue;
        }
        match merged[config.len()..].iter_mut().find(|m| m.path == path) {
            Some(kept) => kept.size_mb = kept.size_mb.max(tmpfs.size_mb),
            None => merged.push(TmpfsMount {
                path,
                size_mb: tmpfs.size_mb,
            }),
        }
    }
    (merged, overridden)
}

/// The actions of the audit log that say a pack was installed, updated or
/// removed on the host, with `lanting pack`, as the gateway saw its record
/// appear, change or go.
pub const HOST_ACTIONS: &[&str] = &["pack.installed", "pack.updated", "pack.removed"];

/// What the audit log last said of each pack's record, by pack: the action
/// ([`HOST_ACTIONS`]) and what was recorded with it.
pub type Audited = BTreeMap<String, (String, Value)>;

/// A change of the installed packs, to be audited.
#[derive(Debug, Clone, PartialEq)]
pub struct HostChange {
    pub action: &'static str,
    pub details: Value,
}

/// What the record `record` of the pack `name` says, as audited: its
/// version, the archive's sha256, where it came from, its signature, and
/// who installed it (`by`, its `installed_by`); `from`, the version it was
/// updated from. Done on the host (`on_host`), as `lanting user` and the
/// like are.
fn record_details(name: &str, record: &InstalledPack, from: Option<&str>) -> Value {
    let mut details = json!({
        "pack": name,
        "version": record.manifest.version,
        "sha256": record.sha256,
        "source": record.source,
        "signature": record.signature,
        "by": record.installed_by,
        "installed_at": record.installed_at,
        "on_host": true,
    });
    if let Some(from) = from {
        details["from"] = json!(from);
    }
    details
}

/// The changes of the installed packs `installed` since the audit log last
/// said of each (`audited`): a pack installed, one updated (to another
/// version, or another archive of it), one removed. A pack whose record is
/// as was audited is not said of again, so each change is audited once,
/// however often the records are read and the gateway started.
pub fn host_changes(installed: &Installed, audited: &Audited) -> Vec<HostChange> {
    let mut changes = Vec::new();
    for (name, record) in installed {
        let seen = audited
            .get(name)
            .filter(|(action, _)| action.as_str() != "pack.removed")
            .map(|(_, details)| details);
        match seen {
            None => changes.push(HostChange {
                action: "pack.installed",
                details: record_details(name, record, None),
            }),
            Some(details) => {
                let version = details.get("version").and_then(Value::as_str);
                let sha256 = details.get("sha256").and_then(Value::as_str);
                if version != Some(record.manifest.version.as_str())
                    || sha256 != Some(record.sha256.as_str())
                {
                    changes.push(HostChange {
                        action: "pack.updated",
                        details: record_details(name, record, version),
                    });
                }
            }
        }
    }
    for (name, (action, details)) in audited {
        if action.as_str() != "pack.removed" && !installed.contains_key(name) {
            changes.push(HostChange {
                action: "pack.removed",
                details: json!({
                    "pack": name,
                    "version": details.get("version"),
                    "by": "server",
                    "on_host": true,
                }),
            });
        }
    }
    changes
}

/// What the audit log last said of each pack's record ([`HOST_ACTIONS`]).
async fn audited(db: &SqlitePool) -> Result<Audited, DbError> {
    use lanting_db::repo::audit::{self, ListFilter};
    const PAGE: u32 = 500;
    let mut said = Audited::new();
    let mut before: Option<(chrono::DateTime<chrono::Utc>, String)> = None;
    loop {
        let page = audit::list(
            db,
            ListFilter {
                actions: HOST_ACTIONS,
                before: before.as_ref().map(|(at, _)| *at),
                before_id: before.as_ref().map(|(_, id)| id.clone()),
                limit: PAGE,
                ..ListFilter::default()
            },
        )
        .await?;
        let full = page.len() == PAGE as usize;
        if let Some(oldest) = page.last() {
            before = Some((oldest.created_at, oldest.id.clone()));
        }
        for entry in page {
            let Some(pack) = entry
                .details
                .get("pack")
                .and_then(Value::as_str)
                .map(str::to_string)
            else {
                continue;
            };
            // Newest first: a pack's first is what was last said of it.
            said.entry(pack).or_insert((entry.action, entry.details));
        }
        if !full {
            return Ok(said);
        }
    }
}

/// Audit, for `user`, what changed of the installed packs `installed` since
/// the audit log last said ([`host_changes`]). No one signed in to the
/// gateway did it: `details.by` says who ran `lanting pack`, as its record
/// says, or `server` when that is not known. How many changes there were.
pub async fn audit_host_changes(
    db: &SqlitePool,
    user: UserId,
    installed: &Installed,
) -> Result<usize, DbError> {
    let changes = host_changes(installed, &audited(db).await?);
    for change in &changes {
        crate::audit::record(db, user, None, None, change.action, change.details.clone()).await;
    }
    Ok(changes.len())
}

impl Packs {
    /// Audit, for `user`, the packs installed, updated and removed on the
    /// host ([`audit_host_changes`]): now, whenever a read finds the
    /// records changed, and every [`RESCAN`] in any case.
    pub fn audit(&self, db: SqlitePool, user: UserId) -> tokio::task::JoinHandle<()> {
        let packs = self.clone();
        tokio::spawn(async move {
            loop {
                if let Err(e) = audit_host_changes(&db, user, &packs.snapshot()).await {
                    warn!(error = %e, "could not audit the packs installed, updated or removed");
                }
                tokio::select! {
                    () = packs.changed.notified() => {}
                    () = tokio::time::sleep(RESCAN) => {}
                }
            }
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use std::fs::Permissions;
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

    use chrono::{DateTime, Utc};
    use lanting_core::pack::{PackManifest, RECORD_FORMAT};

    use super::*;

    /// Whether `path` is one of `mounts`.
    fn has(mounts: &[ExtraMount], path: &Path) -> bool {
        mounts.iter().any(|m| m.path == path)
    }

    /// The record of the pack `name`, with `mounts` and a `/dev/shm` of
    /// `shm_mb` if any.
    pub(crate) fn record(name: &str, mounts: &[&str], shm_mb: Option<u64>) -> String {
        let mut manifest = format!(
            "name = \"{name}\"\nversion = \"0.1.0\"\nlanting = \"0.4.0\"\n\
             description = {{ en = \"A pack.\" }}\n"
        );
        if shm_mb.is_some() {
            manifest.push_str("[limits]\nmemory_mb = 2048\n");
        }
        for mount in mounts {
            manifest.push_str(&format!("[[mounts]]\npath = \"{mount}\"\n"));
        }
        if let Some(size) = shm_mb {
            manifest.push_str(&format!(
                "[[tmpfs]]\npath = \"/dev/shm\"\nsize_mb = {size}\n"
            ));
        }
        installed(&manifest).text().expect("record")
    }

    /// The record of a pack of the manifest `manifest`.
    pub(crate) fn installed(manifest: &str) -> InstalledPack {
        let manifest = PackManifest::parse(manifest).expect("manifest");
        InstalledPack {
            format: RECORD_FORMAT,
            sha256: "a".repeat(64),
            installed_at: DateTime::parse_from_rfc3339("2026-12-24T09:30:00Z")
                .expect("time")
                .with_timezone(&Utc),
            installed_by: "it-admin".into(),
            source: PackSource::Release {
                repository: format!("amplimit/lanting-pack-{}", manifest.name),
                tag: format!("v{}", manifest.version),
            },
            signature: Signature::Verified {
                key_id: "0123456789abcdef".into(),
            },
            owned_mounts: Vec::new(),
            manifest,
        }
    }

    /// A host: `/` in a temporary directory, with `/opt/lanting` and the
    /// records' directory, both owned by whoever runs the tests, and
    /// writable by them alone.
    pub(crate) struct Host {
        pub(crate) root: tempfile::TempDir,
    }

    impl Host {
        pub(crate) fn new() -> Self {
            let host = Self {
                root: tempfile::tempdir().expect("tempdir"),
            };
            host.make("/opt/lanting");
            host.make("/etc/lanting/packs");
            host
        }

        pub(crate) fn owner(&self) -> u32 {
            std::fs::metadata(self.root.path()).expect("meta").uid()
        }

        pub(crate) fn dir(&self) -> PathBuf {
            self.root.path().join("etc/lanting/packs")
        }

        /// The packs of this host, as read by `owner`'s records.
        pub(crate) fn packs_of(&self, owner: u32) -> Packs {
            Packs::new(self.dir(), owner, self.root.path().to_path_buf())
        }

        pub(crate) fn packs(&self) -> Packs {
            self.packs_of(self.owner())
        }

        pub(crate) fn install(&self, name: &str, text: &str) {
            let path = self.dir().join(format!("{name}.toml"));
            std::fs::write(&path, text).expect("record");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("mode");
        }

        /// The directory `path`, and those above it, of mode 0755.
        pub(crate) fn make(&self, path: &str) {
            let path = self.root.path().join(path.trim_start_matches('/'));
            std::fs::create_dir_all(&path).expect("dir");
            for dir in path.ancestors().take_while(|dir| *dir != self.root.path()) {
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755))
                    .expect("mode");
            }
        }

        /// `path` on this host, by a path with no link on the way.
        pub(crate) fn at(&self, path: &str) -> PathBuf {
            std::fs::canonicalize(self.root.path())
                .expect("canonical")
                .join(path.trim_start_matches('/'))
        }
    }

    fn names(packs: &Packs) -> Vec<String> {
        packs.installed().into_iter().map(|p| p.name).collect()
    }

    #[test]
    fn records_are_read_with_their_source_and_signature() {
        let host = Host::new();
        host.install("browser", &record("browser", &[], None));
        let installed = host.packs().installed();
        assert_eq!(
            installed,
            [PackSummary {
                name: "browser".into(),
                version: "0.1.0".into(),
                source: PackSource::Release {
                    repository: "amplimit/lanting-pack-browser".into(),
                    tag: "v0.1.0".into(),
                },
                signature: Signature::Verified {
                    key_id: "0123456789abcdef".into(),
                },
            }]
        );
    }

    #[test]
    fn a_record_not_owned_by_root_is_ignored() {
        let host = Host::new();
        host.install("browser", &record("browser", &[], None));
        // Owned by whoever runs the tests, which is not the owner asked for.
        let packs = host.packs_of(host.owner().wrapping_add(1));
        assert!(packs.installed().is_empty());
    }

    #[test]
    fn a_record_others_may_write_is_ignored() {
        let host = Host::new();
        host.install("browser", &record("browser", &[], None));
        host.install("video", &record("video", &[], None));
        std::fs::set_permissions(
            host.dir().join("browser.toml"),
            std::fs::Permissions::from_mode(0o666),
        )
        .expect("mode");
        assert_eq!(names(&host.packs()), ["video"]);
    }

    #[test]
    fn a_directory_others_may_write_in_is_not_read() {
        let host = Host::new();
        host.install("browser", &record("browser", &[], None));
        std::fs::set_permissions(host.dir(), std::fs::Permissions::from_mode(0o777)).expect("mode");
        assert!(host.packs().installed().is_empty());
    }

    #[test]
    fn a_record_of_another_name_a_link_or_one_that_does_not_check_is_ignored() {
        let host = Host::new();
        host.install("video", &record("browser", &[], None));
        host.install("semantic", "format = 1\n");
        host.install("good", &record("good", &[], None));
        std::os::unix::fs::symlink(host.dir().join("good.toml"), host.dir().join("linked.toml"))
            .expect("link");
        // Not a record's name at all: left alone.
        std::fs::write(host.dir().join(".good.toml.part"), "x").expect("part");
        assert_eq!(names(&host.packs()), ["good"]);
    }

    #[test]
    fn no_directory_is_no_pack() {
        let host = Host::new();
        std::fs::remove_dir(host.dir()).expect("rmdir");
        assert!(host.packs().installed().is_empty());
    }

    #[test]
    fn reload_picks_up_installs_and_removals() {
        let host = Host::new();
        let packs = host.packs();
        assert!(!packs.reload());
        host.install("browser", &record("browser", &[], None));
        assert!(packs.reload());
        assert_eq!(names(&packs), ["browser"]);
        assert!(!packs.reload(), "nothing changed");
        std::fs::remove_file(host.dir().join("browser.toml")).expect("rm");
        assert!(packs.reload());
        assert!(packs.installed().is_empty());
    }

    #[tokio::test]
    async fn the_watcher_sees_records_appear_and_disappear() {
        let host = Host::new();
        // The directory is made after the watcher starts, as a first
        // install makes it.
        std::fs::remove_dir(host.dir()).expect("rmdir");
        let packs = host.packs();
        let watcher = packs.watch(Duration::from_millis(50));
        let until = |want: &'static [&'static str]| {
            let packs = packs.clone();
            async move {
                tokio::time::timeout(Duration::from_secs(20), async {
                    while names(&packs) != want {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                })
                .await
                .unwrap_or_else(|_| panic!("the packs became {want:?}"));
            }
        };
        // Time for the watcher to watch the directory above, then the
        // records' directory once it is made.
        tokio::time::sleep(Duration::from_millis(500)).await;
        std::fs::create_dir(host.dir()).expect("mkdir");
        std::fs::set_permissions(host.dir(), std::fs::Permissions::from_mode(0o755)).expect("mode");
        tokio::time::sleep(Duration::from_secs(1)).await;
        host.install("browser", &record("browser", &[], None));
        until(&["browser"]).await;
        host.install("video", &record("video", &[], None));
        until(&["browser", "video"]).await;
        std::fs::remove_file(host.dir().join("browser.toml")).expect("rm");
        until(&["video"]).await;
        watcher.abort();
    }

    async fn mounts_of(
        host: &Host,
        config: Vec<ExtraMount>,
        tmpfs: Vec<TmpfsMount>,
    ) -> AgentMounts {
        Mounts::new(config, tmpfs, host.packs())
            .for_agent()
            .await
            .as_ref()
            .clone()
    }

    /// `install` adds the record of `video` beside that of `browser`: the
    /// watcher sees it, then reads no more, as nothing changes.
    async fn seen_and_read_no_more(install: impl FnOnce(&Host)) {
        let host = Host::new();
        host.install("browser", &record("browser", &[], None));
        let packs = host.packs();
        let watcher = packs.watch(Duration::from_millis(50));
        tokio::time::sleep(Duration::from_millis(500)).await;
        // One change, read once: the reading opens the directory and the
        // records, which must not count as another change.
        install(&host);
        tokio::time::timeout(Duration::from_secs(20), async {
            while names(&packs) != ["browser", "video"] {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the install is seen");
        tokio::time::sleep(Duration::from_millis(500)).await;
        let reads = packs.reads();
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(packs.reads(), reads, "read again with nothing changed");
        watcher.abort();
    }

    #[tokio::test]
    async fn the_watcher_does_not_wake_itself() {
        seen_and_read_no_more(|host| host.install("video", &record("video", &[], None))).await;
    }

    #[tokio::test]
    async fn the_watcher_sees_a_record_renamed_into_place() {
        // Written beside it under another name, then renamed into place.
        seen_and_read_no_more(|host| {
            let part = host.dir().join(".video.tmp");
            std::fs::write(&part, record("video", &[], None)).expect("part");
            std::fs::set_permissions(&part, std::fs::Permissions::from_mode(0o644)).expect("mode");
            std::fs::rename(&part, host.dir().join("video.toml")).expect("rename");
        })
        .await;
    }

    #[test]
    fn only_changes_of_the_records_concern_them() {
        use notify::event::{AccessKind, CreateKind, EventKind, ModifyKind};
        let dir = Path::new("/etc/lanting/packs");
        let event = |kind, path: &str| notify::Event::new(kind).add_path(PathBuf::from(path));
        let create = EventKind::Create(CreateKind::Any);
        assert!(Packs::concerns(
            dir,
            &event(create, "/etc/lanting/packs/browser.toml")
        ));
        assert!(Packs::concerns(dir, &event(create, "/etc/lanting")));
        assert!(Packs::concerns(
            dir,
            &event(EventKind::Modify(ModifyKind::Any), "/etc/lanting/packs")
        ));
        assert!(!Packs::concerns(dir, &event(create, "/etc/passwd")));
        assert!(!Packs::concerns(
            dir,
            &event(
                EventKind::Access(AccessKind::Any),
                "/etc/lanting/packs/browser.toml"
            )
        ));
    }

    #[tokio::test]
    async fn pack_mounts_join_the_config_ones_once() {
        let host = Host::new();
        host.make("/opt/lanting/node");
        host.make("/opt/lanting/playwright-cli");
        host.make("/opt/lanting/ffmpeg-9.0");
        std::os::unix::fs::symlink("ffmpeg-9.0", host.root.path().join("opt/lanting/ffmpeg"))
            .expect("link");
        host.install(
            "browser",
            &record(
                "browser",
                &["/opt/lanting/node", "/opt/lanting/playwright-cli"],
                None,
            ),
        );
        host.install(
            "video",
            &record("video", &["/opt/lanting/ffmpeg", "/opt/lanting/node"], None),
        );
        let config = vec![
            ExtraMount {
                path: "/srv/shared-skills".into(),
                mode: MountMode::Ro,
            },
            ExtraMount {
                path: "/opt/lanting/playwright-cli".into(),
                mode: MountMode::Rw,
            },
        ];
        let mounts = mounts_of(&host, config, Vec::new()).await;
        let paths: Vec<_> = mounts
            .extra_mounts
            .iter()
            .map(|m| (m.path.display().to_string(), m.mode))
            .collect();
        assert_eq!(
            paths,
            [
                ("/srv/shared-skills".to_string(), MountMode::Ro),
                // config.toml's mode wins.
                ("/opt/lanting/playwright-cli".to_string(), MountMode::Rw),
                ("/opt/lanting/node".to_string(), MountMode::Ro),
                // At the link's path, which agents use.
                ("/opt/lanting/ffmpeg".to_string(), MountMode::Ro),
            ]
        );
    }

    #[tokio::test]
    async fn a_mount_that_resolves_outside_the_roots_is_refused() {
        let host = Host::new();
        host.make("/etc/secrets");
        host.make("/opt/lanting/good");
        let outside = host.at("/etc/secrets");
        std::os::unix::fs::symlink(&outside, host.root.path().join("opt/lanting/evil"))
            .expect("link");
        std::os::unix::fs::symlink("../../etc", host.root.path().join("opt/lanting/up"))
            .expect("link");
        std::fs::write(host.root.path().join("opt/lanting/file"), "x").expect("file");
        host.install(
            "bad",
            &record(
                "bad",
                &[
                    "/opt/lanting/evil",
                    "/opt/lanting/up",
                    "/opt/lanting/file",
                    "/opt/lanting/missing",
                    "/opt/lanting/good",
                ],
                None,
            ),
        );
        let mounts = mounts_of(&host, Vec::new(), Vec::new()).await;
        assert_eq!(mounts.extra_mounts.len(), 1, "{:?}", mounts.extra_mounts);
        assert!(has(&mounts.extra_mounts, Path::new("/opt/lanting/good")));
        let root = host.root.path();
        let owner = host.owner();
        for path in ["/opt/lanting/evil", "/opt/lanting/up", "/opt/lanting/file"] {
            assert!(
                pack::resolve_mount(root, path, owner).is_err(),
                "{path} is refused"
            );
        }
        assert_eq!(
            pack::resolve_mount(root, "/opt/lanting/missing", owner)
                .expect_err("missing")
                .kind(),
            std::io::ErrorKind::NotFound
        );
    }

    #[test]
    fn a_mount_root_that_is_a_link_is_followed() {
        let host = Host::new();
        // `/opt/lanting` a link to `/data/lanting`, as on a host whose
        // `/opt` is small.
        std::fs::remove_dir(host.at("/opt/lanting")).expect("rmdir");
        host.make("/data/lanting/node");
        std::os::unix::fs::symlink(host.at("/data/lanting"), host.at("/opt/lanting"))
            .expect("link");
        let root = host.root.path();
        let resolved =
            pack::resolve_mount(root, "/opt/lanting/node", host.owner()).expect("resolved");
        assert_eq!(
            resolved,
            std::fs::canonicalize(host.at("/data/lanting/node")).expect("canonical")
        );
        // Not below the root itself.
        assert!(pack::resolve_mount(root, "/opt/lanting", host.owner()).is_err());
    }

    #[test]
    fn a_relative_link_beside_its_target_is_followed() {
        // The video pack's layout: `ffmpeg` a link to the version installed.
        let host = Host::new();
        host.make("/opt/lanting/ffmpeg-9.0");
        std::os::unix::fs::symlink("ffmpeg-9.0", host.at("/opt/lanting/ffmpeg")).expect("link");
        let resolved = pack::resolve_mount(host.root.path(), "/opt/lanting/ffmpeg", host.owner())
            .expect("resolved");
        assert_eq!(resolved, host.at("/opt/lanting/ffmpeg-9.0"));
    }

    #[test]
    fn links_in_a_cycle_or_too_many_are_refused() {
        let host = Host::new();
        let root = host.root.path();
        let owner = host.owner();
        std::os::unix::fs::symlink("b", host.at("/opt/lanting/a")).expect("link");
        std::os::unix::fs::symlink("a", host.at("/opt/lanting/b")).expect("link");
        let cycle = pack::resolve_mount(root, "/opt/lanting/a", owner).expect_err("cycle");
        assert!(cycle.to_string().contains("symbolic links"), "{cycle}");

        // `chain-0` to `chain-1` and so on to `chain-41`, a directory: 40
        // links from `chain-1` are followed, 41 from `chain-0` are not.
        host.make("/opt/lanting/chain-41");
        for at in 0..41 {
            std::os::unix::fs::symlink(
                format!("chain-{}", at + 1),
                host.at(&format!("/opt/lanting/chain-{at}")),
            )
            .expect("link");
        }
        assert_eq!(
            pack::resolve_mount(root, "/opt/lanting/chain-1", owner).expect("40 links"),
            host.at("/opt/lanting/chain-41")
        );
        let many = pack::resolve_mount(root, "/opt/lanting/chain-0", owner).expect_err("41 links");
        assert!(many.to_string().contains("more than 40"), "{many}");
    }

    #[test]
    fn a_file_is_no_directory_to_go_through() {
        let host = Host::new();
        host.make("/opt/lanting/node");
        std::fs::write(host.at("/opt/lanting/file"), "x").expect("file");
        // `file/..` is `/opt/lanting` by its letters, but no path at all.
        let through =
            pack::resolve_mount(host.root.path(), "/opt/lanting/file/../node", host.owner())
                .expect_err("through a file");
        assert_eq!(
            through.kind(),
            std::io::ErrorKind::NotADirectory,
            "{through}"
        );
    }

    #[test]
    fn a_mount_below_a_directory_others_may_write_in_is_refused() {
        // `/opt` open to all: whoever may write there could swap
        // `/opt/lanting`, though the link points to a safe place.
        let host = Host::new();
        host.make("/usr/share/lanting/ffmpeg");
        std::os::unix::fs::symlink(
            host.at("/usr/share/lanting/ffmpeg"),
            host.at("/opt/lanting/ffmpeg"),
        )
        .expect("link");
        let root = host.root.path();
        assert!(pack::resolve_mount(root, "/opt/lanting/ffmpeg", host.owner()).is_ok());
        std::fs::set_permissions(host.at("/opt"), Permissions::from_mode(0o777)).expect("mode");
        let open =
            pack::resolve_mount(root, "/opt/lanting/ffmpeg", host.owner()).expect_err("open");
        assert!(
            open.to_string().contains("may be written by others"),
            "{open}"
        );
    }

    #[tokio::test]
    async fn a_mount_through_a_directory_others_may_write_in_is_refused() {
        let host = Host::new();
        let root = host.root.path();
        let owner = host.owner();
        host.make("/opt/lanting/node");
        assert!(pack::resolve_mount(root, "/opt/lanting/node", owner).is_ok());
        // Not the owner asked for.
        let other = pack::resolve_mount(root, "/opt/lanting/node", owner.wrapping_add(1))
            .expect_err("owned by another");
        assert!(other.to_string().contains("is owned by uid"), "{other}");

        // The mount itself, or a directory above it, writable by others.
        host.make("/opt/lanting/open");
        std::fs::set_permissions(host.at("/opt/lanting/open"), Permissions::from_mode(0o775))
            .expect("mode");
        let open = pack::resolve_mount(root, "/opt/lanting/open", owner).expect_err("open");
        assert!(
            open.to_string().contains("may be written by others"),
            "{open}"
        );
        host.make("/opt/lanting/shared/inner");
        std::fs::set_permissions(
            host.at("/opt/lanting/shared"),
            Permissions::from_mode(0o777),
        )
        .expect("mode");
        assert!(pack::resolve_mount(root, "/opt/lanting/shared/inner", owner).is_err());

        // A link held in a directory others may write in, or in a directory
        // of its own below one, though it points somewhere safe: whoever
        // may write there could swap what holds the link.
        host.make("/opt/lanting/safe");
        host.make("/opt/lanting/drop/inner");
        for link in ["/opt/lanting/drop/link", "/opt/lanting/drop/inner/link"] {
            std::os::unix::fs::symlink(host.at("/opt/lanting/safe"), host.at(link)).expect("link");
        }
        std::fs::set_permissions(host.at("/opt/lanting/drop"), Permissions::from_mode(0o777))
            .expect("mode");
        for link in ["/opt/lanting/drop/link", "/opt/lanting/drop/inner/link"] {
            let refused = pack::resolve_mount(root, link, owner).expect_err(link);
            assert!(
                refused.to_string().contains("may be written by others"),
                "{refused}"
            );
        }

        host.install(
            "open",
            &record("open", &["/opt/lanting/open", "/opt/lanting/node"], None),
        );
        let mounts = mounts_of(&host, Vec::new(), Vec::new()).await;
        let paths: Vec<_> = mounts.extra_mounts.iter().map(|m| m.path.clone()).collect();
        assert_eq!(paths, [PathBuf::from("/opt/lanting/node")]);
    }

    #[tokio::test]
    async fn tmpfs_sizes_set_in_config_win_and_packs_get_the_largest_otherwise() {
        let shm = |size_mb| TmpfsMount {
            path: "/dev/shm".into(),
            size_mb,
        };
        let pack = |name: &str, size_mb| {
            (
                name.to_string(),
                PackTmpfs {
                    path: "/dev/shm".into(),
                    size_mb,
                },
            )
        };
        let other = TmpfsMount {
            path: "/run/cache".into(),
            size_mb: 16,
        };
        let sizes = |merged: Vec<TmpfsMount>| -> Vec<(String, u64)> {
            merged
                .into_iter()
                .map(|m| (m.path.display().to_string(), m.size_mb))
                .collect()
        };
        // Between packs, the largest.
        let (merged, overridden) =
            merge_tmpfs(&[other], &[pack("browser", 1024), pack("video", 512)]);
        assert_eq!(
            sizes(merged),
            [
                ("/run/cache".to_string(), 16),
                ("/dev/shm".to_string(), 1024)
            ]
        );
        assert!(overridden.is_empty());
        // config.toml's size wins, and a pack that wanted more is named.
        let (merged, overridden) =
            merge_tmpfs(&[shm(64)], &[pack("browser", 1024), pack("video", 32)]);
        assert_eq!(sizes(merged), [("/dev/shm".to_string(), 64)]);
        assert_eq!(overridden.len(), 1, "{overridden:?}");
        assert_eq!(overridden[0].pack, "browser");
        assert!(
            overridden[0].reason.contains("1024 MB") && overridden[0].reason.contains("64 MB"),
            "{overridden:?}"
        );
        let (merged, overridden) = merge_tmpfs(&[shm(2048)], &[pack("browser", 1024)]);
        assert_eq!(sizes(merged), [("/dev/shm".to_string(), 2048)]);
        assert!(overridden.is_empty());
        // 0 in config.toml, the kernel's default, is config.toml's choice.
        let (merged, overridden) = merge_tmpfs(&[shm(0)], &[pack("browser", 1024)]);
        assert_eq!(sizes(merged), [("/dev/shm".to_string(), 0)]);
        assert!(overridden.is_empty());

        let host = Host::new();
        host.install("browser", &record("browser", &[], Some(1024)));
        host.install("other", &record("other", &[], Some(1536)));
        let mounts = mounts_of(&host, Vec::new(), Vec::new()).await;
        assert_eq!(sizes(mounts.tmpfs_mounts), [("/dev/shm".to_string(), 1536)]);
        let mounts = mounts_of(&host, Vec::new(), vec![shm(64)]).await;
        assert_eq!(sizes(mounts.tmpfs_mounts), [("/dev/shm".to_string(), 64)]);
    }

    #[test]
    fn a_problem_is_warned_of_once_until_it_changes() {
        let host = Host::new();
        let mounts = Mounts::new(Vec::new(), Vec::new(), host.packs());
        let problem = |reason: &str| Problem {
            pack: "video".into(),
            mount: "/opt/lanting/ffmpeg".into(),
            reason: reason.into(),
        };
        let warned = || mounts.warned.lock().expect("lock").clone();
        mounts.warn_once(vec![problem("missing")]);
        mounts.warn_once(vec![problem("missing")]);
        assert_eq!(warned().len(), 1);
        mounts.warn_once(Vec::new());
        assert!(
            warned().is_empty(),
            "mended: warned of again if it comes back"
        );
    }

    #[tokio::test]
    async fn an_agent_keeps_the_mounts_it_started_with() {
        let host = Host::new();
        host.make("/opt/lanting/node");
        host.install(
            "browser",
            &record("browser", &["/opt/lanting/node"], Some(1024)),
        );
        let mounts = Mounts::new(Vec::new(), Vec::new(), host.packs());
        let started = mounts.for_agent().await;
        std::fs::remove_file(host.dir().join("browser.toml")).expect("rm");
        assert!(mounts.packs.reload());
        assert!(has(&started.extra_mounts, Path::new("/opt/lanting/node")));
        assert_eq!(started.tmpfs_mounts.len(), 1);
        let later = mounts.for_agent().await;
        assert!(later.extra_mounts.is_empty());
        assert!(later.tmpfs_mounts.is_empty());
    }

    /// A `SKILL.md` that reads.
    pub(crate) const SKILL: &str = "---\nname: demo\ndescription: A demo skill.\n---\nUse it.\n";

    /// A manifest of the pack `name`, with the top-level keys `top` and the
    /// tables `tables`.
    pub(crate) fn manifest(name: &str, top: &str, tables: &str) -> String {
        format!(
            "name = \"{name}\"\nversion = \"0.1.0\"\nlanting = \"0.4.0\"\n{top}\
             description = {{ en = \"A pack.\" }}\n{tables}"
        )
    }

    /// The packs installed, updated and removed that the audit log holds,
    /// newest first.
    async fn host_events(db: &SqlitePool) -> Vec<lanting_db::repo::audit::AuditEntry> {
        lanting_db::repo::audit::list(
            db,
            lanting_db::repo::audit::ListFilter {
                actions: HOST_ACTIONS,
                limit: 100,
                ..Default::default()
            },
        )
        .await
        .expect("list")
    }

    /// [`audit_host_changes`] a moment after the last, so that each change
    /// is of its own millisecond.
    async fn audit_now(db: &SqlitePool, user: UserId, on_host: &Installed) -> usize {
        tokio::time::sleep(Duration::from_millis(3)).await;
        audit_host_changes(db, user, on_host).await.expect("audit")
    }

    #[tokio::test]
    async fn packs_installed_updated_and_removed_on_the_host_are_audited_once_each() {
        let db = lanting_db::connect_in_memory().await.expect("db");
        let user = lanting_db::repo::users::create(
            &db,
            lanting_db::repo::users::NewUser { display_name: "op" },
        )
        .await
        .expect("user")
        .id;
        let mut on_host = Installed::new();
        assert_eq!(audit_now(&db, user, &on_host).await, 0, "nothing installed");

        on_host.insert("tool".into(), installed(&manifest("tool", "", "")));
        assert_eq!(audit_now(&db, user, &on_host).await, 1);
        let events = host_events(&db).await;
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.action, "pack.installed");
        assert_eq!(event.user_id, user);
        assert!(event.team_id.is_none() && event.agent_id.is_none());
        assert_eq!(event.details["pack"], "tool");
        assert_eq!(event.details["version"], "0.1.0");
        assert_eq!(event.details["by"], "it-admin");
        assert_eq!(
            event.details["source"]["repository"],
            "amplimit/lanting-pack-tool"
        );
        assert_eq!(event.details["signature"]["kind"], "verified");
        assert!(event.details.get("from").is_none());
        assert_eq!(event.details["on_host"], true);

        // Read again, or by a gateway started again: said once.
        assert_eq!(audit_now(&db, user, &on_host).await, 0);

        // Updated, then installed again from another archive of it.
        let record = on_host.get_mut("tool").expect("tool");
        record.manifest.version = "0.2.0".into();
        record.sha256 = "b".repeat(64);
        assert_eq!(audit_now(&db, user, &on_host).await, 1);
        let events = host_events(&db).await;
        assert_eq!(events[0].action, "pack.updated");
        assert_eq!(events[0].details["from"], "0.1.0");
        assert_eq!(events[0].details["version"], "0.2.0");
        on_host.get_mut("tool").expect("tool").sha256 = "c".repeat(64);
        assert_eq!(audit_now(&db, user, &on_host).await, 1);
        assert_eq!(host_events(&db).await[0].details["from"], "0.2.0");
        assert_eq!(audit_now(&db, user, &on_host).await, 0);

        // Removed, once; installed again.
        on_host.clear();
        assert_eq!(audit_now(&db, user, &on_host).await, 1);
        let events = host_events(&db).await;
        assert_eq!(events[0].action, "pack.removed");
        assert_eq!(events[0].details["by"], "server");
        assert_eq!(events[0].details["version"], "0.2.0");
        assert_eq!(audit_now(&db, user, &on_host).await, 0);
        on_host.insert("tool".into(), installed(&manifest("tool", "", "")));
        assert_eq!(audit_now(&db, user, &on_host).await, 1);
        let events = host_events(&db).await;
        assert_eq!(events[0].action, "pack.installed");
        assert_eq!(events.len(), 5);
    }

    /// The settings of the pack `tool`, in its mount's `settings.conf`.
    pub(crate) const SETTINGS: &str = "[[mounts]]\npath = \"/opt/lanting/tool\"\n\n\
        [[settings]]\nname = \"level\"\nfile = \"/opt/lanting/tool/settings.conf\"\n\
        type = \"int\"\ndefault = 1\nmin = 0\nmax = 9\ndescription = { en = \"A level.\" }\n\n\
        [[settings]]\nname = \"fast\"\nfile = \"/opt/lanting/tool/settings.conf\"\n\
        type = \"bool\"\ndefault = false\ndescription = { en = \"Fast.\" }\n";

    impl Host {
        /// Write `text` to the file `path` of this host, mode `mode`.
        pub(crate) fn write(&self, path: &str, text: &str, mode: u32) {
            let path = self.at(path);
            std::fs::write(&path, text).expect("write");
            std::fs::set_permissions(&path, Permissions::from_mode(mode)).expect("mode");
        }
    }

    #[test]
    fn a_skill_is_put_in_a_folder_of_the_pack_s_name() {
        assert_eq!(
            skill_folders("demo", &["SKILL.md".into()]).unwrap(),
            ["demo"]
        );
        assert_eq!(
            skill_folders("demo", &["skills/open".into()]).unwrap(),
            ["demo"]
        );
        assert_eq!(
            skill_folders(
                "demo",
                &[
                    "SKILL.md".into(),
                    "open".into(),
                    "tools/close/SKILL.md".into()
                ]
            )
            .unwrap(),
            ["demo", "demo-open", "demo-close"]
        );
        let e = skill_folders("demo", &["a/open".into(), "b/open/SKILL.md".into()])
            .expect_err("one folder for two");
        assert!(e.contains("skills/demo-open/"), "{e}");
    }

    #[test]
    fn a_skill_that_is_a_skill_md_is_that_file_alone() {
        let host = Host::new();
        host.make("/var/lib/lanting/packs/demo");
        host.write("/var/lib/lanting/packs/demo/SKILL.md", SKILL, 0o644);
        host.write("/var/lib/lanting/packs/demo/setup.sh", "#!/bin/sh\n", 0o755);
        let record = installed(&manifest("demo", "skills = [\"SKILL.md\"]\n", ""));
        let skills = host.packs().skills_of(&record).expect("read");
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].folder, "demo");
        assert_eq!(skills[0].files.keys().collect::<Vec<_>>(), ["SKILL.md"]);
        assert_eq!(&*skills[0].files["SKILL.md"].bytes, SKILL.as_bytes());
    }

    #[test]
    fn a_skill_that_is_a_directory_is_all_of_it() {
        let host = Host::new();
        host.make("/var/lib/lanting/packs/demo/open/scripts");
        host.make("/var/lib/lanting/packs/demo/tools/close");
        host.write("/var/lib/lanting/packs/demo/open/SKILL.md", SKILL, 0o644);
        host.write(
            "/var/lib/lanting/packs/demo/open/scripts/run.sh",
            "#!/bin/sh\n",
            0o755,
        );
        host.write(
            "/var/lib/lanting/packs/demo/tools/close/SKILL.md",
            SKILL,
            0o644,
        );
        let record = installed(&manifest(
            "demo",
            "skills = [\"open\", \"tools/close/SKILL.md\"]\n",
            "",
        ));
        let skills = host.packs().skills_of(&record).expect("read");
        let folders: Vec<&str> = skills.iter().map(|s| s.folder.as_str()).collect();
        assert_eq!(folders, ["demo-open", "demo-close"]);
        let open = &skills[0].files;
        assert_eq!(
            open.keys().collect::<Vec<_>>(),
            ["SKILL.md", "scripts/run.sh"]
        );
        assert!(open["scripts/run.sh"].executable);
        assert!(!open["SKILL.md"].executable);
    }

    #[test]
    fn a_symbolic_link_in_a_skill_refuses_the_pack() {
        let host = Host::new();
        host.make("/var/lib/lanting/packs/demo/open");
        host.write("/var/lib/lanting/packs/demo/open/SKILL.md", SKILL, 0o644);
        let outside = tempfile::tempdir().expect("tempdir");
        std::fs::write(outside.path().join("secret"), "root's").expect("secret");
        std::os::unix::fs::symlink(
            outside.path().join("secret"),
            host.at("/var/lib/lanting/packs/demo/open/notes.md"),
        )
        .expect("link");
        let record = installed(&manifest("demo", "skills = [\"open\"]\n", ""));
        let e = host.packs().skills_of(&record).expect_err("a link");
        assert!(e.contains("notes.md is a symbolic link"), "{e}");

        // The skill itself, or a directory on the way to it, a link.
        std::os::unix::fs::symlink(
            host.at("/var/lib/lanting/packs/demo/open"),
            host.at("/var/lib/lanting/packs/demo/linked"),
        )
        .expect("link");
        let record = installed(&manifest("demo", "skills = [\"linked\"]\n", ""));
        let e = host.packs().skills_of(&record).expect_err("a link");
        assert!(e.contains("symbolic link"), "{e}");
        let record = installed(&manifest("demo", "skills = [\"linked/SKILL.md\"]\n", ""));
        let e = host.packs().skills_of(&record).expect_err("a link");
        assert!(e.contains("not followed"), "{e}");
    }

    #[test]
    fn a_fifo_in_a_skill_refuses_the_pack() {
        use std::os::unix::ffi::OsStrExt as _;
        let host = Host::new();
        host.make("/var/lib/lanting/packs/demo/open");
        host.write("/var/lib/lanting/packs/demo/open/SKILL.md", SKILL, 0o644);
        let fifo = host.at("/var/lib/lanting/packs/demo/open/pipe");
        let path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).expect("path");
        // SAFETY: `path` is NUL-terminated.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o644) }, 0);
        let record = installed(&manifest("demo", "skills = [\"open\"]\n", ""));
        let e = host.packs().skills_of(&record).expect_err("a fifo");
        assert!(e.contains("pipe is a device, a FIFO or a socket"), "{e}");
    }

    #[test]
    fn a_skill_others_may_write_in_or_without_a_skill_md_is_refused() {
        let host = Host::new();
        host.make("/var/lib/lanting/packs/demo/open");
        host.write("/var/lib/lanting/packs/demo/open/README.md", "x", 0o644);
        let record = installed(&manifest("demo", "skills = [\"open\"]\n", ""));
        let e = host.packs().skills_of(&record).expect_err("no SKILL.md");
        assert!(e.contains("holds no SKILL.md"), "{e}");
        host.write(
            "/var/lib/lanting/packs/demo/open/SKILL.md",
            "no front",
            0o644,
        );
        let e = host.packs().skills_of(&record).expect_err("not a skill");
        assert!(e.contains("its SKILL.md"), "{e}");
        host.write("/var/lib/lanting/packs/demo/open/SKILL.md", SKILL, 0o644);
        std::fs::set_permissions(
            host.at("/var/lib/lanting/packs/demo/open"),
            Permissions::from_mode(0o777),
        )
        .expect("mode");
        let e = host.packs().skills_of(&record).expect_err("open to all");
        assert!(e.contains("no one else may write in"), "{e}");
        std::fs::set_permissions(
            host.at("/var/lib/lanting/packs/demo/open"),
            Permissions::from_mode(0o755),
        )
        .expect("mode");
        assert!(host.packs().skills_of(&record).is_ok());
        // A file others may write, as a directory.
        host.write("/var/lib/lanting/packs/demo/open/notes.md", "x", 0o666);
        let e = host
            .packs()
            .skills_of(&record)
            .expect_err("a file open to all");
        assert!(
            e.contains("notes.md is not a file owned by uid")
                && e.contains("no one else may write"),
            "{e}"
        );
        host.write("/var/lib/lanting/packs/demo/open/notes.md", "x", 0o620);
        let e = host
            .packs()
            .skills_of(&record)
            .expect_err("a file its group may write");
        assert!(e.contains("notes.md"), "{e}");
        std::fs::remove_file(host.at("/var/lib/lanting/packs/demo/open/notes.md")).expect("rm");
        // Nor are the pack's files, when they are not there.
        let record = installed(&manifest("other", "skills = [\"SKILL.md\"]\n", ""));
        let e = host.packs().skills_of(&record).expect_err("no files");
        assert!(e.contains("install the pack again"), "{e}");
    }

    fn skill(folder: &str, files: &[(&str, &str, bool)]) -> PackSkill {
        PackSkill {
            folder: folder.into(),
            files: files
                .iter()
                .map(|(path, text, executable)| {
                    (
                        (*path).to_string(),
                        skill_install::File {
                            bytes: text.as_bytes().into(),
                            executable: *executable,
                        },
                    )
                })
                .collect(),
        }
    }

    #[test]
    fn skills_are_placed_in_their_folders_and_one_taken_is_kept() {
        let root = tempfile::tempdir().expect("tempdir");
        let ws = root.path().join("workspace");
        std::fs::create_dir_all(ws.join("skills/demo-close")).expect("taken");
        std::fs::write(ws.join("skills/demo-close/SKILL.md"), "the agent's").expect("own");
        let placed = place_skills(
            &ws,
            &[
                skill(
                    "demo-open",
                    &[
                        ("SKILL.md", SKILL, false),
                        ("scripts/run.sh", "#!/bin/sh\n", true),
                    ],
                ),
                skill("demo-close", &[("SKILL.md", SKILL, false)]),
            ],
        )
        .expect("placed");
        assert_eq!(
            placed,
            Placed {
                written: vec!["demo-open".into()],
                kept: vec!["demo-close".into()],
            }
        );
        assert_eq!(
            std::fs::read_to_string(ws.join("skills/demo-open/SKILL.md")).unwrap(),
            SKILL
        );
        let mode = std::fs::metadata(ws.join("skills/demo-open/scripts/run.sh"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o755);
        assert_eq!(
            std::fs::read_to_string(ws.join("skills/demo-close/SKILL.md")).unwrap(),
            "the agent's",
            "kept as it was"
        );
        let left: Vec<_> = std::fs::read_dir(&ws)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .filter(|name| name.to_string_lossy().starts_with(".part-"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    #[test]
    fn a_link_in_the_workspace_is_not_followed() {
        let root = tempfile::tempdir().expect("tempdir");
        let ws = root.path().join("workspace");
        let elsewhere = root.path().join("elsewhere");
        std::fs::create_dir_all(&ws).expect("ws");
        std::fs::create_dir_all(&elsewhere).expect("elsewhere");
        std::os::unix::fs::symlink(&elsewhere, ws.join("skills")).expect("link");
        let e = place_skills(&ws, &[skill("demo", &[("SKILL.md", SKILL, false)])])
            .expect_err("through a link");
        assert!(e.contains("skills/"), "{e}");
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
    }

    #[test]
    fn a_settings_file_written_keeps_its_owner_and_mode_and_one_made_is_0644() {
        let host = Host::new();
        host.make("/opt/lanting/tool");
        let pack = PackManifest::parse(&manifest("tool", "", SETTINGS)).expect("manifest");
        let packs = host.packs();
        let values: BTreeMap<String, SettingValue> =
            [("level".to_string(), SettingValue::Int(4))].into();
        packs.write_settings(&pack, &values).expect("made");
        let file = host.at("/opt/lanting/tool/settings.conf");
        let made = std::fs::metadata(&file).unwrap();
        assert_eq!(made.mode() & 0o777, 0o644);
        assert_eq!(made.uid(), host.owner());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "level=4\n");

        std::fs::set_permissions(&file, Permissions::from_mode(0o640)).expect("mode");
        let before = std::fs::metadata(&file).unwrap();
        packs.write_settings(&pack, &values).expect("written");
        let after = std::fs::metadata(&file).unwrap();
        assert_ne!(before.ino(), after.ino(), "a new file, renamed over");
        assert_eq!(after.mode() & 0o777, 0o640);
        assert_eq!((after.uid(), after.gid()), (before.uid(), before.gid()));
    }

    #[test]
    fn a_settings_file_is_name_value_lines_not_a_shell_s() {
        let one: BTreeMap<String, String> = [("level".to_string(), "3".to_string())].into();
        // CRLF kept, for the lines changed and those added.
        assert_eq!(
            rewrite_settings("# A level.\r\nlevel=1\r\nfast=true", &one),
            "# A level.\r\nlevel=3\r\nfast=true"
        );
        let both: BTreeMap<String, String> = [
            ("fast".to_string(), "false".to_string()),
            ("level".to_string(), "3".to_string()),
        ]
        .into();
        assert_eq!(
            rewrite_settings("# A level.\r\nother=x", &both),
            "# A level.\r\nother=x\r\nfast=false\r\nlevel=3\r\n"
        );
        // A name set twice: every line that sets it.
        assert_eq!(
            rewrite_settings("level=1\nfast=true\nlevel = 2\n", &one),
            "level=3\nfast=true\nlevel=3\n"
        );
        // A byte order mark is no part of the first name, and is kept.
        assert_eq!(
            rewrite_settings("\u{feff}level=1\n", &one),
            "\u{feff}level=3\n"
        );
        assert_eq!(rewrite_settings("\u{feff}", &one), "\u{feff}level=3\n");
        // A shell's `export` sets no name: kept, and the name added.
        assert_eq!(
            rewrite_settings("export level=1\n", &one),
            "export level=1\nlevel=3\n"
        );
        assert_eq!(setting_line("export level=1"), None);
        assert_eq!(setting_line(" level = 1 "), Some(("level", "1")));
        assert_eq!(setting_line("level=a b = c"), Some(("level", "a b = c")));
        assert_eq!(setting_line("=1"), None);
        assert_eq!(setting_line("# level=1"), None);
    }

    #[test]
    fn settings_are_read_past_a_bom_and_not_from_export_lines() {
        let host = Host::new();
        host.make("/opt/lanting/tool");
        let pack = PackManifest::parse(&manifest("tool", "", SETTINGS)).expect("manifest");
        let packs = host.packs();
        host.write(
            "/opt/lanting/tool/settings.conf",
            "\u{feff}level=4\r\nexport fast=true\r\n",
            0o644,
        );
        let (states, problems) = packs.settings_of(&pack);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(states[0].value, SettingValue::Int(4));
        assert!(states[0].set);
        assert_eq!(states[1].value, SettingValue::Bool(false));
        assert!(!states[1].set, "an export line sets nothing");
    }

    #[test]
    fn a_pack_s_skills_are_read_with_its_record_as_it_is_under_the_lock() {
        let host = Host::new();
        host.make("/var/lib/lanting/packs/demo");
        host.write("/var/lib/lanting/packs/demo/SKILL.md", SKILL, 0o644);
        let of_version = |version: &str| {
            manifest("demo", "skills = [\"SKILL.md\"]\n", "").replace("0.1.0", version)
        };
        host.install(
            "demo",
            &installed(&of_version("0.1.0")).text().expect("record"),
        );
        let packs = host.packs();
        // Updated since the records were read: the record is read again.
        host.install(
            "demo",
            &installed(&of_version("0.2.0")).text().expect("record"),
        );
        let (record, skills) = packs.read_skills("demo").expect("read").expect("installed");
        assert_eq!(record.manifest.version, "0.2.0");
        assert_eq!(skills[0].folder, "demo");
        assert!(packs.read_skills("other").expect("read").is_none());

        // While a lanting pack holds the lock, nothing is read.
        let lock =
            std::fs::File::open(host.at(&format!("{}/{}", pack::FILES_DIR, pack::LOCK_FILE)))
                .expect("the lock file, made by reading");
        lock.lock().expect("locked");
        let e = packs.read_skills("demo").expect_err("locked");
        assert!(e.contains("lanting pack is changing"), "{e}");
        lock.unlock().expect("unlocked");
        assert!(packs.read_skills("demo").expect("read").is_some());
    }

    #[test]
    fn settings_are_set_under_the_lock_by_the_record_as_it_is_then() {
        let host = Host::new();
        host.make("/opt/lanting/tool");
        host.make(pack::FILES_DIR);
        let of_version = |version: &str| {
            installed(&manifest("tool", "", SETTINGS).replace("0.1.0", version))
                .text()
                .expect("record")
        };
        host.install("tool", &of_version("0.1.0"));
        let packs = host.packs();
        let seen = packs.record("tool").expect("installed");
        let file = host.at("/opt/lanting/tool/settings.conf");
        let level = |n: i64| -> BTreeMap<String, SettingValue> {
            [("level".to_string(), SettingValue::Int(n))].into()
        };
        let record = packs.set_settings("tool", &seen, &level(4)).expect("set");
        assert_eq!(record.manifest.version, "0.1.0");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "level=4\n");

        // While a lanting pack update holds the lock, between reading the
        // settings files and writing them back: nothing is written, so the
        // update writes back what the operator set before it.
        let lock =
            std::fs::File::open(host.at(&format!("{}/{}", pack::FILES_DIR, pack::LOCK_FILE)))
                .expect("the lock file");
        lock.lock().expect("locked");
        let e = packs
            .set_settings("tool", &seen, &level(6))
            .expect_err("locked");
        assert!(
            matches!(&e, SettingsRefused::NotWritten(why) if why.contains("lanting pack is changing")),
            "{e:?}"
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "level=4\n");

        // The update done meanwhile: the record is read again under the
        // lock, and the values, given for the record seen before, are
        // refused; then checked by the manifest installed.
        host.install("tool", &of_version("0.2.0"));
        lock.unlock().expect("unlocked");
        assert_eq!(
            packs
                .set_settings("tool", &seen, &level(6))
                .expect_err("updated"),
            SettingsRefused::Updated("0.2.0".into())
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "level=4\n");
        let seen = packs.record("tool").expect("installed");
        assert!(matches!(
            packs.set_settings("tool", &seen, &level(12)),
            Err(SettingsRefused::Invalid(_))
        ));
        packs.set_settings("tool", &seen, &level(6)).expect("set");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "level=6\n");

        std::fs::remove_file(host.dir().join("tool.toml")).expect("rm");
        assert_eq!(
            packs
                .set_settings("tool", &seen, &level(7))
                .expect_err("removed"),
            SettingsRefused::Gone
        );
    }

    #[test]
    fn rewriting_settings_keeps_every_other_line() {
        let values: BTreeMap<String, String> = [
            ("max_browsers".to_string(), "3".to_string()),
            ("idle_minutes".to_string(), "7".to_string()),
        ]
        .into();
        assert_eq!(
            rewrite_settings(
                "# Browsers at once\nmax_browsers = 2\r\n\nother=x\n# idle_minutes=5\n",
                &values
            ),
            "# Browsers at once\nmax_browsers=3\r\n\nother=x\n# idle_minutes=5\nidle_minutes=7\n"
        );
        assert_eq!(
            rewrite_settings("other=x", &values),
            "other=x\nidle_minutes=7\nmax_browsers=3\n"
        );
        assert_eq!(
            rewrite_settings("", &values),
            "idle_minutes=7\nmax_browsers=3\n"
        );
    }

    #[test]
    fn only_settings_the_manifest_declares_are_taken_with_values_they_may_hold() {
        let pack = PackManifest::parse(&manifest("tool", "", SETTINGS)).expect("manifest");
        let set = |values: &[(&str, SettingValue)]| {
            let values: BTreeMap<String, SettingValue> = values
                .iter()
                .map(|(name, value)| ((*name).to_string(), value.clone()))
                .collect();
            check_settings(&pack, &values)
        };
        let e = set(&[("speed", SettingValue::Int(1))]).expect_err("undeclared");
        assert!(
            e.contains("no setting \"speed\"") && e.contains("level, fast"),
            "{e}"
        );
        let e = set(&[("level", SettingValue::Int(10))]).expect_err("above max");
        assert!(e.contains("from 0 to 9"), "{e}");
        let e = set(&[("level", SettingValue::Text("3".into()))]).expect_err("text");
        assert!(e.contains("whole number"), "{e}");
        let e = set(&[("fast", SettingValue::Int(1))]).expect_err("an int");
        assert!(e.contains("true or false"), "{e}");
        let by_file = set(&[
            ("level", SettingValue::Int(4)),
            ("fast", SettingValue::Bool(true)),
        ])
        .expect("taken");
        assert_eq!(
            by_file["/opt/lanting/tool/settings.conf"],
            BTreeMap::from([
                ("fast".to_string(), "true".to_string()),
                ("level".to_string(), "4".to_string()),
            ])
        );
        let none = PackManifest::parse(&manifest("bare", "", "")).expect("manifest");
        let values: BTreeMap<String, SettingValue> =
            [("level".to_string(), SettingValue::Int(1))].into();
        let e = check_settings(&none, &values).expect_err("no settings");
        assert!(e.contains("has no settings"), "{e}");
    }

    #[test]
    fn settings_are_read_and_written_in_place_without_following_links() {
        let host = Host::new();
        host.make("/opt/lanting/tool");
        let pack = PackManifest::parse(&manifest("tool", "", SETTINGS)).expect("manifest");
        let packs = host.packs();

        // No file: the defaults.
        let (states, problems) = packs.settings_of(&pack);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(states[0].value, SettingValue::Int(1));
        assert!(!states[0].set);

        host.write(
            "/opt/lanting/tool/settings.conf",
            "# How hard it tries.\nlevel=12\nfast=maybe\n",
            0o600,
        );
        let (states, _) = packs.settings_of(&pack);
        assert_eq!(states[0].value, SettingValue::Int(1), "12 is above max");
        assert!(!states[0].set);
        assert_eq!(states[1].value, SettingValue::Bool(false));

        let values: BTreeMap<String, SettingValue> =
            [("level".to_string(), SettingValue::Int(5))].into();
        packs.write_settings(&pack, &values).expect("written");
        let file = host.at("/opt/lanting/tool/settings.conf");
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "# How hard it tries.\nlevel=5\nfast=maybe\n"
        );
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600,
            "the file's mode is kept"
        );
        let (states, _) = packs.settings_of(&pack);
        assert_eq!(states[0].value, SettingValue::Int(5));
        assert!(states[0].set);
        let left = std::fs::read_dir(host.at("/opt/lanting/tool"))
            .unwrap()
            .count();
        assert_eq!(left, 1, "no file written aside is left");

        // The mount a link to elsewhere: neither read nor written there.
        let elsewhere = tempfile::tempdir().expect("tempdir");
        std::fs::write(elsewhere.path().join("settings.conf"), "level=2\n").expect("write");
        std::fs::rename(host.at("/opt/lanting/tool"), host.at("/opt/lanting/old")).expect("mv");
        std::os::unix::fs::symlink(elsewhere.path(), host.at("/opt/lanting/tool")).expect("link");
        let e = packs
            .write_settings(&pack, &values)
            .expect_err("through a link");
        assert!(e.contains("not followed"), "{e}");
        assert_eq!(
            std::fs::read_to_string(elsewhere.path().join("settings.conf")).unwrap(),
            "level=2\n"
        );
        let (states, problems) = packs.settings_of(&pack);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(!states[0].set);

        // Nor the file itself a link.
        std::fs::remove_file(host.at("/opt/lanting/tool")).expect("rm");
        host.make("/opt/lanting/tool");
        std::os::unix::fs::symlink(
            elsewhere.path().join("settings.conf"),
            host.at("/opt/lanting/tool/settings.conf"),
        )
        .expect("link");
        let e = packs
            .write_settings(&pack, &values)
            .expect_err("the file a link");
        assert!(e.contains("settings.conf"), "{e}");
        assert_eq!(
            std::fs::read_to_string(elsewhere.path().join("settings.conf")).unwrap(),
            "level=2\n",
            "the link's target is never written"
        );
    }
}
