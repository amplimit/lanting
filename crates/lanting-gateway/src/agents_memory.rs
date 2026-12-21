//! The memory all agents share, and the gateway's place in the OOM killer's
//! order (issue #514).
//!
//! Every agent's cgroup sits under one parent, `/sys/fs/cgroup/lanting`; its
//! `memory.max` caps the agents together, from `[agents] memory_total_mb`,
//! at start and on every reload of the config. A cap lowered below what the
//! agents use makes the kernel reclaim their memory and then OOM-kill
//! processes inside the agents' cgroups only. The gateway itself runs with
//! a low `oom_score_adj`, and agents with a high one (set by the spawner),
//! so that a host short of memory kills an agent's process first.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use lanting_core::AgentsMemory;
use tracing::{debug, info, warn};

const MB: u64 = 1024 * 1024;

/// The gateway's `oom_score_adj`: far below everything else's, as losing it
/// loses every agent. One already lower (systemd's `OOMScoreAdjust=`, set
/// by root) is kept.
pub const GATEWAY_OOM_SCORE_ADJ: i32 = -900;

const MEMINFO: &str = "/proc/meminfo";

/// The parent of every agent cgroup, where the spawner puts it.
#[must_use]
pub fn parent_cgroup() -> PathBuf {
    Path::new("/sys/fs/cgroup").join(lanting_core::AGENT_CGROUP_PARENT)
}

/// Writes the agents' memory cap.
#[derive(Debug)]
pub struct Cap {
    /// The agents' parent cgroup; `None` when agents run without cgroups
    /// (`LANTING_SPAWNER=subprocess`).
    parent: Option<PathBuf>,
    /// `/proc/meminfo`, where the host's memory is read.
    meminfo: PathBuf,
    /// Held while a cap is written: one write at a time.
    writing: Mutex<()>,
    /// The settings of the latest reload, not written yet.
    latest: Mutex<Option<AgentsMemory>>,
}

/// The cap of the agents' parent cgroup and what they use now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reading {
    /// `None` for no cap.
    pub limit_bytes: Option<u64>,
    pub used_bytes: u64,
}

/// What a write of the cap did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Written {
    pub cap_mb: Option<u64>,
    pub used_before_mb: Option<u64>,
    pub used_after_mb: Option<u64>,
    /// Processes the OOM killer ended in the agents' cgroups meanwhile.
    pub killed: u64,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Cap {
    /// For agents without cgroups: nothing to cap.
    #[must_use]
    pub fn none() -> Self {
        Self::at(None, PathBuf::from(MEMINFO))
    }

    /// For the agents under `parent`.
    #[must_use]
    pub fn new(parent: PathBuf) -> Self {
        Self::at(Some(parent), PathBuf::from(MEMINFO))
    }

    fn at(parent: Option<PathBuf>, meminfo: PathBuf) -> Self {
        Self {
            parent,
            meminfo,
            writing: Mutex::new(()),
            latest: Mutex::new(None),
        }
    }

    /// Write the cap of reloaded `settings` off the async runtime: a cap
    /// below what the agents use is written only once the kernel has
    /// reclaimed or OOM-killed enough. Writes from reloads close together
    /// end with the latest settings written. Without a runtime (tests) it
    /// writes at once and returns `None`; else the task that waits for the
    /// write and says if it failed.
    pub fn reload(self: &Arc<Self>, settings: AgentsMemory) -> Option<tokio::task::JoinHandle<()>> {
        *lock(&self.latest) = Some(settings);
        let cap = Arc::clone(self);
        let write = move || {
            let _writing = lock(&cap.writing);
            let latest = lock(&cap.latest).take();
            if let Some(settings) = latest {
                cap.apply(&settings);
            }
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                let task = runtime.spawn_blocking(write);
                Some(runtime.spawn(async move {
                    if let Err(e) = task.await {
                        warn!(error = %e, "writing the agents' memory cap failed");
                    }
                }))
            }
            Err(_) => {
                write();
                None
            }
        }
    }

    /// Write the cap `settings` come to, and log what that did. Settings
    /// that come to none valid leave the cap as it is, and say why. Blocks
    /// while the kernel brings the agents under a lower cap.
    pub fn apply(&self, settings: &AgentsMemory) -> Option<Written> {
        let Some(parent) = &self.parent else {
            debug!("agents run without cgroups: [agents] memory_total_mb caps nothing");
            return None;
        };
        let host_mb = host_memory_mb(&self.meminfo);
        let cap_mb = match settings.cap_mb(host_mb) {
            Ok(cap) => cap,
            Err(e) => {
                warn!(
                    error = %e,
                    "[agents] memory cap not changed: the agents keep the one they had"
                );
                return None;
            }
        };
        let file = parent.join("memory.max");
        let value =
            cap_mb.map_or_else(|| "max".to_string(), |mb| mb.saturating_mul(MB).to_string());
        let used = || read_u64(&parent.join("memory.current")).map(|b| b / MB);
        let used_before_mb = used();
        let kills_before = oom_kills(parent);
        if let Err(e) = std::fs::write(&file, &value) {
            warn!(
                file = %file.display(),
                error = %e,
                "cannot write the agents' memory cap: they keep the one they had"
            );
            return None;
        }
        let written = Written {
            cap_mb,
            used_before_mb,
            used_after_mb: used(),
            killed: oom_kills(parent)
                .zip(kills_before)
                .map_or(0, |(after, before)| after.saturating_sub(before)),
        };
        log_written(&written, host_mb);
        Some(written)
    }

    /// The cap in force and what the agents use, when they have cgroups.
    #[must_use]
    pub fn reading(&self) -> Option<Reading> {
        let parent = self.parent.as_ref()?;
        let limit_bytes = std::fs::read_to_string(parent.join("memory.max"))
            .ok()
            .and_then(|raw| lanting_core::memory_max_bytes(&raw).ok())?;
        let used_bytes = read_u64(&parent.join("memory.current"))?;
        Some(Reading {
            limit_bytes,
            used_bytes,
        })
    }
}

