//! The state of a run started from the dashboard (issue #501): `lanting
//! update --from-dashboard` and `lanting backup --from-dashboard` write it as
//! they go to the file the gateway reads ([`lanting_core::upgrade`]). Only
//! [`begin`] starts one; without it, what is said here is only printed, as
//! it was before.
//!
//! The file is root's, in a directory only root reads (`<data>/update`,
//! 0700), and is written whole each time, to a new file renamed over it, so
//! a reader never finds half of one. The directory is opened once, without
//! following a link, and everything after is done through that open
//! directory, so what is checked of it is where the state goes. Each step is
//! written as it starts and ends, as are the lines that say where a run is;
//! other lines and heartbeats at most once a second.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::os::unix::fs::{
    DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _,
};
use std::os::unix::io::AsRawFd as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow, bail};
use lanting_core::upgrade::{Op, Outcome, State, StepId, StepStatus};

/// How often at most the state is written for a line said or a heartbeat.
const EVERY: Duration = Duration::from_secs(1);

/// What `--from-dashboard` and `--started-by` name: the dashboard's run, and
/// who started it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Started {
    pub run_id: uuid::Uuid,
    pub started_by: Option<uuid::Uuid>,
}

/// A run's state and the file it is kept in.
#[derive(Debug)]
pub struct Progress {
    /// The directory the state is in, open.
    dir: File,
    /// The state's name in it.
    name: OsString,
    /// Where it is, to say so.
    path: PathBuf,
    state: State,
    written: Instant,
    /// Changed since it was written.
    dirty: bool,
    /// The new release did not start, and the one before runs again.
    rolled_back: bool,
    /// A write failed, which was said once.
    warned: bool,
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

impl Progress {
    /// Start run `started` doing `op`, kept at `path`: its directory made
    /// (0700) if it is not there, and the state written once, or an error.
    pub fn begin(path: &Path, started: &Started, op: Op) -> anyhow::Result<Self> {
        let state = State::new(
            &started.run_id.to_string(),
            op,
            started.started_by.map(|u| u.to_string()).as_deref(),
            &now(),
            std::process::id(),
        );
        let name = path
            .file_name()
            .context("the state's path names no file")?
            .to_os_string();
        let dir = open_dir(path)?;
        write(&dir, &name, &state).with_context(|| format!("writing {}", path.display()))?;
        Ok(Self {
            dir,
            name,
            path: path.to_path_buf(),
            state,
            written: Instant::now(),
            dirty: false,
            rolled_back: false,
            warned: false,
        })
    }

    /// Change the state with `change`, given the time now; written at once
    /// with `force`, else when it was last written a while ago.
    fn change(&mut self, force: bool, change: impl FnOnce(&mut State, &str)) {
        let now = now();
        change(&mut self.state, &now);
        self.state.updated_at = now;
        self.dirty = true;
        if force || self.written.elapsed() >= EVERY {
            self.flush();
        }
    }

    fn flush(&mut self) {
        match write(&self.dir, &self.name, &self.state) {
            Ok(()) => {
                self.dirty = false;
                self.written = Instant::now();
            }
            Err(e) if !self.warned => {
                self.warned = true;
                eprintln!(
                    "warning: the state of this run is not written to {}: {e:#}",
                    self.path.display()
                );
            }
            Err(_) => {}
        }
    }

