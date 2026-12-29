//! Capability packs (issue #520): `pack.toml`, the manifest each pack
//! ships, and the record `lanting pack install` keeps of a pack it
//! installed. The types and their checks are here, and the reading of the
//! records and of what their mounts resolve to, which the gateway and
//! `lanting doctor` share: reading a pack, running its installer and
//! applying its manifest are the CLI's and the gateway's, which know no
//! pack by name.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::Language;
use crate::policy::McpServerConfig;

/// The manifest's name, at the top of a pack.
pub const MANIFEST_FILE: &str = "pack.toml";

/// Where the records of installed packs are, `<name>.toml` each.
pub const REGISTRY_DIR: &str = "/etc/lanting/packs";

/// Where installed packs are kept, unpacked, `<name>/` each, owned by root
/// and written only by `lanting pack`: the files of the archive the
/// record's `sha256` is of. Skills are copied into workspaces from here,
/// and `lanting pack remove` runs the uninstaller from here before it
/// deletes the directory; `update` replaces it.
pub const FILES_DIR: &str = "/var/lib/lanting/packs";

/// The file in [`FILES_DIR`] the lock of `lanting pack` is taken on: held
/// by a run of it while it changes packs, and, shared, by the gateway while
/// it reads a pack's record and files, so that it never reads the files of
/// one version with the record of another.
pub const LOCK_FILE: &str = ".lanting-pack.flock";

/// Where packs install what agents run.
pub const OPT_ROOT: &str = "/opt/lanting";

/// Where packs install MCP servers and their data. Agents see `/usr`
/// read-only already, so this needs no mount.
pub const SHARE_ROOT: &str = "/usr/share/lanting";

/// The directories a pack's mounts may be below.
///
/// The checks here are of the strings only, and a mount may be a symbolic
/// link (the video pack's `/opt/lanting/ffmpeg` and `/opt/lanting/watch`
/// are). Whoever mounts one canonicalizes it first and checks again that
/// what it resolves to is below one of these, refusing it otherwise.
pub const MOUNT_ROOTS: [&str; 2] = [OPT_ROOT, SHARE_ROOT];

/// Environment variables a pack's MCP server may not set, by prefix,
/// compared without regard to case: the dynamic loader's, and Lanting's
/// own, which the runtime sets.
pub const REFUSED_ENV_PREFIXES: [&str; 3] = ["LD_", "DYLD_", "LANTING_"];

/// Environment variables a pack's MCP server may not set, compared without
/// regard to case: each makes a program, or an interpreter it starts, load
/// code from where the variable says.
pub const REFUSED_ENV_KEYS: [&str; 17] = [
    "PATH",
    "HOME",
    "ENV",
    "BASH_ENV",
    "GCONV_PATH",
    "GLIBC_TUNABLES",
    "PYTHONPATH",
    "PYTHONHOME",
    "PYTHONSTARTUP",
    "PYTHONUSERBASE",
    "NODE_OPTIONS",
    "NODE_PATH",
    "PERL5LIB",
    "PERL5OPT",
    "PERLLIB",
    "RUBYOPT",
    "RUBYLIB",
];

/// The paths a pack may put a tmpfs on: shared memory, which Chromium's
/// renderers need.
pub const TMPFS_PATHS: [&str; 1] = ["/dev/shm"];

/// The largest tmpfs a pack may ask for, in MB. Its pages count against
/// the agent's memory.
pub const MAX_TMPFS_MB: u64 = 2048;

/// The largest `memory_mb` a pack may ask for: 1 TiB.
pub const MAX_MEMORY_MB: u64 = 1024 * 1024;

/// The largest `pids_max` a pack may ask for: Linux's own most.
pub const MAX_PIDS: u32 = 4 * 1024 * 1024;

/// Bytes of a manifest, at most.
pub const MAX_MANIFEST_BYTES: usize = 64 * 1024;

/// Bytes of a name (of a pack, a setting or an MCP server), at most.
pub const MAX_NAME_BYTES: usize = 64;

/// Bytes of a path, at most.
pub const MAX_PATH_BYTES: usize = 1024;

/// Mounts, tmpfs mounts, skills, settings or MCP servers of one pack, each
/// at most.
pub const MAX_ENTRIES: usize = 32;

/// Characters of a description, in each language, at most.
pub const MAX_DESCRIPTION_CHARS: usize = 500;

/// Bytes of a string setting's value, at most.
pub const MAX_SETTING_TEXT_BYTES: usize = 256;

/// The format of [`InstalledPack`].
pub const RECORD_FORMAT: u32 = 1;

/// The fields of [`McpServerConfig`] as a policy spells them. It does not
/// refuse a key it does not know, which a manifest does.
const MCP_SERVER_KEYS: [&str; 12] = [
    "binary",
    "args",
    "env",
    "extra_paths_rw",
    "extra_paths_ro",
    "timeout_seconds",
    "enabled",
    "url",
    "transport",
    "headers",
    "auth",
    "chats",
];

/// This Lanting's version.
const LANTING_VERSION: &str = env!("CARGO_PKG_VERSION");

/// `pack.toml`. A key it does not name is refused, and so is `seccomp`: a
/// pack never relaxes the syscall blocklist.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackManifest {
    /// Lowercase letters, digits and `-`, starting with a letter: the name
    /// `lanting pack` takes, and its record's file name.
    pub name: String,
    /// The pack's version, `major.minor.patch`; its release is tagged
    /// `v<version>`.
    pub version: String,
    /// The Lanting the pack needs at least, `major.minor.patch`.
    pub lanting: String,
    /// Run as root, from the unpacked pack, to install and to update. A
    /// path in the pack.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installer: Option<String>,
    /// Run as root, from the unpacked pack, by `lanting pack remove`. A
    /// path in the pack.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uninstaller: Option<String>,
    /// Skills placed in the workspace of an agent the pack is enabled for:
    /// paths in the pack, each a `SKILL.md` or a directory holding one.
    /// Whoever copies them, as root, from the pack's [`FILES_DIR`] into a
    /// workspace refuses a symbolic link anywhere in them (and anything
    /// but directories and regular files), and never follows one in the
    /// workspace it writes into.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<String>,
    /// Whether the pack's tools need the network from the agent's sandbox,
    /// as a browser does. It grants nothing: network access stays the
    /// agent owner's choice, within their role, and enabling the pack only
    /// says when the agent has none.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub network: bool,
    /// What the packs page says the pack is.
    pub description: Description,
    /// The limits an agent the pack is enabled for needs at least.
    #[serde(default, skip_serializing_if = "PackLimits::is_empty")]
    pub limits: PackLimits,
    /// Bound read-only into every agent's sandbox, at the same path, as
    /// `[[extra_mounts]]` are, once canonicalized and checked again (see
    /// [`MOUNT_ROOTS`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mounts: Vec<PackMount>,
    /// Mounted in every agent's sandbox, as `[[tmpfs_mounts]]` are. Those
    /// of all installed packs and of `config.toml` are merged by path, one
    /// mount for each, of the largest size asked for.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tmpfs: Vec<PackTmpfs>,
    /// The operator's settings of the pack, for all agents.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub settings: Vec<PackSetting>,
    /// MCP servers an agent the pack is enabled for gets while it is, as a
    /// policy's `mcp_servers` are written: added to the agent's policy each
    /// time it is resolved, from the manifest installed then, never written
    /// in the agent's own settings. Each runs a binary the pack installs
    /// under `/usr/share/lanting/mcp-servers`, with no `secret:` value in
    /// its `env` and none of the variables of [`REFUSED_ENV_PREFIXES`] and
    /// [`REFUSED_ENV_KEYS`].
    ///
    /// `chats = true` is allowed but grants nothing: the owner's chats
    /// remain the agent owner's own switch, in the agent's own settings and
    /// never a role's. Such a server runs with `chats` off unless the
    /// agent's own settings have an entry of its name with them on;
    /// [`Self::wants_chats`] says which servers would like it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
}

/// A text in English, and in Chinese where there is one.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Description {
    pub en: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub zh: String,
}

/// The least an agent needs of each limit; one left out is not raised.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackLimits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mb: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pids_max: Option<u32>,
}

/// A directory the pack installs, below `/opt/lanting` or
/// `/usr/share/lanting`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackMount {
    pub path: String,
    /// `ro`, the only mode a pack's mount has: its files are the same for
    /// every agent, and no agent changes them.
    #[serde(default = "read_only")]
    pub mode: String,
}

fn read_only() -> String {
    "ro".into()
}

/// A tmpfs at one of [`TMPFS_PATHS`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackTmpfs {
    pub path: String,
    pub size_mb: u64,
}

/// One setting: a `name=value` line of a file the pack's tools read, in
/// one of its mounts, which the operator edits on the packs page. `file`
/// is checked as a string only: whoever writes it resolves no symbolic
/// link on the way (opening each directory and the file with
/// `O_NOFOLLOW`), and writes a new file beside it and renames it over.
///
/// The file is one `name=value` per line, the name and the value trimmed;
/// blank lines and lines starting with `#` are kept as they are, and a
/// line whose name has a space in it (`export name=value`) sets nothing.
/// It is not a shell file: a pack's tools read it line by line and must
/// never `source` it, as a value is taken as it is, quotes and `$` too.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackSetting {
    /// Lowercase letters, digits and `_`, starting with a letter.
    pub name: String,
    pub file: String,
    #[serde(rename = "type")]
    pub kind: SettingKind,
    /// What the pack's tools take when the file does not set it.
    pub default: SettingValue,
    /// For an `int`, the least value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<i64>,
    /// For an `int`, the most.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<i64>,
    pub description: Description,
}

