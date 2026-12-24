//! `lanting doctor` — diagnostic checklist.
//!
//! Goal: tell the operator within 30 seconds *what's wrong* without
//! forcing them to grep logs or read the spec. Each check produces one
//! line: `[ok|warn|fail] <area> — <one-liner>`.
//!
//! Failure modes covered (the ones I personally hit while building lanting):
//! - `LANTING_AGE_KEY` env var unset but the credentials table is non-empty
//!   → gateway refuses to boot.
//! - `runtime_binary` / `init_binary` paths in config point at stale
//!   targets (built debug-only, then `cargo clean`).
//! - cgroup v2 not mounted, or the agent cgroup parent `lanting` cannot be
//!   created / written
//!   → the gateway refuses to start with isolation.
//! - `iptables` / `ip` / `nsenter` missing → agents start without
//!   outbound network.
//! - An installed pack's record the gateway ignores (not root's, or not
//!   one that checks), or a mount of one that does not exist → agents
//!   start without it.
//! - Stale PID file → `lanting gateway start --detach` refuses.
//! - Database schema out of sync (migration didn't run).
//! - An agent the gateway gave up restarting, with what its runtime
//!   printed before it exited.
//! - `[agents] memory_total_mb` the gateway cannot apply, or the memory
//!   limits of the agents running now adding up to more than the agents'
//!   cap (or the host).
//! - Gateway is up but no listen socket (rare, but happens when the
//!   OS denies bind).

use std::ffi::{CString, OsString};
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use sqlx::SqlitePool;
use sqlx::sqlite::SqliteConnectOptions;

use crate::api::Gateway;
use crate::paths::{self, CliConfig};

#[derive(Debug, Clone, Copy)]
enum Verdict {
    Ok,
    Warn,
    Fail,
}

impl Verdict {
    fn tag(self) -> &'static str {
        match self {
            Self::Ok => "[ok]  ",
            Self::Warn => "[warn]",
            Self::Fail => "[fail]",
        }
    }
}

fn line(v: Verdict, area: &str, msg: &str) {
    println!("{} {area:<16} {msg}", v.tag());
}

pub async fn run() -> anyhow::Result<()> {
    let cfg = paths::load_config().unwrap_or_default();
    let mut fails = 0usize;
    let mut warns = 0usize;

    macro_rules! mark {
        ($v:expr) => {
            match $v {
                Verdict::Fail => fails += 1,
                Verdict::Warn => warns += 1,
                Verdict::Ok => {}
            }
        };
    }

    println!("lanting doctor");
    println!();

    let v = check_config_present();
    mark!(v);
    let v = check_data_dir(&cfg);
    mark!(v);
    let v = check_age_key();
    mark!(v);
    let v = check_binaries();
    mark!(v);
    let v = check_landlock();
    mark!(v);
    let v = check_cgroup_v2();
    mark!(v);
    let v = check_cgroup_parent();
    mark!(v);
    let v = check_agents_memory(&cfg);
    mark!(v);
    let v = check_network_tools();
    mark!(v);
    let v = check_packs();
    mark!(v);
    let v = check_db(&cfg).await;
    mark!(v);
    let v = check_failed_agents(&cfg).await;
    mark!(v);
    let v = check_gateway_reachable(&cfg).await;
    mark!(v);
    let v = check_models().await;
    mark!(v);
    let v = check_search().await;
    mark!(v);

    println!();
    if fails == 0 && warns == 0 {
        println!("all good ✓");
    } else {
        println!("summary: {fails} fail, {warns} warn");
    }

    if fails > 0 {
        std::process::exit(1);
    }
    Ok(())
}

fn check_config_present() -> Verdict {
    match paths::config_path() {
        Some(p) => {
            line(Verdict::Ok, "config", &format!("found at {}", p.display()));
            Verdict::Ok
        }
        None => {
            line(
                Verdict::Warn,
                "config",
                "no config.toml found — running on compiled defaults. Run `lanting setup`.",
            );
            Verdict::Warn
        }
    }
}

fn check_data_dir(cfg: &CliConfig) -> Verdict {
    let d = paths::data_dir(cfg);
    if !d.exists() {
        line(
            Verdict::Fail,
            "data dir",
            &format!("{} does not exist — gateway can't start", d.display()),
        );
        return Verdict::Fail;
    }
    // Probe writability with a dotfile.
    let probe = d.join(".lanting_doctor_probe");
    match std::fs::write(&probe, b"x") {
        Ok(()) => {
            let _ = std::fs::remove_file(&probe);
            line(
                Verdict::Ok,
                "data dir",
                &format!("writable at {}", d.display()),
            );
            Verdict::Ok
        }
        Err(e) => {
            line(
                Verdict::Fail,
                "data dir",
                &format!("{} not writable: {e}", d.display()),
            );
            Verdict::Fail
        }
    }
}

fn check_age_key() -> Verdict {
    match std::env::var("LANTING_AGE_KEY") {
        Ok(s) if !s.is_empty() => {
            line(Verdict::Ok, "LANTING_AGE_KEY", "set");
            Verdict::Ok
        }
        Ok(_) => {
            line(Verdict::Warn, "LANTING_AGE_KEY", "set but empty");
            Verdict::Warn
        }
        Err(_) => {
            line(
                Verdict::Warn,
                "LANTING_AGE_KEY",
                "not set in this shell — gateway env may still have it (check via /proc on a running gateway). Required when credentials exist.",
            );
            Verdict::Warn
        }
    }
}

fn check_binaries() -> Verdict {
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            line(
                Verdict::Fail,
                "binaries",
                &format!("can't locate self: {e}"),
            );
            return Verdict::Fail;
        }
    };
    let dir = exe.parent().unwrap_or(Path::new("."));
    let candidates = [
        ("lanting-gateway", dir.join("lanting-gateway")),
        ("lanting-runtime", dir.join("lanting-runtime")),
        ("lanting-init", dir.join("lanting-init")),
    ];
    let mut worst = Verdict::Ok;
    for (name, p) in candidates {
        if p.exists() {
            line(
                Verdict::Ok,
                "binaries",
                &format!("{name} → {}", p.display()),
            );
        } else {
            line(
                Verdict::Fail,
                "binaries",
                &format!(
                    "{name} missing at {} (rebuild via `cargo build --release`)",
                    p.display()
                ),
            );
            worst = Verdict::Fail;
        }
    }
    worst
}