    /// End the run as `result` says, and as [`rolled_back`] noted.
    fn finish(&mut self, result: &anyhow::Result<()>) {
        let outcome = match result {
            Ok(()) => Outcome::Succeeded,
            Err(_) if self.rolled_back => Outcome::RolledBack,
            Err(_) => Outcome::Failed,
        };
        let error = result.as_ref().err().map(|e| format!("{e:#}"));
        self.change(true, |state, now| state.finish(outcome, now, error));
    }
}

/// The run of this process, if it has one.
static RUN: Mutex<Option<Progress>> = Mutex::new(None);

fn run() -> MutexGuard<'static, Option<Progress>> {
    RUN.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Make this process's run the one [`Progress::begin`] starts.
pub fn begin(path: &Path, started: &Started, op: Op) -> anyhow::Result<()> {
    let progress = Progress::begin(path, started, op)?;
    *run() = Some(progress);
    Ok(())
}

fn with(force: bool, change: impl FnOnce(&mut State, &str)) {
    if let Some(progress) = run().as_mut() {
        progress.change(force, change);
    }
}

/// Start step `id`; the one before, if it runs still, is done.
pub fn step(id: StepId) {
    with(true, |state, now| state.start_step(id, now));
}

/// The step that runs is done, with what came of it.
pub fn step_done(detail: impl Into<String>) {
    let detail = detail.into();
    with(true, |state, now| {
        state.end_step(StepStatus::Done, now, Some(detail));
    });
}

/// Step `id` is not taken, and why.
pub fn skip(id: StepId, why: &str) {
    with(true, |state, now| state.skip_step(id, now, why));
}

/// Change the state with `change`, written at once.
pub fn update(change: impl FnOnce(&mut State)) {
    with(true, |state, _| change(state));
}

/// Print `line`, and keep it in the run's log.
pub fn say(line: impl AsRef<str>) {
    println!("{}", line.as_ref());
    log(line.as_ref());
}

/// Print `line`, a mark of where the run is, and keep it in the run's log,
/// written at once.
pub fn say_now(line: impl AsRef<str>) {
    println!("{}", line.as_ref());
    with(true, |state, _| {
        for line in line.as_ref().lines() {
            state.push_log(line);
        }
    });
}

/// Print `line` to stderr, and keep it in the run's log.
pub fn warn(line: impl AsRef<str>) {
    eprintln!("{}", line.as_ref());
    log(line.as_ref());
}

fn log(text: &str) {
    with(false, |state, _| {
        for line in text.lines() {
            state.push_log(line);
        }
    });
}

/// Say the run is alive: written at most once a second.
pub fn beat() {
    with(false, |_, _| {});
}

/// The new release did not start, and the one before runs again: a run
/// that ends with an error now ends rolled back.
pub fn rolled_back() {
    if let Some(progress) = run().as_mut() {
        progress.rolled_back = true;
    }
}

/// End the run as `result` says, if there is one.
pub fn finish(result: &anyhow::Result<()>) {
    if let Some(progress) = run().as_mut() {
        progress.finish(result);
    }
}

/// Why a data directory with `mode`, owned by `uid`, is not one a run as
/// root keeps its state in: one another user can write to could have its
/// `update` put in place of the one checked.
fn data_dir_fits(mode: u32, uid: u32) -> Result<(), String> {
    if uid != 0 {
        return Err(format!("is owned by uid {uid}, not root"));
    }
    if mode & 0o022 != 0 {
        return Err(format!(
            "can be written by users other than root (mode {:o})",
            mode & 0o777
        ));
    }
    Ok(())
}

/// The directory of `path`, made 0700 if it is not there, opened without
/// following a link: root's when this runs as root (as is the directory
/// it is in, and only root writes there), made 0700 through the open
/// directory, and holding no state but a regular file.
fn open_dir(path: &Path) -> anyhow::Result<File> {
    let dir = path
        .parent()
        .context("the state's path names no directory")?;
    let data = dir
        .parent()
        .context("the state's directory is in no directory")?;
    let update = dir
        .file_name()
        .context("the state's directory has no name")?;
    // The data directory is opened once, and what is checked of it is the
    // one its `update` is made and opened in.
    let data_open = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(data)
        .with_context(|| format!("opening {}", data.display()))?;
    // SAFETY: geteuid has no preconditions and cannot fail.
    let root = unsafe { libc::geteuid() } == 0;
    if root {
        let meta = data_open.metadata()?;
        data_dir_fits(meta.mode(), meta.uid())
            .map_err(|why| anyhow!("{} {why}", data.display()))?;
    }
    let at = within(&data_open, update);
    match fs::DirBuilder::new().mode(0o700).create(&at) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => {
            return Err(e).with_context(|| format!("making {}", dir.display()));
        }
        _ => {}
    }
    let open = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(&at);
    let open = match open {
        Err(e) if matches!(e.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) => {
            bail!("{} is not a directory", dir.display())
        }
        other => other.with_context(|| format!("opening {}", dir.display()))?,
    };
    let meta = open.metadata()?;
    if root && meta.uid() != 0 {
        bail!("{} is owned by uid {}, not root", dir.display(), meta.uid());
    }
    open.set_permissions(fs::Permissions::from_mode(0o700))
        .with_context(|| format!("setting the mode of {}", dir.display()))?;
    let name = path.file_name().context("the state's path names no file")?;
    if let Ok(meta) = fs::symlink_metadata(within(&open, name))
        && !meta.is_file()
    {
        bail!("{} is not a regular file", path.display());
    }
    Ok(open)
}

/// `name` in open directory `dir`, reached through it.
fn within(dir: &File, name: &OsStr) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd())).join(name)
}