/// What a setting holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingKind {
    Int,
    /// `true` or `false`.
    Bool,
    /// One line of printable text, with no space at its start or end.
    #[serde(rename = "string")]
    Text,
}

/// A setting's value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SettingValue {
    Bool(bool),
    Int(i64),
    Text(String),
}

impl SettingKind {
    fn word(self) -> &'static str {
        match self {
            Self::Int => "whole number",
            Self::Bool => "true or false",
            Self::Text => "line of text",
        }
    }
}

fn invalid(why: impl Into<String>) -> crate::Error {
    crate::Error::InvalidPack(why.into())
}

impl Description {
    /// The text in `language`, English where it has none.
    #[must_use]
    pub fn of(&self, language: Language) -> &str {
        match language {
            Language::Chinese if !self.zh.is_empty() => &self.zh,
            _ => &self.en,
        }
    }

    fn check(&self, what: &str) -> crate::Result<()> {
        let fits = |text: &str| {
            text.chars().count() <= MAX_DESCRIPTION_CHARS && !text.chars().any(char::is_control)
        };
        if self.en.trim().is_empty() {
            return Err(invalid(format!("{what}: `en` is empty")));
        }
        if !fits(&self.en) || !fits(&self.zh) {
            return Err(invalid(format!(
                "{what}: one line of at most {MAX_DESCRIPTION_CHARS} characters in each language"
            )));
        }
        Ok(())
    }
}

impl PackLimits {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.memory_mb.is_none() && self.pids_max.is_none()
    }
}

impl PackSetting {
    /// Whether the setting may hold `value`: of its type, within `min` and
    /// `max` for an `int`, one printable line of at most
    /// [`MAX_SETTING_TEXT_BYTES`] for a `string` (no line break, NUL or
    /// other control character), with no space at its start or end, which
    /// the file's reader trims.
    pub fn accepts(&self, value: &SettingValue) -> Result<(), String> {
        let name = &self.name;
        match (self.kind, value) {
            (SettingKind::Int, SettingValue::Int(n)) => {
                let low = self.min.is_some_and(|min| *n < min);
                let high = self.max.is_some_and(|max| *n > max);
                if low || high {
                    let range = match (self.min, self.max) {
                        (Some(min), Some(max)) => format!("from {min} to {max}"),
                        (Some(min), None) => format!("{min} or more"),
                        (None, Some(max)) => format!("{max} or less"),
                        (None, None) => String::new(),
                    };
                    return Err(format!("{name} is {range}, not {n}"));
                }
                Ok(())
            }
            (SettingKind::Bool, SettingValue::Bool(_)) => Ok(()),
            (SettingKind::Text, SettingValue::Text(text)) => {
                if text.len() > MAX_SETTING_TEXT_BYTES || text.chars().any(char::is_control) {
                    return Err(format!(
                        "{name} is one line of at most {MAX_SETTING_TEXT_BYTES} bytes"
                    ));
                }
                if text.trim() != text {
                    return Err(format!(
                        "{name} has no space at its start or end: the file's reader trims them"
                    ));
                }
                Ok(())
            }
            (kind, _) => Err(format!("{name} takes a {}", kind.word())),
        }
    }
}

/// `major.minor.patch` of ASCII digits, without leading zeros, a leading
/// `v`, spaces, a pre-release or build: what `lanting pack update`
/// compares.
fn plain_version(text: &str) -> Option<(u64, u64, u64)> {
    let parts: Vec<&str> = text.split('.').collect();
    let plain = parts.len() == 3
        && parts.iter().all(|part| {
            !part.is_empty()
                && part.bytes().all(|b| b.is_ascii_digit())
                && (*part == "0" || !part.starts_with('0'))
        });
    if plain {
        crate::release::parse_version(text)
    } else {
        None
    }
}

