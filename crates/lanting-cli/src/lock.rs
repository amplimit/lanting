//! The lock a command holds while it changes what another run of it would
//! change too: `lanting update` on the binaries, `lanting pack` on the
//! installed packs.
//!
//! It is `flock` on a file, so it goes with the process however that ends
//! (killed, or the machine stopped), and no file left behind stops the next
//! run. The file holds the pid of the run that took it and its command, for
//! the one turned away to name: `lanting update` and `lanting channel` lock
//! the same file, as both replace the adapters' binaries. It stays when the lock goes: removed, a run that opened it
//! just before could lock it while another locks a new file in its place.

use std::io::Read as _;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow, bail};

/// A lock held: closing its file lets it go.
#[derive(Debug)]
pub struct Lock {
    /// Held, not read.
    _file: std::fs::File,
}

impl Lock {
    /// Take the lock on the file at `path` for `command` (`lanting update`,
    /// as messages name it), waiting up to `wait` for one held meanwhile:
    /// another process may hold it a moment only, to see whether a run is
    /// on.
    pub fn take(path: &Path, command: &str, wait: Duration) -> anyhow::Result<Self> {
        use std::io::{Seek as _, Write as _};

        let until = Instant::now() + wait;
        loop {
            let mut file = open_lock(path, command)?;
            match file.try_lock() {
                Ok(()) => {}
                Err(std::fs::TryLockError::WouldBlock) if Instant::now() < until => {
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    bail!(held_by(&mut file, path, command))
                }
                Err(std::fs::TryLockError::Error(e)) => {
                    return Err(e).with_context(|| format!("locking {}", path.display()));
                }
            }
            // A file removed or put in the place of this one meanwhile is
            // not the one the next run locks: opened again.
            if !is_at(&file, path)? {
                if Instant::now() >= until {
                    bail!("{} kept changing while it was locked", path.display());
                }
                continue;
            }
            file.set_len(0)?;
            file.rewind()?;
            writeln!(file, "{} {command}", std::process::id())?;
            return Ok(Self { _file: file });
        }
    }
}

/// Open the lock file at `path`, made if it is not there: never through a
/// link, only a regular file, root's when this runs as root (one another
/// user owns could be held or removed by them), and only its owner can
/// read or write it.
fn open_lock(path: &Path, command: &str) -> anyhow::Result<std::fs::File> {
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};

    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path);
    let denied = |e: &std::io::Error| matches!(e.raw_os_error(), Some(libc::EACCES | libc::EPERM));
    let file = match file {
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
            bail!("{} is a link: remove it", path.display())
        }
        Err(e) if denied(&e) => {
            bail!(
                "cannot open {}: run it as root (sudo {command})",
                path.display()
            )
        }
        other => other.with_context(|| format!("opening {}", path.display()))?,
    };
    let meta = file.metadata()?;
    // SAFETY: geteuid has no preconditions and cannot fail.
    let root = unsafe { libc::geteuid() } == 0;
    lock_file_fits(meta.is_file(), meta.uid(), root)
        .map_err(|why| anyhow!("{} {why}: remove it", path.display()))?;
    match file.set_permissions(std::fs::Permissions::from_mode(0o600)) {
        Err(e) if denied(&e) => bail!(
            "cannot set the mode of {}: run it as root (sudo {command})",
            path.display()
        ),
        other => other.with_context(|| format!("setting the mode of {}", path.display()))?,
    }
    Ok(file)
}

/// Why a lock file that is a regular file or not (`regular`), owned by
/// `uid`, is not one to lock, for a run as root or not.
fn lock_file_fits(regular: bool, uid: u32, root: bool) -> Result<(), String> {
    if !regular {
        return Err("is not a regular file".to_string());
    }
    if root && uid != 0 {
        return Err(format!("is owned by uid {uid}, not root"));
    }
    Ok(())
}