fn log_written(w: &Written, host_mb: Option<u64>) {
    let Some(cap) = w.cap_mb else {
        info!(
            host_mb,
            used_mb = w.used_after_mb,
            "no memory cap of all agents together"
        );
        return;
    };
    info!(
        cap_mb = cap,
        host_mb,
        used_before_mb = w.used_before_mb,
        used_after_mb = w.used_after_mb,
        "memory cap of all agents together applied"
    );
    // Kills while the cap was written are the new cap's only when the
    // agents used more than it: an agent at its own limit is OOM-killed in
    // its cgroup whatever the cap.
    if w.used_before_mb.is_some_and(|used| used > cap) {
        warn!(
            cap_mb = cap,
            used_before_mb = w.used_before_mb,
            used_after_mb = w.used_after_mb,
            killed = w.killed,
            "the new cap was below what the agents used: the kernel reclaimed their memory, and \
             OOM-killed processes inside the agents' cgroups if it had to, to bring them under it"
        );
    } else if w.killed > 0 {
        info!(
            cap_mb = cap,
            killed = w.killed,
            "processes were OOM-killed in the agents' cgroups while the cap was written"
        );
    }
    if host_mb.is_some_and(|host| cap > host) {
        info!(
            cap_mb = cap,
            host_mb, "the agents' memory cap is above the host's memory"
        );
    }
}

/// `oom_kill` of the cgroup's `memory.events`: processes the OOM killer
/// ended in it and below.
fn oom_kills(cgroup: &Path) -> Option<u64> {
    std::fs::read_to_string(cgroup.join("memory.events"))
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("oom_kill ")?.trim().parse().ok())
}

/// The host's memory in MB, from `meminfo`.
fn host_memory_mb(meminfo: &Path) -> Option<u64> {
    std::fs::read_to_string(meminfo)
        .ok()
        .and_then(|raw| lanting_core::mem_total_mb(&raw))
}

fn read_u64(path: &Path) -> Option<u64> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// Lower the gateway's `oom_score_adj` to [`GATEWAY_OOM_SCORE_ADJ`] unless
/// it is lower already. That takes `CAP_SYS_RESOURCE` in the host's user
/// namespace; without it the gateway goes on as it is.
pub fn protect_gateway() {
    protect_at(Path::new("/proc/self/oom_score_adj"));
}

fn protect_at(file: &Path) -> Option<i32> {
    let now = std::fs::read_to_string(file)
        .ok()
        .and_then(|raw| raw.trim().parse::<i32>().ok());
    match now {
        None => {
            warn!(
                file = %file.display(),
                "cannot read the gateway's oom_score_adj: a host out of memory may kill the \
                 gateway before an agent"
            );
            return None;
        }
        Some(now) if now <= GATEWAY_OOM_SCORE_ADJ => {
            info!(oom_score_adj = now, "the gateway keeps its oom_score_adj");
            return Some(now);
        }
        Some(_) => {}
    }
    match std::fs::write(file, GATEWAY_OOM_SCORE_ADJ.to_string()) {
        Ok(()) => {
            info!(
                oom_score_adj = GATEWAY_OOM_SCORE_ADJ,
                "the gateway is the last the OOM killer picks"
            );
            Some(GATEWAY_OOM_SCORE_ADJ)
        }
        Err(e) => {
            warn!(
                error = %e,
                "cannot lower the gateway's oom_score_adj: that takes CAP_SYS_RESOURCE in the \
                 host's user namespace, which root in an unprivileged container does not have. \
                 A host out of memory may kill the gateway before an agent, and agents, which \
                 start at +500 still, can lower theirs back as far as the gateway's"
            );
            now
        }
    }
}

#[cfg(test)]
fn test_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lanting-mem-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    dir
}

