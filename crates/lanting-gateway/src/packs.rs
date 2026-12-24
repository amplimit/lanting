//! Installed capability packs (issue #520): the records `lanting pack
//! install` keeps in `/etc/lanting/packs`, read again whenever they change,
//! and the mounts agents get from them. An installed pack's mounts and
//! tmpfs are every agent's, as `[[extra_mounts]]` and `[[tmpfs_mounts]]`
//! are, from the next start of each agent on: no gateway restart. An agent
//! running keeps the mounts it started with.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arc_swap::ArcSwap;
use lanting_core::pack::{self, InstalledPack, PackSource, PackTmpfs, Signature};
use lanting_spawner::{ExtraMount, MountMode, TmpfsMount};
use tracing::{debug, info, warn};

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

/// The installed packs: the records that read, by name.
#[derive(Debug, Clone)]
pub struct Packs {
    dir: Arc<PathBuf>,
    /// The uid records and their directory are owned by: root's on a host.
    owner: u32,
    /// The host's `/`, where mounts are resolved: a directory in tests.
    root: Arc<PathBuf>,
    installed: Arc<ArcSwap<BTreeMap<String, InstalledPack>>>,
    /// Why each record that did not read did not, as last warned of, so a
    /// read that changes nothing warns of nothing again.
    refused: Arc<Mutex<BTreeMap<PathBuf, String>>>,
    reads: Arc<std::sync::atomic::AtomicUsize>,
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
        }
        changed
    }

    fn read(&self) -> BTreeMap<String, InstalledPack> {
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

    /// The mounts of the installed packs that resolve where they may, at
    /// the paths their manifests give, their tmpfs mounts, and why each
    /// mount left out is. Reads the host: not to be run on the runtime.
    fn mounts(&self) -> PackMounts {
        let installed = self.installed.load();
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
/// same, whatever is installed or removed meanwhile.
#[derive(Debug, Clone, Default)]
pub struct AgentMounts {
    pub extra_mounts: Vec<ExtraMount>,
    pub tmpfs_mounts: Vec<TmpfsMount>,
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
                })
            }
        }
    }

    fn resolve(&self) -> Arc<AgentMounts> {
        let PackMounts {
            mounts,
            tmpfs,
            mut problems,
        } = self.packs.mounts();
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
        InstalledPack {
            format: RECORD_FORMAT,
            sha256: "a".repeat(64),
            installed_at: DateTime::parse_from_rfc3339("2026-12-24T09:30:00Z")
                .expect("time")
                .with_timezone(&Utc),
            installed_by: "it-admin".into(),
            source: PackSource::Release {
                repository: format!("amplimit/lanting-pack-{name}"),
                tag: "v0.1.0".into(),
            },
            signature: Signature::Verified {
                key_id: "0123456789abcdef".into(),
            },
            owned_mounts: Vec::new(),
            manifest: PackManifest::parse(&manifest).expect("manifest"),
        }
        .text()
        .expect("record")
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
}