/// Write `state` as `name` in open directory `dir` whole: a new file beside
/// it (0600, made only if it is not there), synced, renamed over it, and the
/// rename synced.
fn write(dir: &File, name: &OsStr, state: &State) -> io::Result<()> {
    let mut fresh_name = OsString::from(".");
    fresh_name.push(name);
    fresh_name.push(format!(".{}.tmp", std::process::id()));
    let fresh = within(dir, &fresh_name);
    let _ = fs::remove_file(&fresh);
    let written = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&fresh)?;
        file.write_all(&serde_json::to_vec_pretty(state)?)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&fresh, within(dir, name))?;
        dir.sync_all()
    })();
    if written.is_err() {
        let _ = fs::remove_file(&fresh);
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;

    fn started() -> Started {
        Started {
            run_id: uuid::Uuid::from_u128(1),
            started_by: Some(uuid::Uuid::from_u128(2)),
        }
    }

    fn read(path: &Path) -> State {
        lanting_core::upgrade::read_state(&fs::read_to_string(path).unwrap()).expect("a state")
    }

    #[test]
    fn a_run_is_written_as_it_goes() {
        let data = tempfile::tempdir().unwrap();
        let path = lanting_core::upgrade::state_path(data.path());
        let mut progress = Progress::begin(&path, &started(), Op::Update).expect("begin");
        let dir = path.parent().unwrap();
        assert_eq!(fs::metadata(dir).unwrap().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        let state = read(&path);
        assert_eq!(state.run_id, uuid::Uuid::from_u128(1).to_string());
        assert_eq!(state.started_by, Some(uuid::Uuid::from_u128(2).to_string()));
        assert_eq!(state.outcome, Outcome::Running);
        assert_eq!(state.step, StepId::Preflight);
        assert_eq!(state.pid, std::process::id());

        // A step is written at once; a line said waits for the next write.
        progress.change(true, |s, now| s.start_step(StepId::Download, now));
        assert_eq!(read(&path).step, StepId::Download);
        progress.change(false, |s, _| s.push_log("downloading"));
        assert!(progress.dirty, "within a second of the last write");
        assert!(read(&path).log.is_empty());
        progress.written = Instant::now().checked_sub(EVERY).unwrap();
        progress.change(false, |s, _| s.push_log("downloaded"));
        assert!(!progress.dirty);
        assert_eq!(read(&path).log, ["downloading", "downloaded"]);

        progress.rolled_back = true;
        progress.finish(&Err(anyhow::anyhow!("v0.4.2 did not start")));
        let state = read(&path);
        assert_eq!(state.outcome, Outcome::RolledBack);
        assert_eq!(state.error.as_deref(), Some("v0.4.2 did not start"));
        assert_eq!(state.steps.last().unwrap().status, StepStatus::Failed);
        let left: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(left, ["state.json"], "no temporary file is left");

        // A new run takes the place of the last.
        let mut next = Progress::begin(&path, &started(), Op::Backup).expect("again");
        next.finish(&Ok(()));
        let state = read(&path);
        assert_eq!((state.op, state.outcome), (Op::Backup, Outcome::Succeeded));
        assert_eq!(state.step, StepId::Done);
    }

    #[test]
    fn a_state_is_kept_only_where_it_should_be() {
        let data = tempfile::tempdir().unwrap();
        let path = lanting_core::upgrade::state_path(data.path());
        // A directory left 0755 is made 0700.
        fs::create_dir(path.parent().unwrap()).unwrap();
        fs::set_permissions(path.parent().unwrap(), fs::Permissions::from_mode(0o755)).unwrap();
        Progress::begin(&path, &started(), Op::Update).expect("begin");
        assert_eq!(
            fs::metadata(path.parent().unwrap()).unwrap().mode() & 0o777,
            0o700
        );
        // A link in the place of the directory, or of the state, is refused.
        let elsewhere = tempfile::tempdir().unwrap();
        let linked = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(
            elsewhere.path(),
            linked.path().join(lanting_core::upgrade::STATE_DIR),
        )
        .unwrap();
        let path = lanting_core::upgrade::state_path(linked.path());
        assert!(Progress::begin(&path, &started(), Op::Update).is_err());
        assert!(fs::read_dir(elsewhere.path()).unwrap().next().is_none());
        let other = tempfile::tempdir().unwrap();
        let path = lanting_core::upgrade::state_path(other.path());
        fs::create_dir(path.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(elsewhere.path().join("x"), &path).unwrap();
        assert!(Progress::begin(&path, &started(), Op::Update).is_err());
        // With no data directory there is nothing to make it in.
        let gone = data.path().join("gone");
        let path = lanting_core::upgrade::state_path(&gone);
        assert!(Progress::begin(&path, &started(), Op::Update).is_err());
    }

    #[test]
    fn a_data_directory_only_root_writes_to_is_one_to_keep_it_in() {
        assert!(data_dir_fits(0o40755, 0).is_ok());
        assert!(data_dir_fits(0o40700, 0).is_ok());
        let err = data_dir_fits(0o40775, 0).unwrap_err();
        assert!(err.contains("other than root"), "{err}");
        assert!(data_dir_fits(0o40757, 0).is_err());
        assert!(data_dir_fits(0o41777, 0).is_err());
        let err = data_dir_fits(0o40755, 1000).unwrap_err();
        assert!(err.contains("uid 1000"), "{err}");
    }

    #[test]
    fn without_a_run_nothing_is_written() {
        // Only said: no run was begun in this process by this test, and
        // none of these fails or writes.
        step(StepId::Download);
        say("said");
        say_now("said at once");
        warn("warned");
        beat();
        finish(&Ok(()));
    }
}
