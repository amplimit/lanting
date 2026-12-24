//! Installed capability packs (issue #520): the records `lanting pack
//! install` keeps in `/etc/lanting/packs`, read again whenever they change,
//! and the mounts agents get from them. An installed pack's mounts and
//! tmpfs are every agent's, as `[[extra_mounts]]` and `[[tmpfs_mounts]]`
//! are, from the next start of each agent on: no gateway restart. An agent
//! running keeps the mounts it started with.

use std::collections::BTreeMap;
use std::path::PathBuf;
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
    /// the paths their manifests give, and their tmpfs mounts.
    fn mounts(&self) -> (Vec<ExtraMount>, Vec<PackTmpfs>) {
        let installed = self.installed.load();
        let mut mounts: Vec<ExtraMount> = Vec::new();
        let mut tmpfs = Vec::new();
        for record in installed.values() {
            let name = &record.manifest.name;
            for mount in &record.manifest.mounts {
                // Bound at the path the manifest gives, which agents use
                // (a link there, such as the video pack's, is followed
                // again by the spawner): its links are in directories
                // only root writes, as the record is.
                match pack::resolve_mount(&self.root, &mount.path) {
                    Ok(_) => {
                        let path = PathBuf::from(&mount.path);
                        if !mounts.iter().any(|m| m.path == path) {
                            mounts.push(ExtraMount {
                                path,
                                mode: MountMode::Ro,
                            });
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => warn!(
                        pack = %name,
                        mount = %mount.path,
                        "a pack's mount does not exist: the agent starts without it"
                    ),
                    Err(e) => warn!(
                        pack = %name,
                        mount = %mount.path,
                        error = %e,
                        "a pack's mount is refused: the agent starts without it"
                    ),
                }
            }
            tmpfs.extend(record.manifest.tmpfs.iter().cloned());
        }
        (mounts, tmpfs)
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
        use notify::{RecursiveMode, Watcher as _};

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        // Closed when there is no watcher: then only the rescans read.
        let mut open = true;
        let mut watcher =
            match notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                if event.is_ok() {
                    let _ = tx.send(());
                }
            }) {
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
}

impl Mounts {
    pub fn new(extra_mounts: Vec<ExtraMount>, tmpfs_mounts: Vec<TmpfsMount>, packs: Packs) -> Self {
        Self {
            extra_mounts: Arc::new(extra_mounts),
            tmpfs_mounts: Arc::new(tmpfs_mounts),
            packs,
        }
    }

    /// The mounts of an agent starting now. Those of `config.toml` win
    /// where a pack names the same path; tmpfs mounts are merged by path.
    pub fn for_agent(&self) -> Arc<AgentMounts> {
        let (pack_mounts, pack_tmpfs) = self.packs.mounts();
        let mut extra_mounts = self.extra_mounts.as_ref().clone();
        for mount in pack_mounts {
            if !extra_mounts.iter().any(|m| m.path == mount.path) {
                extra_mounts.push(mount);
            }
        }
        Arc::new(AgentMounts {
            extra_mounts,
            tmpfs_mounts: merge_tmpfs(&self.tmpfs_mounts, &pack_tmpfs),
        })
    }
}

/// One tmpfs mount for each path, of the largest size asked for, in the
/// order the paths are first named: `config.toml`'s, then the packs'. A
/// size of 0, the kernel's default (half the memory), is the largest.
fn merge_tmpfs(config: &[TmpfsMount], packs: &[PackTmpfs]) -> Vec<TmpfsMount> {
    let from_packs = packs.iter().map(|t| TmpfsMount {
        path: PathBuf::from(&t.path),
        size_mb: t.size_mb,
    });
    let mut merged: Vec<TmpfsMount> = Vec::new();
    for mount in config.iter().cloned().chain(from_packs) {
        match merged.iter_mut().find(|m| m.path == mount.path) {
            Some(kept) => {
                kept.size_mb = if kept.size_mb == 0 || mount.size_mb == 0 {
                    0
                } else {
                    kept.size_mb.max(mount.size_mb)
                };
            }
            None => merged.push(mount),
        }
    }
    merged
}

#[cfg(test)]
pub(crate) mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    use std::path::Path;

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
    /// records' directory, both owned by whoever runs the tests.
    pub(crate) struct Host {
        pub(crate) root: tempfile::TempDir,
    }

    impl Host {
        pub(crate) fn new() -> Self {
            let root = tempfile::tempdir().expect("tempdir");
            for dir in ["opt/lanting", "etc/lanting/packs"] {
                std::fs::create_dir_all(root.path().join(dir)).expect("dir");
            }
            std::fs::set_permissions(
                root.path().join("etc/lanting/packs"),
                std::fs::Permissions::from_mode(0o755),
            )
            .expect("mode");
            Self { root }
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

        pub(crate) fn make(&self, path: &str) {
            std::fs::create_dir_all(self.root.path().join(path.trim_start_matches('/')))
                .expect("mount dir");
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

    fn mounts_of(host: &Host, config: Vec<ExtraMount>, tmpfs: Vec<TmpfsMount>) -> AgentMounts {
        Mounts::new(config, tmpfs, host.packs())
            .for_agent()
            .as_ref()
            .clone()
    }

    #[test]
    fn pack_mounts_join_the_config_ones_once() {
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
        let mounts = mounts_of(&host, config, Vec::new());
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

    #[test]
    fn a_mount_that_resolves_outside_the_roots_is_refused() {
        let host = Host::new();
        host.make("/etc/secrets");
        host.make("/opt/lanting/good");
        let outside = host.root.path().join("etc/secrets");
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
        let mounts = mounts_of(&host, Vec::new(), Vec::new());
        assert_eq!(mounts.extra_mounts.len(), 1, "{:?}", mounts.extra_mounts);
        assert!(has(&mounts.extra_mounts, Path::new("/opt/lanting/good")));
        let root = host.root.path();
        for path in ["/opt/lanting/evil", "/opt/lanting/up", "/opt/lanting/file"] {
            assert!(
                pack::resolve_mount(root, path).is_err(),
                "{path} is refused"
            );
        }
        assert_eq!(
            pack::resolve_mount(root, "/opt/lanting/missing")
                .expect_err("missing")
                .kind(),
            std::io::ErrorKind::NotFound
        );
    }

    #[test]
    fn tmpfs_mounts_merge_by_path_to_the_largest() {
        let shm = |size_mb| TmpfsMount {
            path: "/dev/shm".into(),
            size_mb,
        };
        let pack = |size_mb| PackTmpfs {
            path: "/dev/shm".into(),
            size_mb,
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
        assert_eq!(
            sizes(merge_tmpfs(
                &[shm(64), other.clone()],
                &[pack(1024), pack(512)]
            )),
            [
                ("/dev/shm".to_string(), 1024),
                ("/run/cache".to_string(), 16)
            ]
        );
        assert_eq!(
            sizes(merge_tmpfs(&[shm(2048)], &[pack(1024)])),
            [("/dev/shm".to_string(), 2048)]
        );
        assert_eq!(
            sizes(merge_tmpfs(&[shm(0)], &[pack(1024)])),
            [("/dev/shm".to_string(), 0)],
            "the kernel's default is the largest"
        );
        assert_eq!(
            sizes(merge_tmpfs(&[], &[pack(256), pack(1024)])),
            [("/dev/shm".to_string(), 1024)]
        );

        let host = Host::new();
        host.install("browser", &record("browser", &[], Some(1024)));
        host.install("other", &record("other", &[], Some(1536)));
        let mounts = mounts_of(&host, Vec::new(), vec![shm(64)]);
        assert_eq!(sizes(mounts.tmpfs_mounts), [("/dev/shm".to_string(), 1536)]);
    }

    #[test]
    fn an_agent_keeps_the_mounts_it_started_with() {
        let host = Host::new();
        host.make("/opt/lanting/node");
        host.install(
            "browser",
            &record("browser", &["/opt/lanting/node"], Some(1024)),
        );
        let mounts = Mounts::new(Vec::new(), Vec::new(), host.packs());
        let started = mounts.for_agent();
        std::fs::remove_file(host.dir().join("browser.toml")).expect("rm");
        assert!(mounts.packs.reload());
        assert!(has(&started.extra_mounts, Path::new("/opt/lanting/node")));
        assert_eq!(started.tmpfs_mounts.len(), 1);
        let later = mounts.for_agent();
        assert!(later.extra_mounts.is_empty());
        assert!(later.tmpfs_mounts.is_empty());
    }
}