/// A cap of a parent cgroup with `memory.max` (`max`) and `memory.current`
/// (`used_mb`) on a host of `host_mb`, and the parent.
#[cfg(test)]
pub(crate) fn test_cap(host_mb: u64, used_mb: u64) -> (Cap, PathBuf) {
    let dir = test_dir();
    let parent = dir.join("lanting");
    std::fs::create_dir(&parent).expect("mkdir");
    std::fs::write(parent.join("memory.max"), "max\n").expect("memory.max");
    std::fs::write(parent.join("memory.current"), (used_mb * MB).to_string())
        .expect("memory.current");
    let meminfo = dir.join("meminfo");
    std::fs::write(
        &meminfo,
        format!("MemTotal: {} kB\nMemFree: 1 kB\n", host_mb * 1024),
    )
    .expect("meminfo");
    let cap = Cap::at(Some(parent.clone()), meminfo);
    (cap, parent)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;
    use lanting_core::MemoryTotal;

    fn max(parent: &Path) -> String {
        std::fs::read_to_string(parent.join("memory.max")).unwrap()
    }

    #[test]
    fn the_cap_is_written_and_a_bad_one_keeps_the_previous() {
        let (cap, parent) = test_cap(8192, 100);
        assert!(cap.apply(&AgentsMemory::default()).is_some());
        assert_eq!(max(&parent), (7168 * MB).to_string());
        assert_eq!(
            cap.reading(),
            Some(Reading {
                limit_bytes: Some(7168 * MB),
                used_bytes: 100 * MB,
            })
        );

        let reserve_all = AgentsMemory {
            memory_reserve_mb: 8192,
            ..AgentsMemory::default()
        };
        assert!(cap.apply(&reserve_all).is_none());
        let too_small = AgentsMemory {
            memory_total_mb: MemoryTotal::Mb(64),
            ..AgentsMemory::default()
        };
        assert!(cap.apply(&too_small).is_none());
        assert_eq!(max(&parent), (7168 * MB).to_string(), "kept");

        let set = AgentsMemory {
            memory_total_mb: MemoryTotal::Mb(2048),
            ..AgentsMemory::default()
        };
        assert!(cap.apply(&set).is_some());
        assert_eq!(max(&parent), (2048 * MB).to_string());

        let none = AgentsMemory {
            memory_total_mb: MemoryTotal::Mb(0),
            ..AgentsMemory::default()
        };
        assert!(cap.apply(&none).is_some());
        assert_eq!(max(&parent), "max");
        assert_eq!(cap.reading().unwrap().limit_bytes, None);
    }

    #[test]
    fn a_write_says_what_the_agents_used_and_lost() {
        let (cap, parent) = test_cap(8192, 3000);
        std::fs::write(
            parent.join("memory.events"),
            "low 0\nhigh 0\nmax 4\noom 1\noom_kill 2\noom_group_kill 0\n",
        )
        .unwrap();
        assert_eq!(oom_kills(&parent), Some(2));
        let set = AgentsMemory {
            memory_total_mb: MemoryTotal::Mb(2048),
            ..AgentsMemory::default()
        };
        assert_eq!(
            cap.apply(&set),
            Some(Written {
                cap_mb: Some(2048),
                used_before_mb: Some(3000),
                used_after_mb: Some(3000),
                killed: 0,
            })
        );
    }

    #[tokio::test]
    async fn of_two_reloads_in_a_row_the_second_is_written() {
        let (cap, parent) = test_cap(8192, 0);
        let cap = Arc::new(cap);
        let mb = |mb| AgentsMemory {
            memory_total_mb: MemoryTotal::Mb(mb),
            ..AgentsMemory::default()
        };
        let first = cap.reload(mb(1024)).expect("on the runtime");
        let second = cap.reload(mb(2048)).expect("on the runtime");
        first.await.unwrap();
        second.await.unwrap();
        assert_eq!(max(&parent), (2048 * MB).to_string());
        assert!(lock(&cap.latest).is_none());
    }

    #[test]
    fn reloads_write_the_latest_settings() {
        let (cap, parent) = test_cap(8192, 0);
        let cap = Arc::new(cap);
        let task = cap.reload(AgentsMemory {
            memory_total_mb: MemoryTotal::Mb(1024),
            ..AgentsMemory::default()
        });
        assert!(task.is_none(), "without a runtime it writes at once");
        assert_eq!(max(&parent), (1024 * MB).to_string());
        assert!(lock(&cap.latest).is_none());
    }

    #[test]
    fn without_agent_cgroups_nothing_is_capped() {
        let cap = Cap::none();
        assert!(cap.apply(&AgentsMemory::default()).is_none());
        assert_eq!(cap.reading(), None);
    }

    #[test]
    fn the_gateway_lowers_its_oom_score_unless_it_is_lower() {
        let file = test_dir().join("oom_score_adj");
        std::fs::write(&file, "0\n").unwrap();
        assert_eq!(protect_at(&file), Some(GATEWAY_OOM_SCORE_ADJ));
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            GATEWAY_OOM_SCORE_ADJ.to_string()
        );
        std::fs::write(&file, "-1000\n").unwrap();
        assert_eq!(protect_at(&file), Some(-1000));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "-1000\n");
        assert_eq!(protect_at(&file.with_file_name("missing")), None);
    }
}