fn check_landlock() -> Verdict {
    if !cfg!(target_os = "linux") {
        return Verdict::Ok;
    }
    let allowed = std::env::var("LANTING_ALLOW_NO_LANDLOCK").as_deref() == Ok("1");
    match std::fs::read_to_string("/sys/kernel/security/lsm") {
        Ok(lsms) if lsms.split(',').any(|m| m.trim() == "landlock") => {
            line(Verdict::Ok, "landlock", "enabled");
            Verdict::Ok
        }
        Ok(_) if allowed => {
            line(
                Verdict::Warn,
                "landlock",
                "not enabled; LANTING_ALLOW_NO_LANDLOCK=1, so agents run without filesystem \
                 restriction",
            );
            Verdict::Warn
        }
        Ok(_) => {
            line(
                Verdict::Warn,
                "landlock",
                "not enabled in this kernel (needs 5.13+ with landlock in the lsm= list); \
                 the gateway refuses to start unless it runs with LANTING_ALLOW_NO_LANDLOCK=1",
            );
            Verdict::Warn
        }
        Err(e) => {
            line(
                Verdict::Warn,
                "landlock",
                &format!("could not read /sys/kernel/security/lsm: {e}"),
            );
            Verdict::Warn
        }
    }
}

fn check_cgroup_v2() -> Verdict {
    if !cfg!(target_os = "linux") {
        line(
            Verdict::Warn,
            "cgroup v2",
            "not Linux — the gateway refuses to start unless LANTING_SPAWNER=subprocess (no isolation)",
        );
        return Verdict::Warn;
    }
    if Path::new(CGROUP_ROOT).join("cgroup.controllers").exists() {
        line(Verdict::Ok, "cgroup v2", "mounted at /sys/fs/cgroup");
        Verdict::Ok
    } else {
        line(
            Verdict::Fail,
            "cgroup v2",
            "/sys/fs/cgroup/cgroup.controllers missing — boot with `systemd.unified_cgroup_hierarchy=1` or use a host with cgroup v2",
        );
        Verdict::Fail
    }
}

const CGROUP_ROOT: &str = "/sys/fs/cgroup";

const REQUIRED_CONTROLLERS: &[&str] = &["cpu", "memory", "pids"];

/// What the gateway's cgroup setup needs, gathered without creating the
/// agent cgroup parent or touching `cgroup.subtree_control`.
#[derive(Debug)]
struct ParentProbe {
    parent: PathBuf,
    parent_exists: bool,
    /// Write access to the parent, or to the cgroup root while the parent
    /// does not exist yet.
    writable: io::Result<()>,
    /// The cgroup root's `cgroup.controllers`.
    controllers: io::Result<String>,
    /// The cgroup root's `cgroup.subtree_control` (empty when unreadable).
    subtree_control: String,
    /// The cgroup root is not the host's root cgroup (it has
    /// `cgroup.type`, e.g. a container's cgroup namespace) and has member
    /// processes. cgroup v2 then refuses to enable controllers for its
    /// children (EBUSY); the host's root cgroup is exempt from that rule.
    root_busy: bool,
    root_user: bool,
}

fn probe_parent(root: &Path) -> ParentProbe {
    let parent = root.join(lanting_core::AGENT_CGROUP_PARENT);
    let parent_exists = parent.is_dir();
    let writable = writable(if parent_exists { &parent } else { root });
    let root_busy = root.join("cgroup.type").exists()
        && std::fs::read_to_string(root.join("cgroup.procs"))
            .is_ok_and(|procs| !procs.trim().is_empty());
    ParentProbe {
        parent,
        parent_exists,
        writable,
        controllers: std::fs::read_to_string(root.join("cgroup.controllers")),
        subtree_control: std::fs::read_to_string(root.join("cgroup.subtree_control"))
            .unwrap_or_default(),
        root_busy,
        // SAFETY: geteuid has no preconditions and cannot fail.
        root_user: unsafe { libc::geteuid() } == 0,
    }
}

fn absent<'a>(list: &str, wanted: &[&'a str]) -> Vec<&'a str> {
    wanted
        .iter()
        .copied()
        .filter(|c| !list.split_whitespace().any(|t| t == *c))
        .collect()
}