/// Whether open `file` is the one at `path` still.
fn is_at(file: &std::fs::File, path: &Path) -> anyhow::Result<bool> {
    use std::os::unix::fs::MetadataExt as _;

    let held = file.metadata()?;
    Ok(match std::fs::symlink_metadata(path) {
        Ok(there) => there.dev() == held.dev() && there.ino() == held.ino(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    })
}

/// What a run turned away says of lock file `file` at `path`: the pid of
/// the run in it and its command, when that process is there still.
fn held_by(file: &mut std::fs::File, path: &Path, command: &str) -> String {
    let mut text = String::new();
    let _ = file.read_to_string(&mut text);
    let (pid, holder) = holder_in(&text, command);
    // Named only while it is a lanting: a pid left in the file may be
    // another process's by now.
    match pid {
        Some(pid) if is_lanting(pid) => format!("another {holder} runs (pid {pid})"),
        _ => format!(
            "another process holds {}: {holder} runs, or something looks whether it does; \
             try again",
            path.display()
        ),
    }
}

/// The pid and the command a lock file's `text` names: `command` when it
/// names none, as those of 0.4.1 and before wrote it.
fn holder_in<'a>(text: &'a str, command: &'a str) -> (Option<u32>, &'a str) {
    let text = text.trim();
    let (pid, holder) = text
        .split_once(' ')
        .map_or((text, command), |(pid, holder)| (pid, holder.trim()));
    (pid.parse().ok().filter(|pid| *pid > 0), holder)
}

/// Whether the process `pid` is there and is a `lanting`.
pub fn is_lanting(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|comm| runs_lanting(&comm))
}

/// Whether a process whose `/proc/<pid>/comm` is `comm` is a `lanting`.
fn runs_lanting(comm: &str) -> bool {
    comm.trim_end_matches('\n') == "lanting"
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;

    const FILE: &str = ".lanting-test.flock";

    #[test]
    fn a_lock_file_is_a_regular_file_of_root_s() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let target = dir.path().join("target");
        std::fs::write(&target, "").unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        let err = Lock::take(&path, "lanting pack", Duration::ZERO).expect_err("a link");
        assert!(err.to_string().contains("is a link"), "{err}");
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(
            Lock::take(&path, "lanting pack", Duration::ZERO).is_err(),
            "a directory"
        );

        assert!(lock_file_fits(true, 0, true).is_ok());
        assert!(lock_file_fits(true, 1000, false).is_ok());
        let err = lock_file_fits(true, 1000, true).unwrap_err();
        assert!(err.contains("uid 1000"), "{err}");
        assert!(lock_file_fits(false, 0, true).is_err());
    }

    #[test]
    fn a_lock_file_put_in_place_of_the_one_locked_is_not_taken_for_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let file = open_lock(&path, "lanting pack").unwrap();
        assert!(is_at(&file, &path).unwrap());
        std::fs::remove_file(&path).unwrap();
        assert!(!is_at(&file, &path).unwrap(), "removed");
        std::fs::write(&path, "").unwrap();
        assert!(!is_at(&file, &path).unwrap(), "another in its place");
    }

    #[test]
    fn a_run_turned_away_names_the_command() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let held = Lock::take(&path, "lanting pack", Duration::ZERO).unwrap();
        let err = Lock::take(&path, "lanting pack", Duration::ZERO).expect_err("held");
        // This test's process is not a `lanting`, so its pid is not named.
        assert!(!err.to_string().contains("(pid"), "{err}");
        assert!(
            err.to_string()
                .contains("lanting pack runs, or something looks"),
            "{err}"
        );
        drop(held);
        drop(Lock::take(&path, "lanting pack", Duration::ZERO).expect("let go"));
        assert_eq!(
            holder_in("12 lanting channel\n", "lanting update"),
            (Some(12), "lanting channel")
        );
        assert_eq!(
            holder_in("12\n", "lanting update"),
            (Some(12), "lanting update")
        );
        assert_eq!(holder_in("", "lanting update"), (None, "lanting update"));
        assert!(runs_lanting("lanting\n"));
        assert!(!runs_lanting("lanting-gateway\n"));
        assert!(!runs_lanting("lanting-cli-1a2b\n"));
    }
}