/// Lowercase letters, digits and `-`, starting with a letter, with no
/// `-` at the end or twice in a row.
fn pack_name(name: &str) -> bool {
    name.len() <= MAX_NAME_BYTES
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && !name.ends_with('-')
        && !name.contains("--")
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Lowercase letters, digits and `_`, starting with a letter.
fn setting_name(name: &str) -> bool {
    name.len() <= MAX_NAME_BYTES
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// Lowercase letters, digits, `-` and `_`, starting with a letter or
/// digit, without `__`, which separates the server from the tool in a
/// tool's name (`mcp__<server>__<tool>`).
fn server_name(name: &str) -> bool {
    name.len() <= MAX_NAME_BYTES
        && name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && !name.contains("__")
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

/// A relative path of names of letters, digits, `.`, `_`, `+` and `-`,
/// none of them `.` or `..`, with no empty one (so no `/` at either end
/// or twice). Commas, colons and spaces are kept out: the spawner hands
/// mounts to the sandbox as `path:mode,path:mode`.
fn clean(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= MAX_PATH_BYTES
        && path.split('/').all(|name| {
            !name.is_empty()
                && name != "."
                && name != ".."
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
        })
}

/// Whether `path` is a clean absolute path strictly below `dir`.
fn below(path: &str, dir: &str) -> bool {
    path.len() <= MAX_PATH_BYTES
        && path
            .strip_prefix(dir)
            .and_then(|rest| rest.strip_prefix('/'))
            .is_some_and(clean)
}

/// Whether `path` is `dir` or below it.
fn within(path: &str, dir: &str) -> bool {
    path == dir || below(path, dir)
}

fn count(what: &str, n: usize) -> crate::Result<()> {
    if n > MAX_ENTRIES {
        return Err(invalid(format!("{what}: more than {MAX_ENTRIES}")));
    }
    Ok(())
}

/// What deserialising cannot say: no `seccomp`, and no key an MCP server
/// does not have, which may be one a newer Lanting knows.
fn check_table(table: &toml::Table) -> crate::Result<()> {
    if table.contains_key("seccomp") {
        return Err(invalid(
            "`seccomp`: a pack never relaxes the syscall blocklist; agents keep all of it \
             whatever packs are installed",
        ));
    }
    if let Some(toml::Value::Table(servers)) = table.get("mcp_servers") {
        for (server, entry) in servers {
            if let toml::Value::Table(entry) = entry {
                if let Some(key) = entry
                    .keys()
                    .find(|key| !MCP_SERVER_KEYS.contains(&key.as_str()))
                {
                    return Err(read_error(
                        table,
                        &format!("mcp_servers.{server}: unknown field `{key}`"),
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Why an MCP server's environment variable `key` is refused, if it is.
fn refused_env(key: &str) -> Option<&'static str> {
    let upper = key.to_ascii_uppercase();
    let shaped = key
        .bytes()
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && key.len() <= MAX_NAME_BYTES
        && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    if !shaped {
        Some("is not a name of letters, digits and '_'")
    } else if upper.starts_with("LANTING_") {
        Some("is Lanting's to set")
    } else if REFUSED_ENV_PREFIXES.iter().any(|p| upper.starts_with(p))
        || REFUSED_ENV_KEYS.contains(&upper.as_str())
    {
        Some("would make the server load code from where it says")
    } else {
        None
    }
}

/// A manifest that did not read, and what it says it needs where that is
/// a newer Lanting, whose manifests may have keys this one does not know.
fn read_error(table: &toml::Table, error: &str) -> crate::Error {
    let wanted = table
        .get("lanting")
        .and_then(toml::Value::as_str)
        .filter(|wanted| crate::release::newer(wanted, LANTING_VERSION));
    match wanted {
        Some(wanted) => invalid(format!(
            "{MANIFEST_FILE} is for Lanting {wanted} or later, and this is {LANTING_VERSION}: \
             update Lanting first ({error})"
        )),
        None => invalid(format!("{MANIFEST_FILE}: {error}")),
    }
}

impl PackManifest {
    /// Reads and checks `pack.toml`.
    pub fn parse(text: &str) -> crate::Result<Self> {
        if text.len() > MAX_MANIFEST_BYTES {
            return Err(invalid(format!(
                "{MANIFEST_FILE} is larger than {} KiB",
                MAX_MANIFEST_BYTES / 1024
            )));
        }
        let table: toml::Table = toml::from_str(text)
            .map_err(|e| invalid(format!("{MANIFEST_FILE} is not TOML: {e}")))?;
        check_table(&table)?;
        let manifest: Self =
            toml::from_str(text).map_err(|e| read_error(&table, &e.to_string()))?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// The manifest as TOML.
    pub fn text(&self) -> crate::Result<String> {
        toml::to_string(self).map_err(|e| invalid(e.to_string()))
    }

    /// Whether the pack runs on Lanting `version`.
    #[must_use]
    pub fn runs_on(&self, version: &str) -> bool {
        match (
            plain_version(&self.lanting),
            crate::release::parse_version(version),
        ) {
            (Some(wanted), Some(version)) => version >= wanted,
            _ => false,
        }
    }

    /// Whether one of the pack's MCP servers asks for the owner's chats
    /// (`chats = true`). It grants nothing: such a server runs for an agent
    /// with `chats` off unless the agent's own settings have an entry of its
    /// name with them on, which only its owner writes.
    #[must_use]
    pub fn wants_chats(&self) -> bool {
        self.mcp_servers.values().any(|server| server.chats)
    }

    /// Whether agents see `path`: below `/usr/share/lanting`, or in one of
    /// the pack's mounts.
    fn seen_by_agents(&self, path: &str) -> bool {
        below(path, SHARE_ROOT) || self.mounts.iter().any(|m| within(path, &m.path))
    }

    /// Checks that deserialising cannot express; [`Self::parse`] runs it.
    pub fn validate(&self) -> crate::Result<()> {
        if !pack_name(&self.name) {
            return Err(invalid(format!(
                "name {:?}: lowercase letters, digits and '-', starting with a letter, \
                 at most {MAX_NAME_BYTES} bytes",
                self.name
            )));
        }
        for (what, version) in [("version", &self.version), ("lanting", &self.lanting)] {
            if plain_version(version).is_none() {
                return Err(invalid(format!(
                    "{what} {version:?} is not a version such as 1.2.0"
                )));
            }
        }
        self.description.check("description")?;
        for (what, path) in [
            ("installer", &self.installer),
            ("uninstaller", &self.uninstaller),
        ] {
            if let Some(path) = path {
                if !clean(path) {
                    return Err(invalid(format!(
                        "{what} {path:?} is not a path in the pack"
                    )));
                }
            }
        }
        self.check_skills()?;
        self.check_limits()?;
        self.check_mounts()?;
        self.check_settings()?;
        self.check_mcp_servers()
    }

    fn check_skills(&self) -> crate::Result<()> {
        count("skills", self.skills.len())?;
        let mut seen = BTreeSet::new();
        for skill in &self.skills {
            if !clean(skill) {
                return Err(invalid(format!(
                    "skills: {skill:?} is not a path in the pack"
                )));
            }
            if !seen.insert(skill) {
                return Err(invalid(format!("skills: {skill:?} twice")));
            }
        }
        Ok(())
    }

    fn check_limits(&self) -> crate::Result<()> {
        if let Some(mb) = self.limits.memory_mb {
            if mb == 0 || mb > MAX_MEMORY_MB {
                return Err(invalid(format!(
                    "limits.memory_mb: from 1 to {MAX_MEMORY_MB}, not {mb}"
                )));
            }
        }
        if let Some(pids) = self.limits.pids_max {
            if pids == 0 || pids > MAX_PIDS {
                return Err(invalid(format!(
                    "limits.pids_max: from 1 to {MAX_PIDS}, not {pids}"
                )));
            }
        }
        Ok(())
    }

    fn check_mounts(&self) -> crate::Result<()> {
        count("mounts", self.mounts.len())?;
        let mut seen = BTreeSet::new();
        for mount in &self.mounts {
            let path = &mount.path;
            if !MOUNT_ROOTS.iter().any(|root| below(path, root)) {
                return Err(invalid(format!(
                    "mounts: {path:?} is not a directory below {OPT_ROOT} or {SHARE_ROOT} \
                     (names of letters, digits, '.', '_', '+' and '-')"
                )));
            }
            if mount.mode != "ro" {
                return Err(invalid(format!(
                    "mounts: {path} is mode {:?}; a pack's mounts are read-only (\"ro\"), \
                     the same files for every agent",
                    mount.mode
                )));
            }
            if !seen.insert(path) {
                return Err(invalid(format!("mounts: {path} twice")));
            }
        }
        count("tmpfs", self.tmpfs.len())?;
        let mut seen = BTreeSet::new();
        for tmpfs in &self.tmpfs {
            let path = &tmpfs.path;
            if !TMPFS_PATHS.contains(&path.as_str()) {
                return Err(invalid(format!(
                    "tmpfs: {path:?}; a pack's tmpfs is one of {}",
                    TMPFS_PATHS.join(", ")
                )));
            }
            if tmpfs.size_mb == 0 || tmpfs.size_mb > MAX_TMPFS_MB {
                return Err(invalid(format!(
                    "tmpfs: {path} size_mb from 1 to {MAX_TMPFS_MB}, not {}",
                    tmpfs.size_mb
                )));
            }
            if let Some(memory) = self.limits.memory_mb {
                if tmpfs.size_mb > memory {
                    return Err(invalid(format!(
                        "tmpfs: {path} size_mb {} is above limits.memory_mb {memory}, which \
                         its pages count against",
                        tmpfs.size_mb
                    )));
                }
            }
            if !seen.insert(path) {
                return Err(invalid(format!("tmpfs: {path} twice")));
            }
        }
        Ok(())
    }

    fn check_settings(&self) -> crate::Result<()> {
        count("settings", self.settings.len())?;
        let mut seen = BTreeSet::new();
        for setting in &self.settings {
            let name = &setting.name;
            if !setting_name(name) {
                return Err(invalid(format!(
                    "settings: {name:?} is not a name of lowercase letters, digits and '_', \
                     starting with a letter, at most {MAX_NAME_BYTES} bytes"
                )));
            }
            if !seen.insert(name) {
                return Err(invalid(format!("settings: {name} twice")));
            }
            if !self.mounts.iter().any(|m| below(&setting.file, &m.path)) {
                return Err(invalid(format!(
                    "settings.{name}: file {:?} is not in one of the pack's mounts, \
                     where agents read it and the gateway writes it",
                    setting.file
                )));
            }
            if setting.kind != SettingKind::Int && (setting.min.is_some() || setting.max.is_some())
            {
                return Err(invalid(format!(
                    "settings.{name}: min and max are for an int"
                )));
            }
            if let (Some(min), Some(max)) = (setting.min, setting.max) {
                if min > max {
                    return Err(invalid(format!(
                        "settings.{name}: min {min} is above max {max}"
                    )));
                }
            }
            setting
                .accepts(&setting.default)
                .map_err(|why| invalid(format!("settings.{name}: default: {why}")))?;
            setting
                .description
                .check(&format!("settings.{name}.description"))?;
        }
        Ok(())
    }

    fn check_mcp_servers(&self) -> crate::Result<()> {
        count("mcp_servers", self.mcp_servers.len())?;
        for (server, config) in &self.mcp_servers {
            let fail = |why: String| Err(invalid(format!("mcp_servers.{server}: {why}")));
            if !server_name(server) {
                return fail(format!(
                    "a name of lowercase letters, digits, '-' and '_', without \"__\", \
                     at most {MAX_NAME_BYTES} bytes"
                ));
            }
            if config.is_remote() {
                return fail(
                    "a pack's MCP server runs a binary the pack installs; a remote server \
                     (`url`) is for the agent's owner to add"
                        .into(),
                );
            }
            if !clean(&config.binary) || config.binary.contains('/') {
                return fail(format!(
                    "binary {:?} is not the name of a file in {SHARE_ROOT}/mcp-servers",
                    config.binary
                ));
            }
            if !config.extra_paths_rw.is_empty() {
                return fail(
                    "extra_paths_rw: a pack's MCP server writes only where the agent does".into(),
                );
            }
            for path in &config.extra_paths_ro {
                if !path.to_str().is_some_and(|p| self.seen_by_agents(p)) {
                    return fail(format!(
                        "extra_paths_ro {path:?} is not below {SHARE_ROOT} or in one of the \
                         pack's mounts"
                    ));
                }
            }
            if !config.enabled {
                return fail("enabled = false: leave the server out instead".into());
            }
            if config.timeout_seconds == 0 {
                return fail("timeout_seconds is 0".into());
            }
            let mut env: Vec<_> = config.env.iter().collect();
            env.sort_unstable();
            for (key, value) in env {
                if let Some(why) = refused_env(key) {
                    return fail(format!("env {key:?} {why}"));
                }
                if value.starts_with("secret:") {
                    return fail(format!(
                        "env {key}: a secret (`secret:...`) is the agent owner's to give, \
                         in the agent's own settings"
                    ));
                }
            }
            config
                .validate(server)
                .map_err(|e| invalid(e.to_string()))?;
        }
        Ok(())
    }
}

/// Where a pack came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PackSource {
    /// A release on GitHub: `repository` is `owner/name`, `tag` is
    /// `v<version>`.
    Release { repository: String, tag: String },
    /// A file the person brought, by its absolute path when installed.
    File { path: String },
}

/// What was made of the pack's signature.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Signature {
    /// Verified with the minisign key of this id (16 hex digits), one that
    /// Lanting ships.
    Verified { key_id: String },
    /// Installed without a signature, as the person asked.
    Unsigned,
}

/// The record of an installed pack, `/etc/lanting/packs/<name>.toml`:
/// written by `lanting pack install` and `update`, read by the gateway.
/// The pack's files are in [`files_path`] of its name.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstalledPack {
    /// [`RECORD_FORMAT`].
    pub format: u32,
    /// SHA-256 of the archive installed, in lowercase hex.
    pub sha256: String,
    pub installed_at: DateTime<Utc>,
    /// Who installed it: the user `lanting pack` ran for (`SUDO_USER`,
    /// else the user it ran as).
    pub installed_by: String,
    pub source: PackSource,
    pub signature: Signature,
    /// The manifest's mounts that were not there before the pack was first
    /// installed: the ones its removal may delete, and then only those no
    /// other installed pack declares ([`Self::removable_mounts`]). A mount
    /// that was there already, such as one installed by hand before packs
    /// had manifests, is left where it is.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owned_mounts: Vec<String>,
    pub manifest: PackManifest,
}

/// Where the record of the pack `name` is; `None` for a name no pack has.
#[must_use]
pub fn record_path(name: &str) -> Option<PathBuf> {
    pack_name(name).then(|| PathBuf::from(REGISTRY_DIR).join(format!("{name}.toml")))
}

/// Whether the mounts at the absolute paths `a` and `b` share files: one is
/// the other, or within it, by whole names (`/opt/lanting/node` is within
/// `/opt/lanting`, not `/opt/lanting/nodejs` within `/opt/lanting/node`).
#[must_use]
pub fn shared(a: &str, b: &str) -> bool {
    Path::new(a).starts_with(b) || Path::new(b).starts_with(a)
}

/// Where the files of the pack `name` are kept (see [`FILES_DIR`]); `None`
/// for a name no pack has.
#[must_use]
pub fn files_path(name: &str) -> Option<PathBuf> {
    pack_name(name).then(|| PathBuf::from(FILES_DIR).join(name))
}

impl InstalledPack {
    /// Reads and checks a record.
    pub fn parse(text: &str) -> crate::Result<Self> {
        let table: toml::Table =
            toml::from_str(text).map_err(|e| invalid(format!("pack record is not TOML: {e}")))?;
        let format = table.get("format").and_then(toml::Value::as_integer);
        if format != Some(i64::from(RECORD_FORMAT)) {
            return Err(invalid(format!(
                "pack record of format {}; this Lanting reads format {RECORD_FORMAT}",
                format.map_or_else(|| "none".to_string(), |f| f.to_string())
            )));
        }
        if let Some(toml::Value::Table(manifest)) = table.get("manifest") {
            check_table(manifest)?;
        }
        let record: Self =
            toml::from_str(text).map_err(|e| invalid(format!("pack record: {e}")))?;
        record.validate()?;
        Ok(record)
    }

    /// The record as TOML.
    pub fn text(&self) -> crate::Result<String> {
        toml::to_string(self).map_err(|e| invalid(e.to_string()))
    }

    /// The mounts removing this pack may delete: those it owns that no
    /// mount of `others`, the other installed packs, shares ([`shared`]):
    /// the same, one within it, or one it is within.
    #[must_use]
    pub fn removable_mounts<'a>(&'a self, others: &[InstalledPack]) -> Vec<&'a str> {
        self.owned_mounts
            .iter()
            .filter(|path| {
                !others.iter().any(|other| {
                    other.manifest.name != self.manifest.name
                        && other.manifest.mounts.iter().any(|m| shared(&m.path, path))
                })
            })
            .map(String::as_str)
            .collect()
    }

    /// Checks that deserialising cannot express; [`Self::parse`] runs it.
    pub fn validate(&self) -> crate::Result<()> {
        if self.format != RECORD_FORMAT {
            return Err(invalid(format!(
                "pack record of format {}; this Lanting reads format {RECORD_FORMAT}",
                self.format
            )));
        }
        self.manifest.validate()?;
        let mut seen = BTreeSet::new();
        for path in &self.owned_mounts {
            if !self.manifest.mounts.iter().any(|m| m.path == *path) {
                return Err(invalid(format!(
                    "owned_mounts: {path:?} is not one of the manifest's mounts"
                )));
            }
            if !seen.insert(path) {
                return Err(invalid(format!("owned_mounts: {path} twice")));
            }
        }
        let hex = |text: &str, len: usize| {
            text.len() == len && text.bytes().all(|b| b.is_ascii_hexdigit())
        };
        if !hex(&self.sha256, 64) || self.sha256.bytes().any(|b| b.is_ascii_uppercase()) {
            return Err(invalid(format!(
                "sha256 {:?} is not 64 lowercase hex digits",
                self.sha256
            )));
        }
        let line = |text: &str, most: usize| {
            !text.trim().is_empty() && text.len() <= most && !text.chars().any(char::is_control)
        };
        if !line(&self.installed_by, 256) {
            return Err(invalid(format!(
                "installed_by {:?} is not a user",
                self.installed_by
            )));
        }
        match &self.source {
            PackSource::Release { repository, tag } => {
                let repo = repository.split_once('/').is_some_and(|(owner, name)| {
                    [owner, name].iter().all(|part| {
                        !part.is_empty()
                            && part.len() <= 100
                            && part
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                    })
                });
                if !repo {
                    return Err(invalid(format!(
                        "source.repository {repository:?} is not owner/name"
                    )));
                }
                if *tag != format!("v{}", self.manifest.version) {
                    return Err(invalid(format!(
                        "source.tag {tag:?} is not v{}, the manifest's version",
                        self.manifest.version
                    )));
                }
            }
            PackSource::File { path } => {
                if !path.starts_with('/') || !line(path, 4096) {
                    return Err(invalid(format!(
                        "source.path {path:?} is not an absolute path"
                    )));
                }
            }
        }
        if let Signature::Verified { key_id } = &self.signature {
            if !hex(key_id, 16) {
                return Err(invalid(format!(
                    "signature.key_id {key_id:?} is not 16 hex digits"
                )));
            }
        }
        Ok(())
    }
}

/// Bytes of a record, at most: its manifest and the fields around it.
pub const MAX_RECORD_BYTES: u64 = 2 * MAX_MANIFEST_BYTES as u64;

/// A record in the registry, and what reading it gave.
#[derive(Debug)]
pub struct RecordFile {
    pub path: PathBuf,
    pub read: crate::Result<InstalledPack>,
}

/// The name of the pack whose record `file_name` would be: `<name>.toml`
/// of a name a pack may have. Other files (an editor's or an installer's
/// files beside the records) are not records.
#[must_use]
pub fn record_name(file_name: &str) -> Option<&str> {
    file_name
        .strip_suffix(".toml")
        .filter(|name| pack_name(name))
}

/// Reads the records in `dir` ([`REGISTRY_DIR`] on a host): every
/// `<name>.toml` that is a regular file (not a symbolic link) owned by
/// `owner` (root on a host) and writable by no one else, holding a record
/// that checks, of the pack its file is named for. A file that is not is
/// returned with why; no directory is no pack installed. The directory
/// itself must be owned by `owner` and writable by no one else, or none
/// of its records is read: anyone who could write in it could replace one.
#[cfg(unix)]
pub fn read_registry(dir: &std::path::Path, owner: u32) -> std::io::Result<Vec<RecordFile>> {
    use std::os::unix::fs::MetadataExt as _;

    let meta = match std::fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    if !meta.is_dir() || meta.uid() != owner || meta.mode() & 0o022 != 0 {
        return Err(std::io::Error::other(format!(
            "{} is not a directory owned by uid {owner} that no one else may write in",
            dir.display()
        )));
    }
    let mut records = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str().and_then(record_name) else {
            continue;
        };
        let path = entry.path();
        let read = read_record(&path, name, owner);
        records.push(RecordFile { path, read });
    }
    records.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(records)
}

#[cfg(unix)]
fn read_record(path: &std::path::Path, name: &str, owner: u32) -> crate::Result<InstalledPack> {
    use std::io::Read as _;
    use std::os::unix::fs::MetadataExt as _;

    let shown = path.display();
    let io = |e: std::io::Error| invalid(format!("{shown}: {e}"));
    let link = std::fs::symlink_metadata(path).map_err(io)?;
    if !link.file_type().is_file() {
        return Err(invalid(format!("{shown} is not a regular file")));
    }
    let file = std::fs::File::open(path).map_err(io)?;
    let meta = file.metadata().map_err(io)?;
    // The file opened is the one looked at, not one put in its place since.
    if meta.dev() != link.dev() || meta.ino() != link.ino() {
        return Err(invalid(format!("{shown} changed while it was read")));
    }
    if meta.uid() != owner {
        return Err(invalid(format!(
            "{shown} is owned by uid {}, not {owner}",
            meta.uid()
        )));
    }
    if meta.mode() & 0o022 != 0 {
        return Err(invalid(format!(
            "{shown} may be written by others than its owner (mode {:o})",
            meta.mode() & 0o7777
        )));
    }
    let mut text = String::new();
    file.take(MAX_RECORD_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(io)?;
    if text.len() as u64 > MAX_RECORD_BYTES {
        return Err(invalid(format!(
            "{shown} is larger than {} KiB",
            MAX_RECORD_BYTES / 1024
        )));
    }
    let record = InstalledPack::parse(&text).map_err(|e| match e {
        crate::Error::InvalidPack(why) => invalid(format!("{shown}: {why}")),
        other => invalid(format!("{shown}: {other}")),
    })?;
    if record.manifest.name != name {
        return Err(invalid(format!(
            "{shown} is the record of the pack {:?}",
            record.manifest.name
        )));
    }
    Ok(record)
}

/// What the mount `path` of a manifest resolves to on the host whose `/`
/// is `root` (`/` itself on a host; a directory in tests): the directory
/// it is, once every symbolic link on the way is followed, checked again
/// to be below one of [`MOUNT_ROOTS`] (as they resolve themselves). Every
/// directory in which a part of the path, or of a link's target, is looked
/// up, and the one resolved, must be owned by `owner` (root on a host) and
/// writable by no one else: anyone else who could write in one could point
/// the mount anywhere. A mount that resolves elsewhere, to anything but a
/// directory, or through a directory someone else may write in is refused;
/// one that does not exist is too, with [`std::io::ErrorKind::NotFound`].
///
/// These are checks of the host as it is when they are made: the spawner
/// binds the path later and follows its links again. Only who may write
/// in those directories, `owner` alone once they pass, could change them
/// in between.
#[cfg(unix)]
pub fn resolve_mount(root: &std::path::Path, path: &str, owner: u32) -> std::io::Result<PathBuf> {
    let root = std::fs::canonicalize(root)?;
    let on_host = |path: &str| root.join(path.trim_start_matches('/'));
    let resolved = follow_links(&root, &on_host(path), owner)?;
    let below_a_root = MOUNT_ROOTS.iter().any(|mount_root| {
        let host_root = on_host(mount_root);
        let resolved_root = follow_links(&root, &host_root, owner).unwrap_or(host_root);
        resolved != resolved_root && resolved.starts_with(&resolved_root)
    });
    if !below_a_root || !resolved.starts_with(&root) {
        return Err(std::io::Error::other(format!(
            "{path} resolves to {}, which is not below {OPT_ROOT} or {SHARE_ROOT}",
            resolved.display()
        )));
    }
    if !std::fs::metadata(&resolved)?.is_dir() {
        return Err(std::io::Error::other(format!(
            "{path} resolves to {}, which is not a directory",
            resolved.display()
        )));
    }
    only_owner_writes(&resolved, owner).map_err(|why| {
        std::io::Error::other(format!(
            "{path} resolves to {}, and {why}",
            resolved.display()
        ))
    })?;
    Ok(resolved)
}

/// `path` with every symbolic link on the way followed, as `realpath`
/// does, refusing to look anything up in a directory someone but `owner`
/// may write in (but for those above `root`, which tests do not own).
#[cfg(unix)]
fn follow_links(
    root: &std::path::Path,
    path: &std::path::Path,
    owner: u32,
) -> std::io::Result<PathBuf> {
    use std::path::Component;
    const MAX_LINKS: usize = 40;

    /// The parts of `path` onto `pending`, the first last, as they are taken.
    fn push(pending: &mut Vec<PathBuf>, path: &std::path::Path) {
        let parts: Vec<PathBuf> = path
            .components()
            .map(|part| PathBuf::from(part.as_os_str()))
            .collect();
        pending.extend(parts.into_iter().rev());
    }

    let mut pending = Vec::new();
    push(&mut pending, path);
    let mut current = PathBuf::from("/");
    let mut links = 0;
    while let Some(part) = pending.pop() {
        match part.components().next() {
            Some(Component::RootDir) => current = PathBuf::from("/"),
            Some(Component::ParentDir) => {
                current.pop();
            }
            Some(Component::Normal(name)) => {
                let next = current.join(name);
                let above_root = current != root && root.starts_with(&current);
                if !above_root {
                    only_owner_writes(&current, owner).map_err(|why| {
                        std::io::Error::other(format!("{}: {why}", next.display()))
                    })?;
                }
                let with_path = |e: std::io::Error| {
                    std::io::Error::new(e.kind(), format!("{}: {e}", next.display()))
                };
                let meta = std::fs::symlink_metadata(&next).map_err(with_path)?;
                if !meta.file_type().is_symlink() {
                    // The kernel goes no further than a file.
                    if !pending.is_empty() && !meta.is_dir() {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::NotADirectory,
                            format!("{} is not a directory", next.display()),
                        ));
                    }
                    current = next;
                    continue;
                }
                links += 1;
                if links > MAX_LINKS {
                    return Err(std::io::Error::other(format!(
                        "{}: more than {MAX_LINKS} symbolic links",
                        path.display()
                    )));
                }
                push(&mut pending, &std::fs::read_link(&next).map_err(with_path)?);
            }
            Some(Component::CurDir | Component::Prefix(_)) | None => {}
        }
    }
    Ok(current)
}

/// Why `dir` may be written by someone but `owner`, if it may.
#[cfg(unix)]
fn only_owner_writes(dir: &std::path::Path, owner: u32) -> std::result::Result<(), String> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = std::fs::symlink_metadata(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if meta.uid() != owner {
        return Err(format!(
            "{} is owned by uid {}, not {owner}",
            dir.display(),
            meta.uid()
        ));
    }
    if meta.mode() & 0o022 != 0 {
        return Err(format!(
            "{} may be written by others than its owner (mode {:o})",
            dir.display(),
            meta.mode() & 0o7777
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;
    use crate::policy::{McpAuth, McpTransport};

    const BROWSER: &str = include_str!("../tests/fixtures/packs/browser.toml");
    const VIDEO: &str = include_str!("../tests/fixtures/packs/video.toml");
    const SEMANTIC: &str = include_str!("../tests/fixtures/packs/semantic.toml");

    /// A manifest of top-level keys only, so a test can add keys or tables
    /// after it.
    const MINIMAL: &str = "name = \"demo\"\nversion = \"0.1.0\"\nlanting = \"0.4.0\"\n\
                           description = { en = \"A demo.\" }\n";

    fn with(extra: &str) -> crate::Result<PackManifest> {
        PackManifest::parse(&format!("{MINIMAL}{extra}"))
    }

    fn refused(extra: &str, says: &str) {
        match with(extra) {
            Ok(_) => panic!("accepted: {extra}"),
            Err(e) => assert!(
                e.to_string().contains(says),
                "{extra:?} refused with {e}, not {says:?}"
            ),
        }
    }

    fn minimal() -> PackManifest {
        with("").expect("minimal")
    }

    #[test]
    fn the_browser_pack_reads() {
        let pack = PackManifest::parse(BROWSER).expect("browser");
        assert_eq!(pack.name, "browser");
        assert_eq!(pack.installer.as_deref(), Some("setup.sh"));
        assert_eq!(pack.skills, ["SKILL.md"]);
        assert_eq!(pack.limits.memory_mb, Some(1536));
        let mounts: Vec<_> = pack.mounts.iter().map(|m| m.path.as_str()).collect();
        assert_eq!(mounts, ["/opt/lanting/node", "/opt/lanting/playwright-cli"]);
        assert!(pack.mounts.iter().all(|m| m.mode == "ro"));
        assert_eq!(
            pack.tmpfs,
            [PackTmpfs {
                path: "/dev/shm".into(),
                size_mb: 1024
            }]
        );
        let idle = &pack.settings[1];
        assert_eq!(idle.name, "idle_minutes");
        assert_eq!(idle.kind, SettingKind::Int);
        assert_eq!(idle.default, SettingValue::Int(10));
        assert_eq!(idle.max, Some(35791));
        assert!(pack.mcp_servers.is_empty());
        assert!(pack.runs_on("0.4.0"));
        assert!(!pack.runs_on("0.3.9"));
        assert!(!pack.runs_on("garbage"));
    }

    #[test]
    fn the_video_pack_reads() {
        let pack = PackManifest::parse(VIDEO).expect("video");
        assert_eq!(pack.name, "video");
        assert_eq!(
            pack.limits,
            PackLimits {
                memory_mb: None,
                pids_max: Some(128)
            }
        );
        assert_eq!(pack.mounts.len(), 2);
        assert!(pack.tmpfs.is_empty() && pack.settings.is_empty());
    }

    #[test]
    fn the_semantic_pack_reads() {
        let pack = PackManifest::parse(SEMANTIC).expect("semantic");
        assert!(pack.mounts.is_empty() && pack.skills.is_empty());
        let chats = &pack.mcp_servers["semantic-chats"];
        assert_eq!(chats.binary, "lanting-semantic");
        assert_eq!(chats.args, ["chats"]);
        assert!(chats.chats && chats.enabled);
        assert!(!pack.mcp_servers["semantic-files"].chats);
        assert_eq!(pack.limits.pids_max, Some(128));
        assert!(pack.wants_chats());
        assert!(!PackManifest::parse(BROWSER).expect("browser").wants_chats());
    }

    #[test]
    fn a_manifest_written_reads_back_the_same() {
        for text in [BROWSER, VIDEO, SEMANTIC, MINIMAL] {
            let pack = PackManifest::parse(text).expect("parse");
            let written = pack.text().expect("text");
            let again = PackManifest::parse(&written).expect("parse again");
            assert_eq!(again.text().expect("text"), written);
        }
    }

    #[test]
    fn a_name_is_lowercase_letters_digits_and_dashes() {
        for good in ["browser", "pack-2", "a"] {
            let mut pack = minimal();
            pack.name = good.into();
            assert!(pack.validate().is_ok(), "{good}");
        }
        let long = "a".repeat(MAX_NAME_BYTES + 1);
        for bad in [
            "",
            "Browser",
            "2pack",
            "-pack",
            "pack-",
            "a--b",
            "a_b",
            "a.b",
            "a/b",
            long.as_str(),
        ] {
            let mut pack = minimal();
            pack.name = bad.into();
            let e = pack.validate().expect_err(bad).to_string();
            assert!(e.contains("name"), "{bad}: {e}");
        }
    }

    #[test]
    fn versions_are_major_minor_patch() {
        for bad in [
            "v0.1.0",
            "0.1",
            "0.1.0-rc1",
            "0.1.0+build",
            "01.1.0",
            "0.1.0.1",
            "",
            " 0.1.0",
            "0.1.0 ",
            "0.1.0\n",
            "+0.1.0",
            "0.+1.0",
            "0.-1.0",
            "0..1",
            "0.1.00",
            "0.1.٣",
        ] {
            let mut pack = minimal();
            pack.version = bad.into();
            assert!(pack.validate().is_err(), "version {bad}");
            let mut pack = minimal();
            pack.lanting = bad.into();
            assert!(pack.validate().is_err(), "lanting {bad}");
        }
        let mut pack = minimal();
        pack.version = "10.0.12".into();
        assert!(pack.validate().is_ok());
    }

    #[test]
    fn a_description_has_english_and_maybe_chinese() {
        let pack = minimal();
        assert_eq!(pack.description.of(Language::Chinese), "A demo.");
        let browser = PackManifest::parse(BROWSER).expect("browser");
        assert!(
            browser
                .description
                .of(Language::Chinese)
                .contains("单页应用")
        );
        assert!(
            browser
                .description
                .of(Language::English)
                .contains("single-page")
        );
        for bad in [
            Description {
                en: " ".into(),
                zh: "演示".into(),
            },
            Description {
                en: "two\nlines".into(),
                zh: String::new(),
            },
            Description {
                en: "x".repeat(MAX_DESCRIPTION_CHARS + 1),
                zh: String::new(),
            },
        ] {
            let mut pack = minimal();
            pack.description = bad;
            assert!(pack.validate().is_err());
        }
        assert!(
            PackManifest::parse("name = \"demo\"\nversion = \"0.1.0\"\nlanting = \"0.4.0\"\n")
                .is_err()
        );
    }

    #[test]
    fn unknown_keys_are_refused_everywhere() {
        refused("homepage = \"x\"\n", "unknown field");
        refused("[limits]\ncpu_cores = 2\n", "unknown field");
        refused(
            "[[mounts]]\npath = \"/opt/lanting/x\"\nowner = \"root\"\n",
            "unknown field",
        );
        refused(
            "[[tmpfs]]\npath = \"/dev/shm\"\nsize_mb = 64\nmode = \"rw\"\n",
            "unknown field",
        );
        refused(
            "[[settings]]\nname = \"a\"\nfile = \"/opt/lanting/x/s.conf\"\ntype = \"int\"\n\
             default = 1\nunit = \"s\"\ndescription = { en = \"A.\" }\n",
            "unknown field",
        );
        refused(
            "[mcp_servers.x]\nbinary = \"x\"\ncommand = \"x\"\n",
            "unknown field `command`",
        );
        assert!(
            PackManifest::parse(&MINIMAL.replace("\"A demo.\"", "\"A demo.\", fr = \"Démo.\""))
                .is_err()
        );
    }

    #[test]
    fn a_pack_says_whether_its_tools_need_the_network() {
        assert!(!minimal().network);
        assert!(!minimal().text().expect("text").contains("network"));
        let pack = with("network = true\n").expect("network");
        assert!(pack.network);
        let again = PackManifest::parse(&pack.text().expect("text")).expect("again");
        assert!(again.network);
        assert!(!with("network = false\n").expect("none").network);
        refused("network = \"yes\"\n", "invalid type");
        refused("network = 1\n", "invalid type");
        refused("[network]\negress = true\n", "invalid type");
        refused("networks = true\n", "unknown field");
    }

    #[test]
    fn seccomp_is_refused() {
        refused(
            "[seccomp]\nallow_extra = [\"userfaultfd\"]\n",
            "syscall blocklist",
        );
        refused("seccomp = []\n", "syscall blocklist");
    }

    #[test]
    fn a_manifest_for_a_newer_lanting_says_so() {
        let text = MINIMAL.replace("lanting = \"0.4.0\"", "lanting = \"999.0.0\"");
        let e = PackManifest::parse(&format!("{text}flavour = 1\n"))
            .expect_err("unknown key")
            .to_string();
        assert!(e.contains("Lanting 999.0.0 or later"), "{e}");
        let e = with("flavour = 1\n").expect_err("unknown key").to_string();
        assert!(!e.contains("or later") && e.contains("flavour"), "{e}");
        let newer = PackManifest::parse(&text).expect("reads");
        assert!(!newer.runs_on(LANTING_VERSION));
        let e = PackManifest::parse(&format!(
            "{text}[mcp_servers.tool]\nbinary = \"tool\"\nsandbox = \"strict\"\n"
        ))
        .expect_err("unknown server key")
        .to_string();
        assert!(
            e.contains("Lanting 999.0.0 or later") && e.contains("`sandbox`"),
            "{e}"
        );
    }

    #[test]
    fn a_manifest_is_small() {
        let padding = format!("# {}\n", "x".repeat(MAX_MANIFEST_BYTES));
        refused(&padding, "larger than");
        refused("name = ", "not TOML");
    }

    #[test]
    fn installers_are_paths_in_the_pack() {
        let pack = with("installer = \"scripts/setup.sh\"\nuninstaller = \"uninstall.sh\"\n")
            .expect("installer");
        assert_eq!(pack.uninstaller.as_deref(), Some("uninstall.sh"));
        for bad in [
            "/usr/bin/setup.sh",
            "../setup.sh",
            "a/../b.sh",
            "./setup.sh",
            "",
            "a b.sh",
        ] {
            refused(&format!("installer = {bad:?}\n"), "installer");
            refused(&format!("uninstaller = {bad:?}\n"), "uninstaller");
        }
    }

    #[test]
    fn skills_are_paths_in_the_pack() {
        let pack = with("skills = [\"SKILL.md\", \"skills/browser\"]\n").expect("skills");
        assert_eq!(pack.skills.len(), 2);
        for bad in [
            "/SKILL.md",
            "../SKILL.md",
            "skills//a",
            "skills/",
            "",
            "a\\b",
        ] {
            refused(&format!("skills = [{bad:?}]\n"), "skills");
        }
        refused("skills = [\"SKILL.md\", \"SKILL.md\"]\n", "twice");
        let many: Vec<String> = (0..=MAX_ENTRIES).map(|i| format!("\"s{i}\"")).collect();
        refused(&format!("skills = [{}]\n", many.join(", ")), "more than");
    }

    #[test]
    fn limits_are_above_zero_and_bounded() {
        let pack = with("[limits]\nmemory_mb = 1024\n").expect("limits");
        assert_eq!(pack.limits.memory_mb, Some(1024));
        assert_eq!(pack.limits.pids_max, None);
        refused("[limits]\nmemory_mb = 0\n", "memory_mb");
        refused(
            &format!("[limits]\nmemory_mb = {}\n", MAX_MEMORY_MB + 1),
            "memory_mb",
        );
        refused("[limits]\npids_max = 0\n", "pids_max");
        refused(
            &format!("[limits]\npids_max = {}\n", MAX_PIDS + 1),
            "pids_max",
        );
        refused("[limits]\nmemory_mb = -1\n", "");
    }

    #[test]
    fn mounts_are_read_only_below_the_pack_directories() {
        let pack = with(
            "[[mounts]]\npath = \"/opt/lanting/node\"\n\
             [[mounts]]\npath = \"/usr/share/lanting/semantic\"\nmode = \"ro\"\n",
        )
        .expect("mounts");
        assert_eq!(pack.mounts.len(), 2);
        for bad in [
            "/opt/lanting",
            "/usr/share/lanting",
            "/opt/lantingx/a",
            "/etc/lanting",
            "/",
            "opt/lanting/a",
            "/opt/lanting/../etc",
            "/opt/lanting/a/./b",
            "/opt/lanting/a/",
            "/opt/lanting//a",
            "/opt/lanting/a,b",
            "/opt/lanting/a:rw",
            "/opt/lanting/a b",
            "/opt/lanting/a\nb",
        ] {
            refused(&format!("[[mounts]]\npath = {bad:?}\n"), "mounts");
        }
        refused(
            "[[mounts]]\npath = \"/opt/lanting/node\"\nmode = \"rw\"\n",
            "read-only",
        );
        refused(
            "[[mounts]]\npath = \"/opt/lanting/node\"\n[[mounts]]\npath = \"/opt/lanting/node\"\n",
            "twice",
        );
        let many: String = (0..=MAX_ENTRIES)
            .map(|i| format!("[[mounts]]\npath = \"/opt/lanting/m{i}\"\n"))
            .collect();
        refused(&many, "more than");
    }

    #[test]
    fn tmpfs_is_dev_shm_of_a_bounded_size() {
        let pack = with("[[tmpfs]]\npath = \"/dev/shm\"\nsize_mb = 64\n").expect("tmpfs");
        assert_eq!(pack.tmpfs[0].size_mb, 64);
        refused("[[tmpfs]]\npath = \"/tmp\"\nsize_mb = 64\n", "tmpfs");
        refused("[[tmpfs]]\npath = \"/dev/shm/x\"\nsize_mb = 64\n", "tmpfs");
        refused("[[tmpfs]]\npath = \"/dev/shm\"\nsize_mb = 0\n", "size_mb");
        refused(
            &format!(
                "[[tmpfs]]\npath = \"/dev/shm\"\nsize_mb = {}\n",
                MAX_TMPFS_MB + 1
            ),
            "size_mb",
        );
        refused("[[tmpfs]]\npath = \"/dev/shm\"\n", "size_mb");
        refused(
            "[[tmpfs]]\npath = \"/dev/shm\"\nsize_mb = 64\n[[tmpfs]]\npath = \"/dev/shm\"\nsize_mb = 64\n",
            "twice",
        );
        let pack =
            with("[limits]\nmemory_mb = 512\n[[tmpfs]]\npath = \"/dev/shm\"\nsize_mb = 512\n")
                .expect("tmpfs as large as the memory");
        assert_eq!(pack.tmpfs[0].size_mb, 512);
        refused(
            "[limits]\nmemory_mb = 512\n[[tmpfs]]\npath = \"/dev/shm\"\nsize_mb = 513\n",
            "above limits.memory_mb",
        );
    }

    const MOUNT: &str = "[[mounts]]\npath = \"/opt/lanting/tool\"\n";

    fn setting(body: &str) -> String {
        format!(
            "{MOUNT}[[settings]]\nfile = \"/opt/lanting/tool/settings.conf\"\n{body}\n\
             description = {{ en = \"A setting.\" }}\n"
        )
    }

    #[test]
    fn settings_are_typed_bounded_and_in_the_pack_s_mounts() {
        let pack = with(&format!(
            "{}{}{}",
            setting("name = \"count\"\ntype = \"int\"\ndefault = 2\nmin = 0\nmax = 9"),
            setting("name = \"fast\"\ntype = \"bool\"\ndefault = true").replace(MOUNT, ""),
            setting("name = \"label\"\ntype = \"string\"\ndefault = \"x\"").replace(MOUNT, ""),
        ))
        .expect("settings");
        let kinds: Vec<_> = pack.settings.iter().map(|s| s.kind).collect();
        assert_eq!(
            kinds,
            [SettingKind::Int, SettingKind::Bool, SettingKind::Text]
        );
        assert_eq!(pack.settings[1].default, SettingValue::Bool(true));
        assert_eq!(pack.settings[2].default, SettingValue::Text("x".into()));

        refused(
            &setting("name = \"Count\"\ntype = \"int\"\ndefault = 1"),
            "not a name",
        );
        refused(
            &setting("name = \"2x\"\ntype = \"int\"\ndefault = 1"),
            "not a name",
        );
        refused(
            &setting("name = \"a-b\"\ntype = \"int\"\ndefault = 1"),
            "not a name",
        );
        refused(&setting("name = \"a\"\ntype = \"float\"\ndefault = 1"), "");
        refused(
            &setting("name = \"a\"\ntype = \"int\"\ndefault = true"),
            "whole number",
        );
        refused(
            &setting("name = \"a\"\ntype = \"bool\"\ndefault = 1"),
            "true or false",
        );
        refused(
            &setting("name = \"a\"\ntype = \"string\"\ndefault = 1"),
            "line of text",
        );
        refused(&setting("name = \"a\"\ntype = \"int\"\ndefault = 1.5"), "");
        refused(
            &setting("name = \"a\"\ntype = \"int\"\ndefault = 5\nmax = 4"),
            "4 or less",
        );
        refused(
            &setting("name = \"a\"\ntype = \"int\"\ndefault = -1\nmin = 0"),
            "0 or more",
        );
        refused(
            &setting("name = \"a\"\ntype = \"int\"\ndefault = 1\nmin = 3\nmax = 2"),
            "above max",
        );
        refused(
            &setting("name = \"a\"\ntype = \"bool\"\ndefault = true\nmin = 0"),
            "for an int",
        );
        refused(
            &setting("name = \"a\"\ntype = \"string\"\ndefault = \"a\\nb\""),
            "one line",
        );
        refused(
            &setting(&format!(
                "name = \"a\"\ntype = \"string\"\ndefault = {:?}",
                "x".repeat(MAX_SETTING_TEXT_BYTES + 1)
            )),
            "one line",
        );
        refused(&setting("name = \"a\"\ntype = \"int\""), "default");
        refused(
            &format!(
                "{}{}",
                setting("name = \"a\"\ntype = \"int\"\ndefault = 1"),
                setting("name = \"a\"\ntype = \"int\"\ndefault = 1").replace(MOUNT, "")
            ),
            "twice",
        );
        for file in [
            "/etc/passwd",
            "/opt/lanting/other/settings.conf",
            "/opt/lanting/tool",
            "/opt/lanting/tool/../x.conf",
            "/usr/share/lanting/settings.conf",
        ] {
            let text = setting("name = \"a\"\ntype = \"int\"\ndefault = 1")
                .replace("/opt/lanting/tool/settings.conf", file);
            refused(&text, "not in one of the pack's mounts");
        }
        refused(
            &setting("name = \"a\"\ntype = \"int\"\ndefault = 1")
                .replace("{ en = \"A setting.\" }", "{ en = \"\" }"),
            "settings.a.description",
        );
    }

    #[test]
    fn a_setting_accepts_values_of_its_type_and_range() {
        let pack = PackManifest::parse(BROWSER).expect("browser");
        let idle = &pack.settings[1];
        assert!(idle.accepts(&SettingValue::Int(0)).is_ok());
        assert!(idle.accepts(&SettingValue::Int(35791)).is_ok());
        let e = idle.accepts(&SettingValue::Int(35792)).expect_err("above");
        assert_eq!(e, "idle_minutes is from 0 to 35791, not 35792");
        assert!(idle.accepts(&SettingValue::Bool(true)).is_err());
        assert!(idle.accepts(&SettingValue::Text("10".into())).is_err());
    }

    #[test]
    fn a_text_setting_is_one_line_with_no_space_at_its_ends() {
        let pack = with(&setting(
            "name = \"label\"\ntype = \"string\"\ndefault = \"x\"",
        ))
        .expect("settings");
        let label = &pack.settings[0];
        let text = |s: &str| SettingValue::Text(s.into());
        assert!(label.accepts(&text("a b = \"$c\"")).is_ok());
        assert!(
            label.accepts(&text("")).is_ok(),
            "an empty value is a value"
        );
        for value in ["a\nb", "a\r\nb", "a\0b", " a", "a ", "\ta"] {
            let e = label.accepts(&text(value)).expect_err(value);
            assert!(e.starts_with("label "), "{value:?}: {e}");
        }
        let e = label.accepts(&text(" a")).expect_err("a space");
        assert!(e.contains("no space at its start or end"), "{e}");
        refused(
            &setting("name = \"a\"\ntype = \"string\"\ndefault = \" x\""),
            "no space at its start or end",
        );
    }

    fn server(body: &str) -> String {
        format!("[mcp_servers.tool]\nbinary = \"tool\"\n{body}\n")
    }

    #[test]
    fn mcp_servers_run_a_binary_the_pack_installs() {
        let pack = with(&format!(
            "{MOUNT}{}",
            server(
                "args = [\"serve\"]\nenv = { TOOL_MODE = \"fast\", threads = \"2\" }\n\
                 extra_paths_ro = [\"/usr/share/lanting/tool\", \"/opt/lanting/tool/data\"]\n\
                 timeout_seconds = 120"
            )
        ))
        .expect("server");
        let tool = &pack.mcp_servers["tool"];
        assert_eq!(tool.timeout_seconds, 120);
        assert_eq!(tool.extra_paths_ro.len(), 2);

        refused(
            &server("url = \"https://mcp.example.com\""),
            "remote server",
        );
        refused(
            "[mcp_servers.tool]\nurl = \"https://mcp.example.com\"\n",
            "remote server",
        );
        refused(
            &server("extra_paths_rw = [\"/opt/lanting/tool\"]"),
            "extra_paths_rw",
        );
        refused(&server("extra_paths_ro = [\"/etc\"]"), "extra_paths_ro");
        refused(
            &server("extra_paths_ro = [\"/opt/lanting/tool\"]"),
            "extra_paths_ro",
        );
        refused(&server("enabled = false"), "enabled = false");
        refused(&server("timeout_seconds = 0"), "timeout_seconds");
        for value in ["secret:tool", "secret:cred:github", "secret:"] {
            refused(
                &server(&format!("env = {{ TOKEN = {value:?} }}")),
                "the agent owner's to give",
            );
        }
        for key in [
            "LD_PRELOAD",
            "LD_LIBRARY_PATH",
            "ld_audit",
            "DYLD_INSERT_LIBRARIES",
            "PATH",
            "HOME",
            "ENV",
            "BASH_ENV",
            "GLIBC_TUNABLES",
            "PYTHONPATH",
            "PythonStartup",
            "NODE_OPTIONS",
            "PERL5LIB",
            "RUBYOPT",
        ] {
            refused(
                &server(&format!("env = {{ {key} = \"/workspace/x\" }}")),
                "load code",
            );
        }
        for key in ["LANTING_WORKSPACE", "LANTING_CHATS_FD", "lanting_x"] {
            refused(
                &server(&format!("env = {{ {key} = \"x\" }}")),
                "Lanting's to set",
            );
        }
        for key in ["\"\"", "\"A-B\"", "\"1A\"", "\"A B\"", "\"A=B\""] {
            refused(&server(&format!("env = {{ {key} = \"x\" }}")), "not a name");
        }
        let pack = with(&server("chats = true")).expect("chats");
        assert!(pack.wants_chats());
        refused(
            &server("headers = { X = \"y\" }"),
            "transport, headers and auth",
        );
        for binary in ["", "/usr/bin/tool", "../tool", "a/b", ".."] {
            refused(
                &format!("[mcp_servers.tool]\nbinary = {binary:?}\n"),
                "binary",
            );
        }
        for name in ["Tool", "a__b", "-a", "a.b", "a b"] {
            refused(
                &format!("[mcp_servers.{name:?}]\nbinary = \"tool\"\n"),
                "a name of lowercase",
            );
        }
    }

    #[test]
    fn the_mcp_server_keys_are_the_policy_s() {
        let all = McpServerConfig {
            binary: "x".into(),
            args: vec!["a".into()],
            env: [("A".to_string(), "b".to_string())].into(),
            extra_paths_rw: vec!["/a".into()],
            extra_paths_ro: vec!["/b".into()],
            url: "https://x.example".into(),
            transport: McpTransport::Sse,
            headers: [("X".to_string(), "y".to_string())].into(),
            auth: McpAuth::Bearer { token: "t".into() },
            chats: true,
            ..McpServerConfig::default()
        };
        let value = serde_json::to_value(all).expect("json");
        let mut keys: Vec<&str> = value
            .as_object()
            .expect("object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        let mut known = MCP_SERVER_KEYS.to_vec();
        known.sort_unstable();
        assert_eq!(keys, known);
    }

    fn record() -> InstalledPack {
        InstalledPack {
            format: RECORD_FORMAT,
            sha256: "a".repeat(64),
            installed_at: DateTime::parse_from_rfc3339("2026-12-24T09:30:00Z")
                .expect("time")
                .with_timezone(&Utc),
            installed_by: "it-admin".into(),
            source: PackSource::Release {
                repository: "amplimit/lanting-pack-browser".into(),
                tag: "v0.1.0".into(),
            },
            signature: Signature::Verified {
                key_id: "0123456789ABCDEF".into(),
            },
            owned_mounts: vec!["/opt/lanting/playwright-cli".into()],
            manifest: PackManifest::parse(BROWSER).expect("browser"),
        }
    }

    #[test]
    fn a_record_written_reads_back() {
        let written = record().text().expect("text");
        let read = InstalledPack::parse(&written).expect("parse");
        assert_eq!(read.text().expect("text"), written);
        assert_eq!(read.installed_by, "it-admin");
        assert_eq!(read.source, record().source);
        assert_eq!(read.signature, record().signature);
        assert_eq!(read.installed_at, record().installed_at);
        assert_eq!(read.manifest.settings, record().manifest.settings);

        let mut file = record();
        file.source = PackSource::File {
            path: "/root/lanting-pack-browser.tar.gz".into(),
        };
        file.signature = Signature::Unsigned;
        file.manifest = PackManifest::parse(SEMANTIC).expect("semantic");
        file.owned_mounts = Vec::new();
        let written = file.text().expect("text");
        let read = InstalledPack::parse(&written).expect("parse");
        assert_eq!(read.signature, Signature::Unsigned);
        assert!(read.manifest.mcp_servers["semantic-chats"].chats);
    }

    #[test]
    fn a_record_is_checked() {
        let refuse = |edit: fn(&mut InstalledPack), says: &str| {
            let mut bad = record();
            edit(&mut bad);
            let e = bad.validate().expect_err(says).to_string();
            assert!(e.contains(says), "{e}");
            if let Ok(text) = bad.text() {
                assert!(InstalledPack::parse(&text).is_err(), "{says}");
            }
        };
        refuse(|r| r.format = 2, "format");
        refuse(|r| r.sha256 = "A".repeat(64), "sha256");
        refuse(|r| r.sha256 = "a".repeat(63), "sha256");
        refuse(|r| r.installed_by = " ".into(), "installed_by");
        refuse(|r| r.installed_by = "a\nb".into(), "installed_by");
        refuse(
            |r| {
                r.source = PackSource::Release {
                    repository: "lanting-pack-browser".into(),
                    tag: "v0.1.0".into(),
                }
            },
            "owner/name",
        );
        refuse(
            |r| {
                r.source = PackSource::Release {
                    repository: "amplimit/lanting-pack-browser".into(),
                    tag: "v0.2.0".into(),
                }
            },
            "source.tag",
        );
        refuse(
            |r| {
                r.source = PackSource::File {
                    path: "pack.tar.gz".into(),
                }
            },
            "source.path",
        );
        refuse(
            |r| {
                r.signature = Signature::Verified {
                    key_id: "xyz".into(),
                }
            },
            "key_id",
        );
        refuse(|r| r.manifest.name = "Bad".into(), "name");
        refuse(
            |r| r.owned_mounts = vec!["/opt/lanting/ffmpeg".into()],
            "not one of the manifest's mounts",
        );
        refuse(
            |r| r.owned_mounts = vec!["/opt/lanting/node".into(), "/opt/lanting/node".into()],
            "twice",
        );
    }

    #[test]
    fn removing_a_pack_deletes_only_mounts_it_alone_owns() {
        let mut browser = record();
        browser.owned_mounts = vec![
            "/opt/lanting/node".into(),
            "/opt/lanting/playwright-cli".into(),
        ];
        assert_eq!(
            browser.removable_mounts(&[]),
            ["/opt/lanting/node", "/opt/lanting/playwright-cli"]
        );
        let mut other = record();
        other.manifest = with("[[mounts]]\npath = \"/opt/lanting/node\"\n").expect("other");
        other.owned_mounts = Vec::new();
        assert_eq!(
            browser.removable_mounts(&[browser.clone(), other]),
            ["/opt/lanting/playwright-cli"]
        );

        // A mount within one it owns, or one it is within, shares its files.
        for (theirs, left) in [
            (
                "/opt/lanting/node/lib",
                &["/opt/lanting/playwright-cli"][..],
            ),
            (
                "/opt/lanting/nodejs",
                &["/opt/lanting/node", "/opt/lanting/playwright-cli"][..],
            ),
        ] {
            let mut other = record();
            other.manifest = with(&format!("[[mounts]]\npath = \"{theirs}\"\n")).expect("other");
            other.owned_mounts = Vec::new();
            assert_eq!(browser.removable_mounts(&[other]), left, "{theirs}");
        }
        let mut inner = record();
        inner.manifest = with("[[mounts]]\npath = \"/opt/lanting/node/lib\"\n").expect("inner");
        inner.owned_mounts = vec!["/opt/lanting/node/lib".into()];
        assert_ne!(inner.manifest.name, browser.manifest.name);
        assert!(inner.removable_mounts(&[browser.clone()]).is_empty());
        assert!(shared("/opt/lanting/node", "/opt/lanting/node"));
        assert!(shared("/opt/lanting/node/bin", "/opt/lanting/node"));
        assert!(shared("/opt/lanting", "/opt/lanting/node/bin"));
        assert!(!shared("/opt/lanting/nodejs", "/opt/lanting/node"));
        assert!(!shared("/opt/lanting/node", "/usr/share/lanting/node"));

        let mut by_hand = record();
        by_hand.owned_mounts = Vec::new();
        assert!(by_hand.removable_mounts(&[]).is_empty());
        let written = by_hand.text().expect("text");
        assert!(!written.contains("owned_mounts"));
        assert!(InstalledPack::parse(&written).is_ok());
    }

    #[test]
    fn a_record_s_manifest_is_held_to_the_manifest_s_rules() {
        let written = record().text().expect("text");
        let seccomp = written.replace("[manifest]\n", "[manifest]\nseccomp = []\n");
        assert_ne!(seccomp, written);
        let e = InstalledPack::parse(&seccomp)
            .expect_err("seccomp")
            .to_string();
        assert!(e.contains("syscall blocklist"), "{e}");
        let unknown = written.replace("[manifest]\n", "[manifest]\nflavour = 1\n");
        assert!(InstalledPack::parse(&unknown).is_err());
        let extra = written.replace("format = 1\n", "format = 1\nnote = \"x\"\n");
        assert_ne!(extra, written);
        assert!(InstalledPack::parse(&extra).is_err());
        let later = written.replace("format = 1\n", "format = 2\n");
        let e = InstalledPack::parse(&later)
            .expect_err("format")
            .to_string();
        assert!(e.contains("format 2"), "{e}");
    }

    #[test]
    fn a_record_is_kept_by_the_pack_s_name() {
        assert_eq!(
            record_path("browser"),
            Some(PathBuf::from("/etc/lanting/packs/browser.toml"))
        );
        assert_eq!(record_path("../etc/passwd"), None);
        assert_eq!(record_path(""), None);
        assert_eq!(
            files_path("browser"),
            Some(PathBuf::from("/var/lib/lanting/packs/browser"))
        );
        assert_eq!(files_path(".."), None);
        assert_eq!(files_path("a/b"), None);
    }
}