fn writable(path: &Path) -> io::Result<()> {
    let c = CString::new(path.as_os_str().as_bytes())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    // SAFETY: `c` is a valid NUL-terminated path for the duration of the call.
    if unsafe { libc::access(c.as_ptr(), libc::W_OK) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

const PARENT_HINT: &str = "run the gateway as root (see contrib/systemd/lanting.service), or set \
                          LANTING_SPAWNER=subprocess to run agents WITHOUT isolation (dev only)";

fn parent_verdict(p: &ParentProbe) -> (Verdict, String) {
    let parent = p.parent.display();
    if let Err(e) = &p.writable {
        let denied = matches!(e.raw_os_error(), Some(libc::EACCES | libc::EPERM));
        if denied && !p.root_user {
            return (
                Verdict::Warn,
                format!(
                    "cannot check {parent} as non-root ({e}); the gateway runs as root, so run \
                     `sudo lanting doctor`"
                ),
            );
        }
        let what = if p.parent_exists {
            format!("{parent} is not writable")
        } else {
            format!("cannot create {parent}")
        };
        return (
            Verdict::Warn,
            format!("{what} ({e}) — the gateway refuses to start; {PARENT_HINT}"),
        );
    }
    let raw = match &p.controllers {
        Ok(raw) => raw,
        Err(e) => {
            return (
                Verdict::Warn,
                format!("cannot read cgroup.controllers at the cgroup root: {e}"),
            );
        }
    };
    let missing = absent(raw, REQUIRED_CONTROLLERS);
    if !missing.is_empty() {
        return (
            Verdict::Warn,
            format!(
                "cgroup controllers `{}` are not offered at the cgroup root — the gateway \
                 refuses to start",
                missing.join(" ")
            ),
        );
    }
    let undelegated = absent(&p.subtree_control, REQUIRED_CONTROLLERS);
    if p.root_busy && !undelegated.is_empty() {
        return (
            Verdict::Warn,
            format!(
                "the cgroup root has member processes and does not enable `{}` for its \
                 children, which cgroup v2 then refuses to change (EBUSY) — the gateway \
                 refuses to start; inside a container, move its processes into a leaf cgroup \
                 or give it a delegated cgroup",
                undelegated.join(" ")
            ),
        );
    }
    if !p.root_user {
        return (
            Verdict::Warn,
            format!(
                "{parent} is writable, but not running as root — agent isolation also needs \
                 root for namespaces and NAT; {PARENT_HINT}"
            ),
        );
    }
    let state = if p.parent_exists {
        "is writable"
    } else {
        "can be created"
    };
    (Verdict::Ok, format!("{parent} {state}"))
}

fn check_cgroup_parent() -> Verdict {
    let root = Path::new(CGROUP_ROOT);
    if !cfg!(target_os = "linux") || !root.join("cgroup.controllers").exists() {
        return Verdict::Ok;
    }
    let (v, msg) = parent_verdict(&probe_parent(root));
    line(v, "agent cgroups", &msg);
    let retired = root.join(RETIRED_CGROUP_PARENT);
    if !retired.is_dir() {
        return v;
    }
    let agents = std::fs::read_dir(&retired).map_or(0, |entries| {
        entries
            .filter_map(Result::ok)
            .filter(|e| {
                e.path().is_dir()
                    && e.file_name().to_str().is_some_and(|name| {
                        !name.contains('.')
                            && name
                                .strip_prefix(lanting_core::AGENT_CGROUP_PREFIX)
                                .is_some_and(|id| id.parse::<lanting_core::AgentId>().is_ok())
                    })
            })
            .count()
    });
    let (rv, msg) = retired_parent_verdict(&retired, agents);
    line(rv, "old cgroups", &msg);
    match (v, rv) {
        (Verdict::Ok, Verdict::Warn) => Verdict::Warn,
        _ => v,
    }
}

const MB: u64 = 1024 * 1024;

/// What doctor reads of the agents' memory (issue #514).
#[derive(Debug)]
struct MemoryProbe {
    host_mb: Option<u64>,
    /// The cap in MB `[agents]` comes to, `None` for none.
    configured: Result<Option<u64>, String>,
    /// Whether the agents' parent cgroup is there: the gateway made it.
    parent: bool,
    /// Its `memory.max` in bytes, `None` for none.
    applied: Option<u64>,
    /// Its `memory.current`.
    used_bytes: Option<u64>,
    /// The `memory.max` of each running agent's cgroup, `None` for none.
    agents: Vec<Option<u64>>,
}

/// The memory all agents share: the cap config.toml comes to, the cap
/// in force and what the agents use (`memory.max` and `memory.current` of
/// their parent cgroup), and whether their limits add up to more. An
/// agent's limit comes from its role, team and own settings, which the
/// gateway combines; doctor adds up the `memory.max` of the agents'
/// cgroups instead, which only running agents have.
fn check_agents_memory(cfg: &CliConfig) -> Verdict {
    let root = Path::new(CGROUP_ROOT);
    if !cfg!(target_os = "linux") || !root.join("cgroup.controllers").exists() {
        return Verdict::Ok;
    }
    let read = |path: &Path| std::fs::read_to_string(path).ok();
    let host_mb = read(Path::new("/proc/meminfo")).and_then(|m| lanting_core::mem_total_mb(&m));
    let parent = root.join(lanting_core::AGENT_CGROUP_PARENT);
    let limit = |cgroup: &Path| {
        read(&cgroup.join("memory.max")).and_then(|m| lanting_core::memory_max_bytes(&m).ok())
    };
    let agents = std::fs::read_dir(&parent).map_or_else(
        |_| Vec::new(),
        |entries| {
            entries
                .filter_map(Result::ok)
                .filter(|e| {
                    e.path().is_dir()
                        && e.file_name()
                            .to_str()
                            .is_some_and(|n| n.starts_with(lanting_core::AGENT_CGROUP_PREFIX))
                })
                // An agent's cgroup outlives it until the gateway clears it:
                // only those with a process in them count.
                .filter(|e| read(&e.path().join("cgroup.events")).is_some_and(|ev| populated(&ev)))
                .filter_map(|e| limit(&e.path()))
                .collect()
        },
    );
    let probe = MemoryProbe {
        host_mb,
        configured: cfg.agents.cap_mb(host_mb),
        parent: parent.is_dir(),
        applied: limit(&parent).flatten(),
        used_bytes: read(&parent.join("memory.current")).and_then(|m| m.trim().parse().ok()),
        agents,
    };
    let (v, msg) = agents_memory_verdict(&probe);
    line(v, "agents' memory", &msg);
    v
}

/// Whether a cgroup's `cgroup.events` says a process is in it or below.
fn populated(events: &str) -> bool {
    events.lines().any(|l| l.trim() == "populated 1")
}

fn agents_memory_verdict(p: &MemoryProbe) -> (Verdict, String) {
    let mb = |bytes: u64| bytes / MB;
    let host = p.host_mb.map_or_else(
        || "the host's memory unknown".to_string(),
        |h| format!("host {h} MB"),
    );
    let mut msg = String::new();
    let mut verdict = Verdict::Ok;
    // The cap in force: the parent's when the gateway made it, else the
    // one it would apply.
    let cap_bytes = if p.parent {
        p.applied
    } else {
        p.configured
            .clone()
            .ok()
            .flatten()
            .map(|c| c.saturating_mul(MB))
    };
    match cap_bytes {
        Some(cap) => msg.push_str(&format!("cap {} MB ({host})", mb(cap))),
        None => msg.push_str(&format!("no cap ({host})")),
    }
    if let Some(used) = p.used_bytes {
        msg.push_str(&format!(", agents use {} MB", mb(used)));
    }
    match &p.configured {
        Err(e) => {
            verdict = Verdict::Warn;
            msg.push_str(&format!(
                "; [agents] in config.toml is not applied: {e}; the gateway keeps the cap it had"
            ));
        }
        Ok(configured) if p.parent && configured.map(|c| c.saturating_mul(MB)) != p.applied => {
            msg.push_str(&format!(
                "; config.toml comes to {}, which the gateway applies when it starts or \
                 reloads its config",
                configured.map_or_else(|| "no cap".to_string(), |c| format!("{c} MB"))
            ));
        }
        Ok(_) => {}
    }
    if !p.parent {
        msg.push_str("; no agent cgroups yet");
        return (verdict, msg);
    }
    if p.agents.is_empty() {
        msg.push_str("; no agent runs now");
        return (verdict, msg);
    }
    let unlimited = p.agents.iter().filter(|a| a.is_none()).count();
    let sum: u64 = p.agents.iter().flatten().sum();
    let total = cap_bytes.or_else(|| p.host_mb.map(|h| h.saturating_mul(MB)));
    let against = if cap_bytes.is_some() {
        "the cap"
    } else {
        "the host's memory"
    };
    msg.push_str(&format!(
        "; the limits of the {} running agent(s) add up to {} MB",
        p.agents.len(),
        mb(sum)
    ));
    if unlimited > 0 {
        verdict = Verdict::Warn;
        msg.push_str(&format!(
            ", and {unlimited} of them have none: together they can take more than {against}"
        ));
    } else if total.is_some_and(|t| sum > t) {
        verdict = Verdict::Warn;
        msg.push_str(&format!(
            ", more than {against}: agents rarely peak together, but if they do, the kernel \
             reclaims their memory and then OOM-kills inside their cgroups"
        ));
    }
    (verdict, msg)
}

/// `lanting_spawner::cgroup::RETIRED_PARENT`; the CLI does not link the spawner.
const RETIRED_CGROUP_PARENT: &str = "havn.slice";

fn retired_parent_verdict(retired: &Path, agents: usize) -> (Verdict, String) {
    let path = retired.display();
    if agents == 0 {
        return (
            Verdict::Ok,
            format!(
                "{path} is left from an older gateway; the gateway removes it at start-up \
                 unless systemd manages havn.slice"
            ),
        );
    }
    (
        Verdict::Warn,
        format!(
            "{path} holds {agents} agent cgroup(s) of an older gateway; restart the gateway \
             to kill those agents and remove them"
        ),
    )
}

/// Binaries the spawner execs for per-agent networking, with the Debian /
/// Ubuntu package that ships each.
const NETWORK_TOOLS: &[(&str, &str)] = &[
    ("iptables", "iptables"),
    ("ip", "iproute2"),
    ("nsenter", "util-linux"),
];

/// Same lookup as `lanting_spawner::network::resolve_tool` (absolute `PATH`
/// entries, as root only root-owned ones that are not group/other-writable,
/// then these), so doctor and the gateway agree; the CLI does not link the
/// spawner.
const SBIN_DIRS: &[&str] = &["/usr/local/sbin", "/usr/sbin", "/sbin"];

fn find_tool(name: &str, path_var: Option<&OsString>, root: bool) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt as _;
    let mut dirs: Vec<PathBuf> = path_var
        .map(|p| {
            std::env::split_paths(p)
                .filter(|d| d.is_absolute() && (!root || root_owned_dir(d)))
                .collect()
        })
        .unwrap_or_default();
    dirs.extend(SBIN_DIRS.iter().map(PathBuf::from));
    dirs.into_iter().map(|d| d.join(name)).find(|p| {
        p.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    })
}

fn root_owned_dir(dir: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    dir.metadata()
        .is_ok_and(|m| m.is_dir() && m.uid() == 0 && m.mode() & 0o022 == 0)
}

fn network_tools_verdict(missing: &[(&str, &str)]) -> (Verdict, String) {
    if missing.is_empty() {
        let bins: Vec<&str> = NETWORK_TOOLS.iter().map(|(bin, _)| *bin).collect();
        return (Verdict::Ok, format!("{} found", bins.join(", ")));
    }
    let bins: Vec<&str> = missing.iter().map(|(bin, _)| *bin).collect();
    let packages: Vec<&str> = missing.iter().map(|(_, pkg)| *pkg).collect();
    // The gateway checks host routes with `ip` before it starts; the other
    // two only gate agent egress.
    let effect = if bins.contains(&"ip") {
        "the gateway refuses to start"
    } else {
        "agents start without outbound network"
    };
    (
        Verdict::Warn,
        format!(
            "{} not found — {effect}; install with `apt-get install {}` (iptables with the \
             nft or legacy backend) and restart the gateway",
            bins.join(", "),
            packages.join(" ")
        ),
    )
}

fn check_network_tools() -> Verdict {
    if !cfg!(target_os = "linux") {
        return Verdict::Ok;
    }
    let path_var = std::env::var_os("PATH");
    // SAFETY: geteuid has no preconditions and cannot fail.
    let root = unsafe { libc::geteuid() } == 0;
    let missing: Vec<(&str, &str)> = NETWORK_TOOLS
        .iter()
        .copied()
        .filter(|(bin, _)| find_tool(bin, path_var.as_ref(), root).is_none())
        .collect();
    let (v, msg) = network_tools_verdict(&missing);
    line(v, "network tools", &msg);
    v
}

/// The installed packs (issue #520), as the gateway reads them: a record
/// it ignores, and a mount of one that agents would start without.
fn check_packs() -> Verdict {
    use lanting_core::pack;
    let read = pack::read_registry(Path::new(pack::REGISTRY_DIR), 0);
    let mut worst = Verdict::Ok;
    for (v, msg) in packs_lines(read, Path::new("/"), 0) {
        line(v, "packs", &msg);
        if !matches!(v, Verdict::Ok) {
            worst = v;
        }
    }
    worst
}

fn packs_lines(
    read: io::Result<Vec<lanting_core::pack::RecordFile>>,
    root: &Path,
    owner: u32,
) -> Vec<(Verdict, String)> {
    use lanting_core::pack::{self, Signature};
    let files = match read {
        Ok(files) => files,
        Err(e) => {
            return vec![(
                Verdict::Warn,
                format!("{e}: the gateway reads none of the pack records in it"),
            )];
        }
    };
    if files.is_empty() {
        return vec![(Verdict::Ok, "none installed".into())];
    }
    let mut lines = Vec::new();
    let mut good = Vec::new();
    for file in files {
        let record = match file.read {
            Ok(record) => record,
            Err(e) => {
                lines.push((
                    Verdict::Warn,
                    format!("{e}; the gateway ignores this record"),
                ));
                continue;
            }
        };
        let manifest = &record.manifest;
        let signed = match record.signature {
            Signature::Verified { .. } => "signed",
            Signature::Unsigned => "unsigned",
        };
        let shown = format!("{} {} ({signed})", manifest.name, manifest.version);
        let mut fine = true;
        for mount in &manifest.mounts {
            let why = match pack::resolve_mount(root, &mount.path, owner) {
                Ok(_) => continue,
                Err(e) if e.kind() == io::ErrorKind::NotFound => format!(
                    "{}: {} does not exist; agents start without it (install the pack \
                     again: `lanting pack install {}`)",
                    shown, mount.path, manifest.name
                ),
                Err(e) => format!(
                    "{shown}: {e}; agents start without it (check where the link points, \
                     and that root owns it and every directory on the way and no one \
                     else may write in them)"
                ),
            };
            fine = false;
            lines.push((Verdict::Warn, why));
        }
        if fine {
            good.push(shown);
        }
    }
    if !good.is_empty() {
        lines.insert(0, (Verdict::Ok, format!("installed: {}", good.join(", "))));
    }
    lines
}

fn db_file(cfg: &CliConfig) -> PathBuf {
    match cfg.db_path.clone() {
        Some(p) => p,
        None => paths::data_dir(cfg).join("lanting.db"),
    }
}

/// An agent the gateway gave up restarting, and the last lines its
/// runtime wrote to stderr then.
#[derive(Debug)]
struct FailedAgent {
    id: String,
    name: String,
    stderr: Vec<String>,
}

/// Agents in `error` status: the supervisor gave up on them. What their
/// runtime said comes from the audit entry it wrote then.
async fn check_failed_agents(cfg: &CliConfig) -> Verdict {
    let db_path = db_file(cfg);
    if !db_path.exists() {
        // `database` above says so.
        return Verdict::Ok;
    }
    let opts = SqliteConnectOptions::new()
        .filename(&db_path)
        .read_only(true);
    let Ok(pool) = SqlitePool::connect_with(opts).await else {
        return Verdict::Ok;
    };
    let rows: Result<Vec<(String, String, Option<String>)>, _> = sqlx::query_as(
        r"SELECT a.id, a.name,
                 (SELECT l.details FROM audit_log l
                  WHERE l.agent_id = a.id AND l.action = 'agent.restart_abandoned'
                  ORDER BY l.created_at DESC LIMIT 1)
          FROM agents a WHERE a.status = 'error' ORDER BY a.name",
    )
    .fetch_all(&pool)
    .await;
    pool.close().await;
    let Ok(rows) = rows else {
        return Verdict::Ok;
    };
    let failed: Vec<FailedAgent> = rows
        .into_iter()
        .map(|(id, name, details)| FailedAgent {
            id,
            name,
            stderr: details
                .and_then(|d| serde_json::from_str::<serde_json::Value>(&d).ok())
                .and_then(|d| serde_json::from_value(d["stderr"].clone()).ok())
                .unwrap_or_default(),
        })
        .collect();
    let (v, msg) = failed_agents_verdict(&failed);
    line(v, "agents", &msg);
    v
}

fn failed_agents_verdict(failed: &[FailedAgent]) -> (Verdict, String) {
    if failed.is_empty() {
        return (Verdict::Ok, "none given up on".into());
    }
    let mut msg = format!(
        "{} agent(s) kept failing and are not restarted until started again:",
        failed.len()
    );
    for agent in failed {
        msg.push_str(&format!("\n{:22}{} ({})", "", agent.name, agent.id));
        if agent.stderr.is_empty() {
            msg.push_str(&format!(
                "\n{:24}its runtime printed nothing; see `journalctl -u lanting | grep {}`",
                "", agent.id
            ));
        }
        for text in &agent.stderr {
            msg.push_str(&format!("\n{:24}| {text}", ""));
        }
    }
    (Verdict::Warn, msg)
}

async fn check_db(cfg: &CliConfig) -> Verdict {
    let db_path = db_file(cfg);
    if !db_path.exists() {
        line(
            Verdict::Warn,
            "database",
            &format!(
                "{} not yet created — first gateway start will create it",
                db_path.display()
            ),
        );
        return Verdict::Warn;
    }
    let opts = SqliteConnectOptions::new()
        .filename(&db_path)
        .read_only(true);
    let pool = match SqlitePool::connect_with(opts).await {
        Ok(p) => p,
        Err(e) => {
            line(Verdict::Fail, "database", &format!("connect failed: {e}"));
            return Verdict::Fail;
        }
    };
    let r: Result<i64, _> = sqlx::query_scalar(
        r"SELECT COUNT(*) FROM sqlite_master
          WHERE type='table' AND name IN ('users','agents','credentials')",
    )
    .fetch_one(&pool)
    .await;
    pool.close().await;
    match r {
        Ok(n) if n == 3 => {
            line(
                Verdict::Ok,
                "database",
                &format!("schema present at {}", db_path.display()),
            );
            Verdict::Ok
        }
        Ok(n) => {
            line(
                Verdict::Fail,
                "database",
                &format!("expected 3 core tables, found {n}; migrations didn't run cleanly"),
            );
            Verdict::Fail
        }
        Err(e) => {
            line(
                Verdict::Fail,
                "database",
                &format!("schema probe failed: {e}"),
            );
            Verdict::Fail
        }
    }
}

async fn check_gateway_reachable(cfg: &CliConfig) -> Verdict {
    let pid_path = paths::pid_file(cfg);
    let pid_alive = paths::read_pid(&pid_path)
        .ok()
        .flatten()
        .is_some_and(paths::pid_alive);

    let gw = match Gateway::from_env() {
        Ok(g) => g,
        Err(e) => {
            line(Verdict::Fail, "gateway api", &format!("client init: {e}"));
            return Verdict::Fail;
        }
    };
    match gw.get_json::<serde_json::Value>("/me").await {
        Ok(_) => {
            line(Verdict::Ok, "gateway api", &format!("{} responds", gw.base));
            Verdict::Ok
        }
        Err(_) if !pid_alive => {
            line(
                Verdict::Warn,
                "gateway api",
                "not running (no pid file or pid stale) — start it with `lanting gateway start --detach`",
            );
            Verdict::Warn
        }
        Err(e) => {
            line(
                Verdict::Fail,
                "gateway api",
                &format!("pid alive but API unreachable at {}: {e}", gw.base),
            );
            Verdict::Fail
        }
    }
}

#[derive(Debug, serde::Deserialize)]
struct CredentialProvider {
    provider: String,
    enabled: bool,
}

// Needs the running gateway; `gateway api` above reports when it is not.
async fn check_models() -> Verdict {
    let Ok(gw) = Gateway::from_env() else {
        return Verdict::Ok;
    };
    let Ok(view) = gw.get_json::<crate::model::ModelsView>("/llm/models").await else {
        return Verdict::Ok;
    };
    let creds: Option<Vec<CredentialProvider>> = gw.get_json("/credentials").await.ok();
    let (verdict, msg) = models_verdict(&view, creds.as_deref());
    line(verdict, "models", &msg);
    verdict
}

#[derive(Debug, serde::Deserialize)]
struct SearchStatus {
    provider: String,
    backend: Option<String>,
}

// Needs the running gateway, like `check_models`.
async fn check_search() -> Verdict {
    let Ok(gw) = Gateway::from_env() else {
        return Verdict::Ok;
    };
    let Ok(status) = gw.get_json::<SearchStatus>("/search").await else {
        return Verdict::Ok;
    };
    let (verdict, msg) = search_verdict(&status);
    line(verdict, "web search", &msg);
    verdict
}

fn search_verdict(status: &SearchStatus) -> (Verdict, String) {
    match (&status.backend, status.provider.as_str()) {
        (Some(backend), _) => (Verdict::Ok, format!("web_search runs on {backend}")),
        (None, "off") => (Verdict::Ok, "off ([search] provider = \"off\")".into()),
        (None, "auto") => (
            Verdict::Warn,
            "your agents have no web_search: add a search key with `lanting credential add \
             search:brave <key>` (or search:tavily, search:exa), an OpenRouter key, or set \
             [search] searxng_url"
                .into(),
        ),
        (None, provider) => (
            Verdict::Warn,
            format!(
                "your agents have no web_search: [search] provider = {provider:?} needs {}",
                if provider == "openrouter" {
                    "an OpenRouter key and an openrouter: model".to_string()
                } else {
                    format!("a search:{provider} key")
                }
            ),
        ),
    }
}

fn models_verdict(
    view: &crate::model::ModelsView,
    creds: Option<&[CredentialProvider]>,
) -> (Verdict, String) {
    let Some(default) = view.effective_default.as_deref() else {
        return (
            Verdict::Warn,
            "no model in [[llm.models]]: agents cannot chat until one is added, e.g. \
             `lanting model add anthropic:claude-sonnet-4-6`"
                .into(),
        );
    };
    let listed = format!("{} listed, default {default}", view.models.len());
    // Without the credential list there is nothing to check them against.
    let Some(creds) = creds else {
        return (Verdict::Ok, listed);
    };
    let mut missing: Vec<&str> = Vec::new();
    for m in &view.models {
        let provider = m.id.split_once(':').map_or("", |(p, _)| p);
        // An endpoint is called without a key when there is none.
        if view.endpoints.iter().any(|e| e.name == provider) {
            continue;
        }
        let covered = creds.iter().any(|c| {
            c.enabled && c.provider.strip_prefix("llm:").unwrap_or(&c.provider) == provider
        });
        if !covered && !missing.contains(&provider) {
            missing.push(provider);
        }
    }
    if missing.is_empty() {
        (Verdict::Ok, listed)
    } else {
        (
            Verdict::Warn,
            format!(
                "{listed}; no enabled credential of yours for {}: calls to those models fail \
                 unless a team credential covers them or one is added with \
                 `lanting credential add <provider> <key>`",
                missing.join(", ")
            ),
        )
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    fn memory(agents: Vec<Option<u64>>) -> MemoryProbe {
        MemoryProbe {
            host_mb: Some(8192),
            configured: Ok(Some(7168)),
            parent: true,
            applied: Some(7168 * MB),
            used_bytes: Some(300 * MB),
            agents,
        }
    }

    #[test]
    fn only_cgroups_with_a_process_count() {
        assert!(populated("populated 1\nfrozen 0\n"));
        assert!(!populated("populated 0\nfrozen 0\n"));
        assert!(!populated(""));
    }

    #[test]
    fn agents_limits_past_the_cap_warn() {
        let (v, msg) = agents_memory_verdict(&memory(vec![Some(1536 * MB); 4]));
        assert!(matches!(v, Verdict::Ok), "{msg}");
        assert!(
            msg.contains("cap 7168 MB (host 8192 MB), agents use 300 MB"),
            "{msg}"
        );
        assert!(
            msg.contains("4 running agent(s) add up to 6144 MB"),
            "{msg}"
        );

        let (v, msg) = agents_memory_verdict(&memory(vec![Some(1536 * MB); 5]));
        assert!(matches!(v, Verdict::Warn), "{msg}");
        assert!(msg.contains("7680 MB, more than the cap"), "{msg}");

        let (v, msg) = agents_memory_verdict(&memory(vec![Some(512 * MB), None]));
        assert!(matches!(v, Verdict::Warn), "{msg}");
        assert!(msg.contains("1 of them have none"), "{msg}");

        let (v, msg) = agents_memory_verdict(&memory(Vec::new()));
        assert!(matches!(v, Verdict::Ok), "{msg}");
        assert!(msg.contains("no agent runs now"), "{msg}");
    }

    #[test]
    fn without_a_cap_agents_limits_are_held_against_the_host() {
        let mut p = memory(vec![Some(4096 * MB), Some(4097 * MB)]);
        p.configured = Ok(None);
        p.applied = None;
        let (v, msg) = agents_memory_verdict(&p);
        assert!(matches!(v, Verdict::Warn), "{msg}");
        assert!(msg.starts_with("no cap (host 8192 MB)"), "{msg}");
        assert!(msg.contains("more than the host's memory"), "{msg}");
    }

    #[test]
    fn a_cap_the_gateway_cannot_apply_warns() {
        let mut p = memory(Vec::new());
        p.configured = Err("memory_total_mb = 64 is below the smallest cap".into());
        let (v, msg) = agents_memory_verdict(&p);
        assert!(matches!(v, Verdict::Warn), "{msg}");
        assert!(
            msg.contains("is not applied: memory_total_mb = 64"),
            "{msg}"
        );

        let mut p = memory(Vec::new());
        p.configured = Ok(Some(4096));
        let (v, msg) = agents_memory_verdict(&p);
        assert!(matches!(v, Verdict::Ok), "{msg}");
        assert!(msg.contains("config.toml comes to 4096 MB"), "{msg}");

        let mut p = memory(Vec::new());
        p.parent = false;
        p.applied = None;
        let (_, msg) = agents_memory_verdict(&p);
        assert!(msg.starts_with("cap 7168 MB"), "{msg}");
        assert!(msg.contains("no agent cgroups yet"), "{msg}");
    }

    #[test]
    fn failed_agents_are_listed_with_what_their_runtime_said() {
        assert!(matches!(failed_agents_verdict(&[]).0, Verdict::Ok));
        let failed = [
            FailedAgent {
                id: "a1".into(),
                name: "alpha".into(),
                stderr: vec![
                    "Error: opening agent.db".into(),
                    "    migrate: migration 8 was previously applied but has been modified".into(),
                ],
            },
            FailedAgent {
                id: "b2".into(),
                name: "beta".into(),
                stderr: Vec::new(),
            },
        ];
        let (v, msg) = failed_agents_verdict(&failed);
        assert!(matches!(v, Verdict::Warn));
        assert!(msg.contains("alpha (a1)"), "{msg}");
        assert!(msg.contains("| Error: opening agent.db"), "{msg}");
        assert!(msg.contains("migration 8 was previously applied"), "{msg}");
        assert!(msg.contains("journalctl -u lanting | grep b2"), "{msg}");
    }

    fn view(ids: &[&str]) -> crate::model::ModelsView {
        crate::model::ModelsView {
            version: String::new(),
            default_model: None,
            title_model: None,
            effective_default: ids.first().map(|s| (*s).to_string()),
            models: ids
                .iter()
                .map(|id| crate::model::ModelEntry {
                    id: (*id).into(),
                    label: None,
                    max_output_tokens: None,
                    vision: None,
                    video: None,
                    thinking: None,
                    context_window: None,
                    fallback: Vec::new(),
                    price: None,
                })
                .collect(),
            endpoints: Vec::new(),
        }
    }

    fn cred(provider: &str, enabled: bool) -> CredentialProvider {
        CredentialProvider {
            provider: provider.into(),
            enabled,
        }
    }

    #[test]
    fn models_need_a_list_and_a_credential_per_provider() {
        let (v, msg) = models_verdict(&view(&[]), Some(&[]));
        assert!(
            matches!(v, Verdict::Warn) && msg.contains("lanting model add"),
            "{msg}"
        );
        let (v, msg) = models_verdict(
            &view(&["openrouter:deepseek/deepseek-r1:free", "anthropic:claude-x"]),
            Some(&[cred("llm:openrouter", true), cred("anthropic", false)]),
        );
        assert!(matches!(v, Verdict::Warn), "{msg}");
        assert!(
            msg.contains("for anthropic") && !msg.contains("for openrouter"),
            "{msg}"
        );
        let (v, msg) = models_verdict(
            &view(&["openrouter:deepseek/deepseek-r1:free"]),
            Some(&[cred("openrouter", true)]),
        );
        assert!(matches!(v, Verdict::Ok), "{msg}");
        let (v, msg) = models_verdict(&view(&["anthropic:claude-x"]), None);
        assert!(
            matches!(v, Verdict::Ok),
            "unreadable credentials are not missing: {msg}"
        );
        // An endpoint's model needs no key.
        let mut local = view(&["ollama:qwen3"]);
        local.endpoints.push(crate::model::EndpointView {
            name: "ollama".into(),
            api: "openai".into(),
        });
        let (v, msg) = models_verdict(&local, Some(&[]));
        assert!(matches!(v, Verdict::Ok), "{msg}");
    }

    #[test]
    fn search_reports_the_backend_or_how_to_add_one() {
        let status = |provider: &str, backend: Option<&str>| SearchStatus {
            provider: provider.into(),
            backend: backend.map(str::to_string),
        };
        let (v, msg) = search_verdict(&status("auto", Some("openrouter")));
        assert!(
            matches!(v, Verdict::Ok) && msg.contains("openrouter"),
            "{msg}"
        );
        let (v, _) = search_verdict(&status("off", None));
        assert!(matches!(v, Verdict::Ok));
        let (v, msg) = search_verdict(&status("auto", None));
        assert!(
            matches!(v, Verdict::Warn) && msg.contains("search:brave"),
            "{msg}"
        );
        let (v, msg) = search_verdict(&status("exa", None));
        assert!(
            matches!(v, Verdict::Warn) && msg.contains("search:exa"),
            "{msg}"
        );
    }

    fn probe(parent_exists: bool, writable: io::Result<()>, root_user: bool) -> ParentProbe {
        ParentProbe {
            parent: PathBuf::from("/sys/fs/cgroup/lanting"),
            parent_exists,
            writable,
            controllers: Ok("cpuset cpu io memory hugetlb pids rdma misc\n".into()),
            subtree_control: "cpu memory pids\n".into(),
            root_busy: false,
            root_user,
        }
    }

    fn denied() -> io::Result<()> {
        Err(io::Error::from_raw_os_error(libc::EACCES))
    }

    #[test]
    fn uncreatable_parent_as_root_warns_with_fix_hint() {
        let (v, msg) = parent_verdict(&probe(false, denied(), true));
        assert!(matches!(v, Verdict::Warn));
        assert!(
            msg.contains("cannot create /sys/fs/cgroup/lanting "),
            "{msg}"
        );
        assert!(msg.contains("run the gateway as root"), "{msg}");
    }

    #[test]
    fn denied_as_non_root_asks_for_sudo() {
        let (v, msg) = parent_verdict(&probe(false, denied(), false));
        assert!(matches!(v, Verdict::Warn));
        assert!(msg.contains("sudo lanting doctor"), "{msg}");
        assert!(!msg.contains("refuses to start"), "{msg}");
    }

    #[test]
    fn busy_namespace_root_without_controllers_warns() {
        let mut p = probe(true, Ok(()), true);
        p.subtree_control = "cpu pids\n".into();
        p.root_busy = true;
        let (v, msg) = parent_verdict(&p);
        assert!(matches!(v, Verdict::Warn));
        assert!(msg.contains("`memory`") && msg.contains("EBUSY"), "{msg}");

        p.root_busy = false;
        let (v, _) = parent_verdict(&p);
        assert!(matches!(v, Verdict::Ok));
    }

    #[test]
    fn unwritable_existing_parent_warns() {
        let (v, msg) = parent_verdict(&probe(true, denied(), true));
        assert!(matches!(v, Verdict::Warn));
        assert!(msg.contains("is not writable"), "{msg}");
    }

    #[test]
    fn read_only_cgroupfs_warns_even_as_root() {
        let ro = Err(io::Error::from_raw_os_error(libc::EROFS));
        let (v, _) = parent_verdict(&probe(false, ro, true));
        assert!(matches!(v, Verdict::Warn));
    }

    #[test]
    fn missing_controller_warns() {
        let mut p = probe(true, Ok(()), true);
        p.controllers = Ok("cpu io pids\n".into());
        let (v, msg) = parent_verdict(&p);
        assert!(matches!(v, Verdict::Warn));
        assert!(msg.contains("`memory`"), "{msg}");
    }

    #[test]
    fn writable_parent_without_root_warns() {
        let (v, msg) = parent_verdict(&probe(true, Ok(()), false));
        assert!(matches!(v, Verdict::Warn));
        assert!(msg.contains("not running as root"), "{msg}");
    }

    #[test]
    fn leftover_havn_slice_is_reported() {
        let retired = Path::new("/sys/fs/cgroup/havn.slice");
        let (v, msg) = retired_parent_verdict(retired, 0);
        assert!(matches!(v, Verdict::Ok));
        assert!(msg.contains("removes it at start-up"), "{msg}");
        let (v, msg) = retired_parent_verdict(retired, 2);
        assert!(matches!(v, Verdict::Warn));
        assert!(msg.contains("holds 2 agent cgroup(s)"), "{msg}");
    }

    #[test]
    fn creatable_parent_as_root_is_ok() {
        let (v, msg) = parent_verdict(&probe(false, Ok(()), true));
        assert!(matches!(v, Verdict::Ok));
        assert!(msg.contains("can be created"), "{msg}");
    }

    #[test]
    fn missing_network_tools_warn_with_packages() {
        let (v, msg) = network_tools_verdict(&[("iptables", "iptables"), ("ip", "iproute2")]);
        assert!(matches!(v, Verdict::Warn));
        assert!(msg.starts_with("iptables, ip not found"), "{msg}");
        assert!(msg.contains("refuses to start"), "{msg}");
        assert!(msg.contains("apt-get install iptables iproute2"), "{msg}");
        let (_, msg) = network_tools_verdict(&[("iptables", "iptables")]);
        assert!(msg.contains("without outbound network"), "{msg}");
    }

    #[test]
    fn present_network_tools_are_ok() {
        let (v, _) = network_tools_verdict(&[]);
        assert!(matches!(v, Verdict::Ok));
    }

    #[test]
    fn find_tool_needs_an_executable_file() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = std::env::temp_dir().join(format!("lanting-doctor-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let tool = dir.join("lanting-doctor-tool");
        std::fs::write(&tool, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o644)).unwrap();
        let path = Some(dir.clone().into_os_string());
        assert_eq!(find_tool("lanting-doctor-tool", path.as_ref(), false), None);
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            find_tool("lanting-doctor-tool", path.as_ref(), false),
            Some(tool)
        );
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert_eq!(find_tool("lanting-doctor-tool", path.as_ref(), true), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn pack_record(name: &str, mounts: &[&str]) -> String {
        let mut text = format!(
            "format = 1\nsha256 = \"{}\"\ninstalled_at = \"2026-12-24T09:30:00Z\"\n\
             installed_by = \"it-admin\"\n\n[source]\nkind = \"release\"\n\
             repository = \"amplimit/lanting-pack-{name}\"\ntag = \"v0.1.0\"\n\n\
             [signature]\nkind = \"unsigned\"\n\n[manifest]\nname = \"{name}\"\n\
             version = \"0.1.0\"\nlanting = \"0.4.0\"\ndescription = {{ en = \"A pack.\" }}\n",
            "a".repeat(64)
        );
        for mount in mounts {
            text.push_str(&format!("\n[[manifest.mounts]]\npath = \"{mount}\"\n"));
        }
        text
    }

    #[test]
    fn packs_are_listed_and_a_bad_record_or_missing_mount_flagged() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("etc/lanting/packs");
        std::fs::create_dir_all(&dir).unwrap();
        for (path, mode) in [
            ("opt", 0o755),
            ("opt/lanting", 0o755),
            ("opt/lanting/node", 0o755),
            ("opt/lanting/open", 0o777),
            ("etc/lanting/packs", 0o755),
        ] {
            let path = root.path().join(path);
            std::fs::create_dir_all(&path).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        let write = |name: &str, text: &str| {
            let path = dir.join(format!("{name}.toml"));
            std::fs::write(&path, text).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        };
        let owner = std::fs::metadata(&dir).unwrap().uid();
        let lines = |owner: u32| {
            packs_lines(
                lanting_core::pack::read_registry(&dir, owner),
                root.path(),
                owner,
            )
        };

        let none = lines(owner);
        assert!(matches!(none[..], [(Verdict::Ok, _)]), "{none:?}");
        assert_eq!(none[0].1, "none installed");

        write("browser", &pack_record("browser", &["/opt/lanting/node"]));
        write("video", &pack_record("video", &["/opt/lanting/ffmpeg"]));
        write("semantic", "format = 1\n");
        write("shared", &pack_record("shared", &["/opt/lanting/open"]));
        let found = lines(owner);
        let shown: Vec<_> = found
            .iter()
            .map(|(v, msg)| (matches!(v, Verdict::Ok), msg.as_str()))
            .collect();
        assert_eq!(shown.len(), 4, "{shown:?}");
        assert_eq!(shown[0], (true, "installed: browser 0.1.0 (unsigned)"));
        assert!(
            !shown[1].0 && shown[1].1.contains("semantic.toml"),
            "{shown:?}"
        );
        // Others may write in it: not something installing again mends.
        assert!(
            !shown[2].0
                && shown[2].1.contains("may be written by others")
                && shown[2].1.contains("check where the link points")
                && !shown[2].1.contains("install the pack again"),
            "{shown:?}"
        );
        assert!(
            !shown[3].0
                && shown[3].1.contains("/opt/lanting/ffmpeg does not exist")
                && shown[3].1.contains("lanting pack install video"),
            "{shown:?}"
        );

        let others = lines(owner.wrapping_add(1));
        assert!(matches!(others[..], [(Verdict::Warn, _)]), "{others:?}");
    }
}
