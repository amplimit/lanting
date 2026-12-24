//! The installed capability packs, their settings, and enabling one for an
//! agent (issue #520). All of it is the gateway operator's: a pack is
//! installed on the host with `lanting pack`, never from here, and this
//! installs nothing.
//!
//! - `GET /settings/packs`: the installed packs, their settings with the
//!   values their files give them, and the agents each is enabled for; and
//!   the packs agents have enabled that are no longer installed.
//! - `PUT /settings/packs/{name}/settings`: set some of a pack's settings,
//!   in the files its tools read on their next command.
//! - `PUT /agents/{id}/packs/{name}`: enable an installed pack for an agent:
//!   its skills placed in the agent's workspace, the agent's limits raised
//!   to the pack's least where they are lower, its MCP servers added to the
//!   agent's own policy with MCP turned on in it (`can_use_mcp`), and the
//!   agent restarted if it runs. For an agent held to its owner's role, a
//!   least above what the role allows, MCP off in the role, or a server of
//!   the pack's the role does not list is refused, saying which; so is a
//!   least above `[agents] memory_total_mb`. A server that would like the
//!   owner's chats is added with them off: only the owner turns them on.
//! - `DELETE /agents/{id}/packs/{name}`: disable it: the skills enabling
//!   placed taken out (to `.archive/`, as removed skills are), the MCP
//!   servers it added removed, the limits and `can_use_mcp` left as they
//!   are, and the agent restarted if it runs.
//!
//! What enabling did is kept in the agent's config, under `packs`
//! ([`CONFIG_KEY`]), by pack ([`Enabled`]): the folders of `skills/` it
//! placed and the MCP servers it added, which are what disabling undoes,
//! with no need of the pack's manifest: a pack removed from the host while
//! enabled is shown as missing, keeps its skills, and is disabled the same
//! way. It is in the config rather than a table of its own because it
//! changes in the same write as the agent's policy, goes with the agent
//! when the agent is deleted, and needs no migration. Only this module
//! writes it: `PATCH /agents/{id}` refuses to.

use std::collections::{BTreeMap, HashMap};
use std::str::FromStr as _;

use axum::Json;
use axum::extract::{Path, State};
use chrono::{DateTime, Utc};
use lanting_core::pack::{
    Description, InstalledPack, PackLimits, PackSetting, PackSource, SettingValue, Signature,
};
use lanting_core::{AgentId, McpServerConfig, Policy, ResourceLimits, UserId};
use lanting_db::repo::agents::{self as repo, Agent};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::AppState;
use crate::api::ApiError;
use crate::audit;
use crate::auth::AuthedUser;
use crate::packs::{self, Placed};
use crate::policy_resolver;

/// The key of an agent's config that says which packs are enabled for it.
pub const CONFIG_KEY: &str = "packs";

/// Held while packs are enabled or disabled, or their settings written:
/// one change at a time, the operator's alone.
static CHANGING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// What enabling a pack for an agent did: `config.packs.<name>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Enabled {
    /// The pack's version when it was enabled: its skills are of it.
    pub version: String,
    pub enabled_at: DateTime<Utc>,
    /// The user id of the operator who enabled it.
    pub enabled_by: String,
    /// The folders of `skills/` enabling placed, taken out by disabling.
    /// Not those it found taken and left as they were.
    #[serde(default)]
    pub skills: Vec<String>,
    /// The MCP servers enabling added to the agent's own policy, removed by
    /// disabling. Not those the agent had already.
    #[serde(default)]
    pub mcp_servers: Vec<String>,
    /// Whether enabling turned MCP on for the agent (`can_use_mcp`, in its
    /// own policy). Disabling leaves it on, as it leaves the limits raised.
    #[serde(default)]
    pub mcp_turned_on: bool,
}

/// The packs enabled for the agent of `config`, by name; an entry that does
/// not read is left out.
pub fn enabled_of(config: &Value) -> BTreeMap<String, Enabled> {
    config
        .get(CONFIG_KEY)
        .and_then(Value::as_object)
        .map(|packs| {
            packs
                .iter()
                .filter_map(|(name, entry)| {
                    serde_json::from_value(entry.clone())
                        .ok()
                        .map(|enabled| (name.clone(), enabled))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// An agent a pack is enabled for.
#[derive(Debug, Clone, Serialize)]
pub struct AgentUsing {
    pub id: String,
    pub name: String,
    pub owner_id: String,
    /// The pack's version when it was enabled for the agent.
    pub version: String,
    pub enabled_at: DateTime<Utc>,
    /// Enabled at another version than the one installed: its skills are
    /// that version's until the pack is disabled and enabled again.
    pub outdated: bool,
}

/// One of a pack's MCP servers.
#[derive(Debug, Clone, Serialize)]
pub struct ServerView {
    pub name: String,
    /// Whether it would like the owner's chats, which only the agent's owner
    /// gives it.
    pub chats: bool,
}

/// One of a pack's settings, with the value its file gives it.
#[derive(Debug, Clone, Serialize)]
pub struct SettingView {
    #[serde(flatten)]
    pub setting: PackSetting,
    /// What the pack's tools take: the file's value, or the default.
    pub value: SettingValue,
    /// Whether the file gives it a value it may hold.
    pub set: bool,
}

/// An installed pack.
#[derive(Debug, Clone, Serialize)]
pub struct PackView {
    pub name: String,
    pub version: String,
    pub description: Description,
    pub source: PackSource,
    pub signature: Signature,
    pub installed_at: DateTime<Utc>,
    pub installed_by: String,
    /// The least an agent it is enabled for needs.
    pub limits: PackLimits,
    pub skills: Vec<String>,
    /// Every agent's sandbox has them, whether the pack is enabled for it
    /// or not.
    pub mounts: Vec<String>,
    pub mcp_servers: Vec<ServerView>,
    pub settings: Vec<SettingView>,
    /// Why a settings file could not be read.
    pub settings_problems: Vec<String>,
    pub agents: Vec<AgentUsing>,
}

/// A pack enabled for agents that is not installed any more: its skills
/// stay in their workspaces until it is disabled.
#[derive(Debug, Clone, Serialize)]
pub struct MissingView {
    pub name: String,
    pub agents: Vec<AgentUsing>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PacksView {
    pub packs: Vec<PackView>,
    pub missing: Vec<MissingView>,
}

/// A limit of an agent raised, or one too low for a pack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Limit {
    /// `memory_mb` or `pids_max`.
    pub limit: &'static str,
    pub from: u64,
    pub to: u64,
}

/// Whether the agent was restarted, and why not if it could not be.
#[derive(Debug, Clone, Serialize)]
pub struct Restart {
    /// False for an agent that was not running: it gets the change when it
    /// starts.
    pub restarted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// What enabling a pack for an agent did.
#[derive(Debug, Clone, Serialize)]
pub struct EnableView {
    pub pack: String,
    pub version: String,
    /// False when the pack was enabled for the agent already: nothing was
    /// done.
    pub changed: bool,
    /// The folders of `skills/` written.
    pub skills: Vec<String>,
    /// The folders of `skills/` that had something in them already, left
    /// as they were.
    pub kept_skills: Vec<String>,
    /// The agent's limits raised, in its own policy.
    pub limits: Vec<Limit>,
    /// The MCP servers added to the agent's own policy.
    pub mcp_servers: Vec<String>,
    /// The pack's MCP servers the agent had already, as the pack has them,
    /// left as they were.
    pub kept_mcp_servers: Vec<String>,
    /// Whether MCP was turned on for the agent (`can_use_mcp`, in its own
    /// policy), for the pack's MCP servers: it was off.
    pub mcp_turned_on: bool,
    /// Those of the pack's MCP servers that would like the owner's chats and
    /// do not have them: only the agent's owner turns them on, in the
    /// agent's MCP settings.
    pub chats_off: Vec<String>,
    /// The pack's MCP servers that do not run for the agent, and why.
    pub mcp_servers_off: BTreeMap<String, String>,
    pub restart: Restart,
}

/// What disabling a pack for an agent did.
#[derive(Debug, Clone, Serialize)]
pub struct DisableView {
    pub pack: String,
    /// The folders of `skills/` taken out, to `.archive/`.
    pub skills: Vec<String>,
    /// Those enabling placed that were gone already.
    pub skills_gone: Vec<String>,
    /// The MCP servers removed from the agent's own policy.
    pub mcp_servers: Vec<String>,
    /// MCP, which enabling turned on for the agent (`can_use_mcp`), is left
    /// on, as the limits are left raised: the agent's owner turns it off in
    /// the agent's MCP settings.
    pub mcp_left_on: bool,
    pub restart: Restart,
}

fn joined(e: tokio::task::JoinError) -> ApiError {
    ApiError::Internal(e.to_string())
}

/// `GET /settings/packs`.
pub async fn list(
    State(state): State<AppState>,
    user: AuthedUser,
) -> Result<Json<PacksView>, ApiError> {
    user.must_operate("packs")?;
    Ok(Json(view(&state).await?))
}

async fn view(state: &AppState) -> Result<PacksView, ApiError> {
    let records = state.mounts.packs.records();
    let mut using: BTreeMap<String, Vec<AgentUsing>> = BTreeMap::new();
    for agent in repo::list_all(&state.db).await? {
        for (name, enabled) in enabled_of(&agent.config) {
            let installed = records.iter().find(|r| r.manifest.name == name);
            using.entry(name).or_default().push(AgentUsing {
                id: agent.id.to_string(),
                name: agent.name.clone(),
                owner_id: agent.owner_id.to_string(),
                outdated: installed.is_some_and(|r| r.manifest.version != enabled.version),
                version: enabled.version,
                enabled_at: enabled.enabled_at,
            });
        }
    }
    let host = state.mounts.packs.clone();
    let mut views = tokio::task::spawn_blocking(move || {
        records
            .iter()
            .map(|record| pack_view(&host, record))
            .collect::<Vec<_>>()
    })
    .await
    .map_err(joined)?;
    for view in &mut views {
        view.agents = using.remove(&view.name).unwrap_or_default();
    }
    Ok(PacksView {
        packs: views,
        missing: using
            .into_iter()
            .map(|(name, agents)| MissingView { name, agents })
            .collect(),
    })
}

/// `record` as the packs page shows it, with no agents yet. Blocks.
fn pack_view(host: &packs::Packs, record: &InstalledPack) -> PackView {
    let manifest = &record.manifest;
    let (settings, settings_problems) = host.settings_of(manifest);
    PackView {
        name: manifest.name.clone(),
        version: manifest.version.clone(),
        description: manifest.description.clone(),
        source: record.source.clone(),
        signature: record.signature.clone(),
        installed_at: record.installed_at,
        installed_by: record.installed_by.clone(),
        limits: manifest.limits,
        skills: manifest.skills.clone(),
        mounts: manifest.mounts.iter().map(|m| m.path.clone()).collect(),
        mcp_servers: manifest
            .mcp_servers
            .iter()
            .map(|(name, server)| ServerView {
                name: name.clone(),
                chats: server.chats,
            })
            .collect(),
        settings: settings
            .into_iter()
            .map(|state| SettingView {
                setting: state.setting,
                value: state.value,
                set: state.set,
            })
            .collect(),
        settings_problems,
        agents: Vec::new(),
    }
}

/// `PUT /settings/packs/{name}/settings`: a JSON object of the settings to
/// change and their values; the others are left as they are.
pub async fn settings_put(
    State(state): State<AppState>,
    user: AuthedUser,
    Path(name): Path<String>,
    Json(values): Json<BTreeMap<String, SettingValue>>,
) -> Result<Json<PackView>, ApiError> {
    user.must_operate("a pack's settings")?;
    let record = state.mounts.packs.record(&name).ok_or(ApiError::NotFound)?;
    if values.is_empty() {
        return Err(ApiError::BadRequest("no setting given".into()));
    }
    packs::check_settings(&record.manifest, &values).map_err(ApiError::BadRequest)?;
    let details = json!({
        "pack": name,
        "version": record.manifest.version,
        "values": values,
    });
    {
        let _changing = CHANGING.lock().await;
        let host = state.mounts.packs.clone();
        tokio::task::spawn_blocking(move || host.write_settings(&record.manifest, &values))
            .await
            .map_err(joined)?
            .map_err(|why| ApiError::Conflict(format!("the settings were not written: {why}")))?;
    }
    audit::record_user_action(&state.db, user.id, "pack.settings.changed", details).await;
    view(&state)
        .await?
        .packs
        .into_iter()
        .find(|pack| pack.name == name)
        .map(Json)
        .ok_or(ApiError::NotFound)
}

/// Agent `id`, of any owner: only the operator gets here.
async fn agent_of(state: &AppState, id: &str) -> Result<Agent, ApiError> {
    let id = AgentId::from_str(id.trim()).map_err(|_| ApiError::NotFound)?;
    repo::find_by_id(&state.db, id)
        .await?
        .ok_or(ApiError::NotFound)
}

/// The limits of `limits` below what `needs` asks for, from what they are
/// to what is needed. 0 is no limit, which is never below.
pub fn below(limits: &ResourceLimits, needs: &PackLimits) -> Vec<Limit> {
    [
        ("memory_mb", limits.memory_mb, needs.memory_mb),
        (
            "pids_max",
            u64::from(limits.pids_max),
            needs.pids_max.map(u64::from),
        ),
    ]
    .into_iter()
    .filter_map(|(limit, has, need)| {
        let need = need?;
        (has != 0 && has < need).then_some(Limit {
            limit,
            from: has,
            to: need,
        })
    })
    .collect()
}

/// What sets the most an agent held to its owner's role may have, by what
/// is to be changed for it to have more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ceiling {
    /// The owner's role in the agent's team.
    Role,
    /// The owner's roles, the most of them applying, for an agent of no team.
    Roles,
    /// The defaults of an owner in no team.
    NoTeam,
    /// The policy of an owner no longer in the agent's team.
    LeftTeam,
    /// A role that could not be told.
    Unknown,
}

impl Ceiling {
    /// What to do first for `change` (such as "raise the limits") to be
    /// made.
    fn fix(self, change: &str) -> String {
        match self {
            Ceiling::Role => format!("{change} in that role first"),
            Ceiling::Roles => format!("{change} in one of those roles first"),
            Ceiling::NoTeam => "give the owner a role in a team that allows it first".into(),
            Ceiling::LeftTeam => "add the owner to the team again first".into(),
            Ceiling::Unknown => format!("{change} in the owner's role first"),
        }
    }
}

/// What sets the most the agent may have, said, and which it is: the
/// owner's role in the agent's team, or the owner's roles (the most of them
/// applies), or the defaults of an owner in no team.
async fn ceiling_of(state: &AppState, agent: &Agent) -> (String, Ceiling) {
    use lanting_db::repo::{roles, team_memberships, teams};
    let db = &state.db;
    if let Some(team_id) = agent.team_id {
        let team = teams::find_by_id(db, team_id).await.ok().flatten();
        let role = match team_memberships::find(db, agent.owner_id, team_id).await {
            Ok(Some(membership)) => roles::find_by_id(db, membership.role_id)
                .await
                .ok()
                .flatten(),
            _ => None,
        };
        return match (role, team) {
            (Some(role), Some(team)) => (
                format!("the owner's role {} in the team {}", role.name, team.name),
                Ceiling::Role,
            ),
            (Some(role), None) => (
                format!("the owner's role {} in the agent's team", role.name),
                Ceiling::Role,
            ),
            (None, _) => (
                "the policy of an owner no longer in the agent's team".into(),
                Ceiling::LeftTeam,
            ),
        };
    }
    match team_memberships::list_for_user(db, agent.owner_id).await {
        Ok(teams) if teams.is_empty() => (
            "the defaults of an owner in no team".into(),
            Ceiling::NoTeam,
        ),
        Ok(teams) => {
            let roles: Vec<String> = teams
                .iter()
                .map(|t| format!("{} in {}", t.role_name, t.team_name))
                .collect();
            (
                format!("the owner's roles ({})", roles.join(", ")),
                Ceiling::Roles,
            )
        }
        Err(_) => ("the owner's role".into(), Ceiling::Unknown),
    }
}

/// Why the pack `pack` is refused for the limits `short`, which `ceiling`
/// sets.
fn refusal(pack: &str, short: &[Limit], ceiling: &str, kind: Ceiling) -> String {
    let needs: Vec<String> = short
        .iter()
        .map(|l| format!("{} {}", l.limit, l.to))
        .collect();
    let allows: Vec<String> = short
        .iter()
        .map(|l| format!("{} {}", l.limit, l.from))
        .collect();
    format!(
        "the {pack} pack needs {}, more than {ceiling} allows ({}): {}",
        needs.join(" and "),
        allows.join(" and "),
        kind.fix("raise the limits")
    )
}

/// What of the owner's policy `owner`, which holds the agent, keeps the MCP
/// servers `servers` of a pack from running for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpShort {
    /// MCP is off in it (`can_use_mcp`).
    Off,
    /// It does not list these servers, or has them off: an agent held to its
    /// owner's role runs only the servers the role lists.
    Unlisted(Vec<String>),
}

/// What of `owner` keeps the MCP servers `servers` from running for an
/// agent held to it; `None` when nothing does.
pub fn mcp_short(owner: &Policy, servers: &BTreeMap<String, McpServerConfig>) -> Option<McpShort> {
    if servers.is_empty() {
        return None;
    }
    if !owner.permissions.can_use_mcp {
        return Some(McpShort::Off);
    }
    let unlisted: Vec<String> = servers
        .keys()
        .filter(|name| !owner.mcp_servers.get(*name).is_some_and(|s| s.enabled))
        .cloned()
        .collect();
    (!unlisted.is_empty()).then_some(McpShort::Unlisted(unlisted))
}

/// Why the pack `pack` is refused for `short`, which `ceiling` sets.
fn mcp_refusal(pack: &str, short: &McpShort, ceiling: &str, kind: Ceiling) -> String {
    match short {
        McpShort::Off => format!(
            "the {pack} pack has MCP servers, and {ceiling} does not allow MCP (can_use_mcp): {}",
            kind.fix("turn can_use_mcp on")
        ),
        McpShort::Unlisted(servers) => {
            let (noun, them) = if servers.len() == 1 {
                ("server", "it")
            } else {
                ("servers", "them")
            };
            format!(
                "the {pack} pack's MCP {noun} {} would not run: {ceiling} does not list {them} \
                 on, and an agent held to its owner's role runs only the servers the role \
                 lists: {}",
                servers.join(", "),
                kind.fix(&format!("list {them}"))
            )
        }
    }
}

/// The MCP servers of the agent's own policy, when it lists them.
fn own_servers(config: &Value) -> Result<Option<HashMap<String, McpServerConfig>>, ApiError> {
    match config.pointer("/policy/mcp_servers") {
        None | Some(Value::Null) => Ok(None),
        Some(raw) => serde_json::from_value(raw.clone()).map(Some).map_err(|e| {
            ApiError::Conflict(format!(
                "the agent's MCP servers cannot be read ({e}); fix them in its MCP settings first"
            ))
        }),
    }
}

/// The servers of the owner's policy that run for the agent while its own
/// policy lists none, for its own policy to list once the pack's are added
/// to it: an own policy that lists servers replaces the owner's. A server
/// given secrets or the owner's chats is left out: from the owner's policy
/// it does not start, and listed in the agent's own it would get them.
fn kept_of_owner(owner: &Policy) -> HashMap<String, McpServerConfig> {
    owner
        .mcp_servers
        .iter()
        .filter(|(_, server)| !server.uses_secrets() && !server.chats)
        .map(|(name, server)| (name.clone(), server.clone()))
        .collect()
}

/// The agent's own MCP servers with the pack's added.
#[derive(Debug, Clone)]
pub struct Servers {
    pub servers: HashMap<String, McpServerConfig>,
    pub added: Vec<String>,
    pub kept: Vec<String>,
    pub chats_off: Vec<String>,
}

/// `own` with the MCP servers of the pack `pack` added. A server is added
/// with `chats` off, whatever the pack says: only the owner turns them on.
/// One the agent has of the same name is kept as it is, its `chats` with it,
/// when it runs as the pack's does; one that does not is refused.
pub fn add_servers(
    mut own: HashMap<String, McpServerConfig>,
    servers: &BTreeMap<String, McpServerConfig>,
    pack: &str,
) -> Result<Servers, String> {
    let mut added = Vec::new();
    let mut kept = Vec::new();
    let mut chats_off = Vec::new();
    for (name, server) in servers {
        match own.get(name) {
            Some(there) => {
                let mut wanted = server.clone();
                wanted.chats = there.chats;
                if !there.runs_as(&wanted) {
                    return Err(format!(
                        "the agent has an MCP server named {name} that is not the {pack} \
                         pack's: rename or remove it in the agent's MCP settings first"
                    ));
                }
                if server.chats && !there.chats {
                    chats_off.push(name.clone());
                }
                kept.push(name.clone());
            }
            None => {
                let mut put = server.clone();
                put.chats = false;
                if server.chats {
                    chats_off.push(name.clone());
                }
                own.insert(name.clone(), put);
                added.push(name.clone());
            }
        }
    }
    Ok(Servers {
        servers: own,
        added,
        kept,
        chats_off,
    })
}

/// Restart agent `id` for `by`, when it runs, saying `why` in the audit
/// log.
async fn restart(state: &AppState, by: UserId, id: AgentId, why: Value) -> Restart {
    if !state.registry.is_registered(id).await {
        return Restart {
            restarted: false,
            error: None,
        };
    }
    if let Err(e) = crate::api::agents::stop_agent(state, id, by, why).await {
        return Restart {
            restarted: false,
            error: Some(format!("it could not be stopped: {e}")),
        };
    }
    match crate::api::agents::start_agent(state, id, crate::api::agents::StartBy::User(by)).await {
        Ok(()) => Restart {
            restarted: true,
            error: None,
        },
        Err(e) => Restart {
            restarted: false,
            error: Some(format!(
                "it was stopped and could not be started: {}",
                e.error
            )),
        },
    }
}

/// The skills just placed in `workspace` taken out again.
async fn unplace(workspace: std::path::PathBuf, folders: Vec<String>) {
    let _ = tokio::task::spawn_blocking(move || {
        for folder in folders {
            let _ = crate::skill_install::remove(&workspace, &folder);
        }
    })
    .await;
}

/// `PUT /agents/{id}/packs/{name}`.
pub async fn enable(
    State(state): State<AppState>,
    user: AuthedUser,
    Path((id, name)): Path<(String, String)>,
) -> Result<Json<EnableView>, ApiError> {
    user.must_operate("enabling a pack for an agent")?;
    let agent = agent_of(&state, &id).await?;
    let record = state.mounts.packs.record(&name).ok_or(ApiError::NotFound)?;
    let manifest = record.manifest.clone();
    let _changing = CHANGING.lock().await;
    // As it is now that no other change is under way.
    let agent = repo::find_by_id(&state.db, agent.id)
        .await?
        .ok_or(ApiError::NotFound)?;
    if let Some(enabled) = enabled_of(&agent.config).remove(&name) {
        return Ok(Json(EnableView {
            pack: name,
            version: enabled.version,
            changed: false,
            skills: Vec::new(),
            kept_skills: Vec::new(),
            limits: Vec::new(),
            mcp_servers: Vec::new(),
            kept_mcp_servers: Vec::new(),
            mcp_turned_on: false,
            chats_off: Vec::new(),
            mcp_servers_off: BTreeMap::new(),
            restart: Restart {
                restarted: false,
                error: None,
            },
        }));
    }

    let multi_user = state.trusted_proxies.is_some();
    let clamped = policy_resolver::clamps(&state.db, agent.owner_id, multi_user).await;
    let owner = policy_resolver::for_owner(&state.db, &agent).await;
    if clamped {
        let short = below(&owner.resource_limits, &manifest.limits);
        if !short.is_empty() {
            let (ceiling, kind) = ceiling_of(&state, &agent).await;
            return Err(ApiError::Forbidden(refusal(&name, &short, &ceiling, kind)));
        }
        if let Some(short) = mcp_short(&owner, &manifest.mcp_servers) {
            let (ceiling, kind) = ceiling_of(&state, &agent).await;
            return Err(ApiError::Forbidden(mcp_refusal(
                &name, &short, &ceiling, kind,
            )));
        }
    }
    if let Some(need) = manifest.limits.memory_mb {
        let cap = std::sync::Arc::clone(&state.agents_memory);
        let total = tokio::task::spawn_blocking(move || cap.reading())
            .await
            .map_err(joined)?
            .and_then(|reading| reading.limit_bytes)
            .map(|bytes| bytes / (1024 * 1024));
        if let Some(total) = total.filter(|total| *total < need) {
            return Err(ApiError::Forbidden(format!(
                "the {name} pack needs memory_mb {need}, and [agents] memory_total_mb caps all \
                 agents together at {total} MB: raise it in config.toml first"
            )));
        }
    }
    let policy = policy_resolver::for_session(&state.db, &agent, multi_user).await;
    let raised = below(&policy.resource_limits, &manifest.limits);
    let servers = if manifest.mcp_servers.is_empty() {
        None
    } else {
        let own = own_servers(&agent.config)?.unwrap_or_else(|| kept_of_owner(&owner));
        Some(add_servers(own, &manifest.mcp_servers, &name).map_err(ApiError::Conflict)?)
    };
    // The pack's servers run only with MCP on: enabling turns it on in the
    // agent's own policy, which a role that does not allow it was refused
    // for above.
    let mcp_turned_on = servers.is_some() && !policy.permissions.can_use_mcp;

    let host = state.mounts.packs.clone();
    let skills = tokio::task::spawn_blocking(move || host.read_skills(&record))
        .await
        .map_err(joined)?
        .map_err(|why| ApiError::Conflict(format!("the pack's skills cannot be placed: {why}")))?;
    let workspace = crate::api::agents::workspace_for(&state, agent.id);
    let placed = if skills.is_empty() {
        Placed::default()
    } else {
        crate::workspace::ensure(&workspace)
            .await
            .map_err(|e| ApiError::Internal(format!("workspace: {e}")))?;
        let at = workspace.clone();
        tokio::task::spawn_blocking(move || packs::place_skills(&at, &skills))
            .await
            .map_err(joined)?
            .map_err(|why| {
                ApiError::Conflict(format!("the pack's skills were not placed: {why}"))
            })?
    };

    let enabled = Enabled {
        version: manifest.version.clone(),
        enabled_at: Utc::now(),
        enabled_by: user.id.to_string(),
        skills: placed.written.clone(),
        mcp_servers: servers
            .as_ref()
            .map(|s| s.added.clone())
            .unwrap_or_default(),
        mcp_turned_on,
    };
    let written = repo::update_config(&state.db, agent.id, None, |current| {
        let mut config = current.as_object().cloned().unwrap_or_default();
        if !raised.is_empty() || servers.is_some() {
            let mut own = config
                .get("policy")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if !raised.is_empty() {
                let mut limits = own
                    .get("resource_limits")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                for limit in &raised {
                    limits.insert(limit.limit.into(), json!(limit.to));
                }
                own.insert("resource_limits".into(), Value::Object(limits));
            }
            if let Some(servers) = &servers {
                let listed = serde_json::to_value(&servers.servers)
                    .map_err(|e| ApiError::Internal(e.to_string()))?;
                own.insert("mcp_servers".into(), listed);
                let mut permissions = own
                    .get("permissions")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                permissions.insert("can_use_mcp".into(), Value::Bool(true));
                own.insert("permissions".into(), Value::Object(permissions));
            }
            let own = Value::Object(own);
            // As `PATCH /agents/{id}` checks it: an override the resolver
            // dropped would drop its restrictions too.
            crate::api::agents::check_policy_override(&own)?;
            config.insert("policy".into(), own);
        }
        let mut packs = config
            .get(CONFIG_KEY)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        packs.insert(
            name.clone(),
            serde_json::to_value(&enabled).map_err(|e| ApiError::Internal(e.to_string()))?,
        );
        config.insert(CONFIG_KEY.into(), Value::Object(packs));
        Ok::<_, ApiError>(Value::Object(config))
    })
    .await;
    let updated = match written {
        Ok(Ok(updated)) => updated,
        Ok(Err(e)) => {
            unplace(workspace, placed.written).await;
            return Err(e);
        }
        Err(e) => {
            unplace(workspace, placed.written).await;
            return Err(e.into());
        }
    };
    let (added, kept, chats_off) = servers
        .map(|s| (s.added, s.kept, s.chats_off))
        .unwrap_or_default();
    audit::record_agent_action(
        &state.db,
        user.id,
        agent.id,
        "pack.enabled",
        json!({
            "pack": name,
            "version": manifest.version,
            "skills": placed.written,
            "kept_skills": placed.kept,
            "limits": raised,
            "mcp_servers": added,
            "kept_mcp_servers": kept,
            "mcp_turned_on": mcp_turned_on,
            "chats_off": chats_off,
        }),
    )
    .await;

    let after = policy_resolver::for_session(&state.db, &updated, multi_user).await;
    let mcp_servers_off = manifest
        .mcp_servers
        .keys()
        .filter_map(|server| {
            let why = if !after.permissions.can_use_mcp {
                "MCP is off for the agent (can_use_mcp): its owner turns it on in the agent's \
                 MCP settings"
            } else if !after.mcp_servers.contains_key(server) {
                "the owner's role does not list an MCP server of this name, which the agents \
                 of its people need"
            } else {
                return None;
            };
            Some((server.clone(), why.to_string()))
        })
        .collect();
    let restart = restart(
        &state,
        user.id,
        agent.id,
        json!({"reason": "pack.enabled", "pack": name}),
    )
    .await;
    Ok(Json(EnableView {
        pack: name,
        version: manifest.version,
        changed: true,
        skills: placed.written,
        kept_skills: placed.kept,
        limits: raised,
        mcp_servers: added,
        kept_mcp_servers: kept,
        mcp_turned_on,
        chats_off,
        mcp_servers_off,
        restart,
    }))
}

/// `DELETE /agents/{id}/packs/{name}`.
pub async fn disable(
    State(state): State<AppState>,
    user: AuthedUser,
    Path((id, name)): Path<(String, String)>,
) -> Result<Json<DisableView>, ApiError> {
    user.must_operate("disabling a pack for an agent")?;
    let agent = agent_of(&state, &id).await?;
    let _changing = CHANGING.lock().await;
    let agent = repo::find_by_id(&state.db, agent.id)
        .await?
        .ok_or(ApiError::NotFound)?;
    let enabled = enabled_of(&agent.config)
        .remove(&name)
        .ok_or(ApiError::NotFound)?;

    // The skills first: one that cannot be taken out leaves the pack
    // enabled, to be disabled again.
    let workspace = crate::api::agents::workspace_for(&state, agent.id);
    let folders = enabled.skills.clone();
    let (removed, gone) = tokio::task::spawn_blocking(move || {
        let mut removed = Vec::new();
        let mut gone = Vec::new();
        for folder in folders {
            match crate::skill_install::remove(&workspace, &folder) {
                Ok(true) => removed.push(folder),
                Ok(false) => gone.push(folder),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => gone.push(folder),
                Err(e) => return Err(format!("skills/{folder}/ could not be taken out: {e}")),
            }
        }
        Ok((removed, gone))
    })
    .await
    .map_err(joined)?
    .map_err(ApiError::Conflict)?;

    let servers = enabled.mcp_servers.clone();
    let written = repo::update_config(&state.db, agent.id, None, |current| {
        let mut config = current.as_object().cloned().unwrap_or_default();
        if let Some(listed) = config
            .get_mut("policy")
            .and_then(Value::as_object_mut)
            .and_then(|own| own.get_mut("mcp_servers"))
            .and_then(Value::as_object_mut)
        {
            for server in &servers {
                listed.remove(server);
            }
        }
        let mut packs = config
            .get(CONFIG_KEY)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        packs.remove(&name);
        if packs.is_empty() {
            config.remove(CONFIG_KEY);
        } else {
            config.insert(CONFIG_KEY.into(), Value::Object(packs));
        }
        Ok::<_, std::convert::Infallible>(Value::Object(config))
    })
    .await?;
    let Ok(updated) = written;
    // Left on, as the limits are left raised.
    let mcp_left_on = enabled.mcp_turned_on
        && updated.config.pointer("/policy/permissions/can_use_mcp") == Some(&Value::Bool(true));
    audit::record_agent_action(
        &state.db,
        user.id,
        agent.id,
        "pack.disabled",
        json!({
            "pack": name,
            "version": enabled.version,
            "skills": removed,
            "skills_gone": gone,
            "mcp_servers": enabled.mcp_servers,
            "mcp_left_on": mcp_left_on,
        }),
    )
    .await;
    let restart = restart(
        &state,
        user.id,
        agent.id,
        json!({"reason": "pack.disabled", "pack": name}),
    )
    .await;
    Ok(Json(DisableView {
        pack: name,
        skills: removed,
        skills_gone: gone,
        mcp_servers: enabled.mcp_servers,
        mcp_left_on,
        restart,
    }))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;
    use crate::packs::tests::{Host, SETTINGS, SKILL, installed, manifest};
    use lanting_db::repo::agents::NewAgent;

    /// A pack of one skill that needs more than the default limits, with
    /// settings and two MCP servers, one of which would like the owner's
    /// chats.
    fn demo() -> String {
        manifest(
            "demo",
            "skills = [\"SKILL.md\"]\n",
            &format!(
                "[limits]\nmemory_mb = 1536\npids_max = 256\n\n{SETTINGS}\n\
                 [mcp_servers.demo-files]\nbinary = \"demo\"\nargs = [\"files\"]\n\n\
                 [mcp_servers.demo-chats]\nbinary = \"demo\"\nargs = [\"chats\"]\nchats = true\n"
            ),
        )
    }

    struct Setup {
        state: AppState,
        operator: AuthedUser,
        host: Host,
        _root: tempfile::TempDir,
    }

    /// A gateway with the demo pack installed; behind a proxy (`trust`),
    /// everyone's agents are held to their roles.
    async fn setup(trust: bool) -> Setup {
        let (mut state, bootstrap) = crate::auth::tests::state_with(trust).await;
        lanting_db::repo::logins::set_operator(&state.db, bootstrap, true)
            .await
            .expect("operator");
        let host = Host::new();
        host.make("/var/lib/lanting/packs/demo");
        host.write("/var/lib/lanting/packs/demo/SKILL.md", SKILL, 0o644);
        host.make("/opt/lanting/tool");
        host.install("demo", &installed(&demo()).text().expect("record"));
        state.mounts = crate::packs::Mounts::new(Vec::new(), Vec::new(), host.packs());
        let root = tempfile::tempdir().expect("tempdir");
        state.workspace_root = root.path().to_path_buf();
        Setup {
            state,
            operator: AuthedUser {
                id: bootstrap,
                display_name: "lanting".into(),
                operator: true,
            },
            host,
            _root: root,
        }
    }

    async fn agent_of_user(
        state: &AppState,
        owner: UserId,
        team: Option<lanting_core::TeamId>,
    ) -> Agent {
        repo::create(
            &state.db,
            NewAgent {
                owner_id: owner,
                team_id: team,
                name: "helper",
                config: json!({}),
            },
        )
        .await
        .expect("agent")
    }

    /// A user with the seeded role `role` in a team of their own, and the
    /// team.
    async fn in_role(state: &AppState, role: &str) -> (UserId, lanting_core::TeamId) {
        use lanting_db::repo::{roles, team_memberships, teams, users};
        let db = &state.db;
        let user = users::create(db, users::NewUser { display_name: "m" })
            .await
            .expect("user");
        let team = teams::create(db, teams::NewTeam { name: "Sales" })
            .await
            .expect("team");
        let role = roles::find_by_team_and_name(db, None, role)
            .await
            .expect("lookup")
            .expect("seeded role");
        team_memberships::add(db, user.id, team.id, role.id)
            .await
            .expect("membership");
        (user.id, team.id)
    }

    fn skills_dir(state: &AppState, agent: &Agent) -> std::path::PathBuf {
        crate::api::agents::workspace_for(state, agent.id).join("skills")
    }

    async fn config_of(state: &AppState, agent: &Agent) -> Value {
        repo::find_by_id(&state.db, agent.id)
            .await
            .expect("find")
            .expect("agent")
            .config
    }

    fn on(agent: &Agent) -> Path<(String, String)> {
        Path((agent.id.to_string(), "demo".into()))
    }

    #[tokio::test]
    async fn only_the_operator_sees_packs_and_changes_them() {
        let s = setup(false).await;
        let agent = agent_of_user(&s.state, s.operator.id, None).await;
        let someone = AuthedUser {
            operator: false,
            ..s.operator.clone()
        };
        let forbidden = |e: ApiError| assert!(matches!(e, ApiError::Forbidden(_)), "{e:?}");
        forbidden(
            list(State(s.state.clone()), someone.clone())
                .await
                .expect_err("list"),
        );
        forbidden(
            settings_put(
                State(s.state.clone()),
                someone.clone(),
                Path("demo".into()),
                Json([("level".to_string(), SettingValue::Int(2))].into()),
            )
            .await
            .expect_err("settings"),
        );
        forbidden(
            enable(State(s.state.clone()), someone.clone(), on(&agent))
                .await
                .expect_err("enable"),
        );
        forbidden(
            disable(State(s.state.clone()), someone, on(&agent))
                .await
                .expect_err("disable"),
        );
        assert!(config_of(&s.state, &agent).await.get(CONFIG_KEY).is_none());
    }

    #[tokio::test]
    async fn enabling_places_the_skill_raises_the_limits_and_adds_the_servers_without_chats() {
        let s = setup(false).await;
        let agent = agent_of_user(&s.state, s.operator.id, None).await;
        let Json(done) = enable(State(s.state.clone()), s.operator.clone(), on(&agent))
            .await
            .expect("enabled");
        assert!(done.changed);
        assert_eq!(done.skills, ["demo"]);
        assert!(done.kept_skills.is_empty());
        assert_eq!(
            done.limits,
            [
                Limit {
                    limit: "memory_mb",
                    from: 512,
                    to: 1536
                },
                Limit {
                    limit: "pids_max",
                    from: 64,
                    to: 256
                }
            ]
        );
        assert_eq!(done.mcp_servers, ["demo-chats", "demo-files"]);
        assert_eq!(done.chats_off, ["demo-chats"]);
        assert!(done.mcp_turned_on, "MCP was off for the agent");
        assert!(
            done.mcp_servers_off.is_empty(),
            "{:?}",
            done.mcp_servers_off
        );
        assert!(!done.restart.restarted, "it was not running");
        assert_eq!(
            std::fs::read_to_string(skills_dir(&s.state, &agent).join("demo/SKILL.md")).unwrap(),
            SKILL
        );

        let config = config_of(&s.state, &agent).await;
        let policy = &config["policy"];
        assert_eq!(policy["resource_limits"]["memory_mb"], 1536);
        assert_eq!(policy["resource_limits"]["pids_max"], 256);
        assert_eq!(
            policy["mcp_servers"]["demo-chats"]["args"],
            json!(["chats"])
        );
        assert!(
            policy["mcp_servers"]["demo-chats"].get("chats").is_none(),
            "the owner's chats are never turned on for them: {policy}"
        );
        assert_eq!(policy["permissions"]["can_use_mcp"], true);
        let session = policy_resolver::for_session(
            &s.state.db,
            &repo::find_by_id(&s.state.db, agent.id)
                .await
                .unwrap()
                .unwrap(),
            false,
        )
        .await;
        assert!(!session.mcp_servers["demo-chats"].chats);
        assert!(session.permissions.can_use_mcp);
        assert_eq!(session.resource_limits.memory_mb, 1536);
        let enabled = &enabled_of(&config)["demo"];
        assert_eq!(enabled.version, "0.1.0");
        assert_eq!(enabled.skills, ["demo"]);
        assert_eq!(enabled.mcp_servers, ["demo-chats", "demo-files"]);
        assert!(enabled.mcp_turned_on);

        // Enabled already: nothing more is done.
        let Json(again) = enable(State(s.state.clone()), s.operator.clone(), on(&agent))
            .await
            .expect("again");
        assert!(!again.changed);

        // The packs page lists the agent.
        let Json(page) = list(State(s.state.clone()), s.operator.clone())
            .await
            .expect("list");
        assert_eq!(page.packs.len(), 1);
        let pack = &page.packs[0];
        assert_eq!(pack.agents.len(), 1);
        assert_eq!(pack.agents[0].id, agent.id.to_string());
        assert!(!pack.agents[0].outdated);
        assert!(page.missing.is_empty());
    }

    #[tokio::test]
    async fn the_owner_s_chats_stay_as_the_owner_set_them() {
        let s = setup(false).await;
        let agent = agent_of_user(&s.state, s.operator.id, None).await;
        repo::update_config(&s.state.db, agent.id, None, |_| {
            Ok::<_, std::convert::Infallible>(json!({
                "policy": {"mcp_servers": {
                    "demo-chats": {"binary": "demo", "args": ["chats"], "chats": true}
                }}
            }))
        })
        .await
        .expect("config")
        .unwrap();
        let Json(done) = enable(State(s.state.clone()), s.operator.clone(), on(&agent))
            .await
            .expect("enabled");
        assert_eq!(done.kept_mcp_servers, ["demo-chats"]);
        assert_eq!(done.mcp_servers, ["demo-files"]);
        assert!(done.chats_off.is_empty());
        let config = config_of(&s.state, &agent).await;
        assert_eq!(config["policy"]["mcp_servers"]["demo-chats"]["chats"], true);

        // Disabling removes only what enabling added.
        let Json(undone) = disable(State(s.state.clone()), s.operator.clone(), on(&agent))
            .await
            .expect("disabled");
        assert_eq!(undone.mcp_servers, ["demo-files"]);
        let config = config_of(&s.state, &agent).await;
        assert!(config["policy"]["mcp_servers"].get("demo-files").is_none());
        assert_eq!(config["policy"]["mcp_servers"]["demo-chats"]["chats"], true);
    }

    #[test]
    fn servers_are_added_with_the_chats_off_and_one_of_the_same_name_must_run_as_it() {
        let pack = installed(&demo()).manifest.mcp_servers;
        let added = add_servers(HashMap::new(), &pack, "demo").expect("added");
        assert!(added.servers.values().all(|s| !s.chats));
        assert_eq!(added.chats_off, ["demo-chats"]);
        let mut other: HashMap<String, McpServerConfig> = HashMap::new();
        let mut elsewhere = pack["demo-files"].clone();
        elsewhere.args = vec!["everything".into()];
        other.insert("demo-files".into(), elsewhere);
        let e = add_servers(other, &pack, "demo").expect_err("another server");
        assert!(
            e.contains("demo-files") && e.contains("not the demo pack's"),
            "{e}"
        );
    }

    #[test]
    fn limits_below_what_a_pack_needs_are_found_and_no_limit_is_never_below() {
        let limits = ResourceLimits {
            memory_mb: 2048,
            cpu_cores: 1.0,
            pids_max: 0,
        };
        let needs = PackLimits {
            memory_mb: Some(4096),
            pids_max: Some(256),
        };
        assert_eq!(
            below(&limits, &needs),
            [Limit {
                limit: "memory_mb",
                from: 2048,
                to: 4096
            }]
        );
        assert!(below(&limits, &PackLimits::default()).is_empty());
    }

    #[tokio::test]
    async fn a_least_above_the_owner_s_role_is_refused_saying_which() {
        let s = setup(true).await;
        let (member, team) = in_role(&s.state, "member").await;
        let agent = agent_of_user(&s.state, member, Some(team)).await;
        let e = enable(State(s.state.clone()), s.operator.clone(), on(&agent))
            .await
            .expect_err("refused");
        let why = match e {
            ApiError::Forbidden(why) => why,
            other => panic!("{other:?}"),
        };
        assert!(why.contains("memory_mb 1536"), "{why}");
        assert!(why.contains("role member in the team Sales"), "{why}");
        assert!(why.contains("raise the limits in that role first"), "{why}");
        assert!(!skills_dir(&s.state, &agent).join("demo").exists());
        assert!(config_of(&s.state, &agent).await.get(CONFIG_KEY).is_none());

        // An owner in no team has the defaults.
        let lone = lanting_db::repo::users::create(
            &s.state.db,
            lanting_db::repo::users::NewUser { display_name: "l" },
        )
        .await
        .expect("user");
        let agent = agent_of_user(&s.state, lone.id, None).await;
        let e = enable(State(s.state.clone()), s.operator.clone(), on(&agent))
            .await
            .expect_err("refused");
        assert!(e.to_string().contains("an owner in no team"), "{e}");
    }

    /// A user in a team of their own, Sales, with a role of it, sales, of
    /// the seeded member role's policy as `change` changes it, its limits
    /// raised to the demo pack's least; and the team and the role.
    async fn in_sales(
        state: &AppState,
        change: impl FnOnce(&mut Policy),
    ) -> (UserId, lanting_core::TeamId, lanting_core::RoleId) {
        use lanting_db::repo::{roles, team_memberships, teams, users};
        let db = &state.db;
        let mut policy = roles::find_by_team_and_name(db, None, "member")
            .await
            .expect("lookup")
            .expect("seeded role")
            .policy;
        policy.resource_limits.memory_mb = 2048;
        policy.resource_limits.pids_max = 512;
        change(&mut policy);
        let user = users::create(db, users::NewUser { display_name: "m" })
            .await
            .expect("user");
        let team = teams::create(db, teams::NewTeam { name: "Sales" })
            .await
            .expect("team");
        let role = roles::create(
            db,
            roles::NewRole {
                team_id: Some(team.id),
                name: "sales",
                policy: &policy,
            },
        )
        .await
        .expect("role");
        team_memberships::add(db, user.id, team.id, role.id)
            .await
            .expect("membership");
        (user.id, team.id, role.id)
    }

    /// The demo pack's MCP servers as a role lists them: with the owner's
    /// chats off, which a role never gives.
    fn listed(names: &[&str]) -> HashMap<String, McpServerConfig> {
        let pack = installed(&demo()).manifest.mcp_servers;
        names
            .iter()
            .map(|name| {
                let mut server = pack[*name].clone();
                server.chats = false;
                ((*name).to_string(), server)
            })
            .collect()
    }

    fn forbidden(e: ApiError) -> String {
        match e {
            ApiError::Forbidden(why) => why,
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn a_role_with_mcp_off_is_refused_saying_which() {
        let s = setup(true).await;
        let (member, team, _) = in_sales(&s.state, |policy| {
            policy.permissions.can_use_mcp = false;
            policy.mcp_servers = listed(&["demo-chats", "demo-files"]);
        })
        .await;
        let agent = agent_of_user(&s.state, member, Some(team)).await;
        let why = forbidden(
            enable(State(s.state.clone()), s.operator.clone(), on(&agent))
                .await
                .expect_err("refused"),
        );
        assert!(why.contains("does not allow MCP (can_use_mcp)"), "{why}");
        assert!(why.contains("role sales in the team Sales"), "{why}");
        assert!(
            why.contains("turn can_use_mcp on in that role first"),
            "{why}"
        );
        assert!(!skills_dir(&s.state, &agent).join("demo").exists());
        assert!(config_of(&s.state, &agent).await.get(CONFIG_KEY).is_none());
    }

    #[tokio::test]
    async fn a_server_the_role_does_not_list_is_refused_and_one_it_lists_runs() {
        let s = setup(true).await;
        let (member, team, role) = in_sales(&s.state, |policy| {
            policy.permissions.can_use_mcp = true;
            policy.mcp_servers = listed(&["demo-files"]);
        })
        .await;
        let agent = agent_of_user(&s.state, member, Some(team)).await;
        let why = forbidden(
            enable(State(s.state.clone()), s.operator.clone(), on(&agent))
                .await
                .expect_err("refused"),
        );
        assert!(why.contains("MCP server demo-chats would not run"), "{why}");
        assert!(!why.contains("demo-files"), "{why}");
        assert!(why.contains("role sales in the team Sales"), "{why}");
        assert!(why.contains("list it in that role first"), "{why}");
        assert!(config_of(&s.state, &agent).await.get(CONFIG_KEY).is_none());

        // Listed, but off: it does not run either.
        let db = &s.state.db;
        let mut policy = lanting_db::repo::roles::find_by_id(db, role)
            .await
            .unwrap()
            .unwrap()
            .policy;
        policy.mcp_servers = listed(&["demo-chats", "demo-files"]);
        policy.mcp_servers.get_mut("demo-chats").unwrap().enabled = false;
        lanting_db::repo::roles::set_policy(db, role, &policy)
            .await
            .expect("policy");
        let why = forbidden(
            enable(State(s.state.clone()), s.operator.clone(), on(&agent))
                .await
                .expect_err("refused"),
        );
        assert!(why.contains("MCP server demo-chats would not run"), "{why}");

        // Listed and on: enabled, with MCP on in the agent's own policy.
        policy.mcp_servers = listed(&["demo-chats", "demo-files"]);
        lanting_db::repo::roles::set_policy(db, role, &policy)
            .await
            .expect("policy");
        let Json(done) = enable(State(s.state.clone()), s.operator.clone(), on(&agent))
            .await
            .expect("enabled");
        assert!(done.changed);
        assert!(
            done.mcp_servers_off.is_empty(),
            "{:?}",
            done.mcp_servers_off
        );
        let config = config_of(&s.state, &agent).await;
        assert_eq!(config["policy"]["permissions"]["can_use_mcp"], true);
        let session = policy_resolver::for_session(
            db,
            &repo::find_by_id(db, agent.id).await.unwrap().unwrap(),
            true,
        )
        .await;
        assert!(session.permissions.can_use_mcp);
        assert!(session.mcp_servers["demo-files"].enabled);
        assert!(session.mcp_servers["demo-chats"].enabled);
    }

    #[test]
    fn what_keeps_a_pack_s_servers_from_running_is_found() {
        let pack = installed(&demo()).manifest.mcp_servers;
        let mut owner = Policy::default();
        assert_eq!(mcp_short(&owner, &BTreeMap::new()), None);
        owner.permissions.can_use_mcp = false;
        assert_eq!(mcp_short(&owner, &pack), Some(McpShort::Off));
        owner.permissions.can_use_mcp = true;
        assert_eq!(
            mcp_short(&owner, &pack),
            Some(McpShort::Unlisted(vec![
                "demo-chats".into(),
                "demo-files".into()
            ]))
        );
        owner.mcp_servers = listed(&["demo-chats", "demo-files"]);
        assert_eq!(mcp_short(&owner, &pack), None);
    }

    #[tokio::test]
    async fn a_least_above_the_memory_of_all_agents_is_refused() {
        let mut s = setup(false).await;
        let (cap, parent) = crate::agents_memory::test_cap(8192, 0);
        std::fs::write(
            parent.join("memory.max"),
            (1024u64 * 1024 * 1024).to_string(),
        )
        .expect("memory.max");
        s.state.agents_memory = std::sync::Arc::new(cap);
        let agent = agent_of_user(&s.state, s.operator.id, None).await;
        let e = enable(State(s.state.clone()), s.operator.clone(), on(&agent))
            .await
            .expect_err("refused");
        assert!(e.to_string().contains("memory_total_mb"), "{e}");
        assert!(e.to_string().contains("1024 MB"), "{e}");
    }

    #[tokio::test]
    async fn a_skill_folder_taken_is_kept_and_disabling_leaves_it() {
        let s = setup(false).await;
        let agent = agent_of_user(&s.state, s.operator.id, None).await;
        let workspace = crate::api::agents::workspace_for(&s.state, agent.id);
        crate::workspace::ensure(&workspace)
            .await
            .expect("workspace");
        std::fs::create_dir(workspace.join("skills/demo")).expect("mkdir");
        std::fs::write(workspace.join("skills/demo/SKILL.md"), "the agent's").expect("own");
        let Json(done) = enable(State(s.state.clone()), s.operator.clone(), on(&agent))
            .await
            .expect("enabled");
        assert!(done.skills.is_empty());
        assert_eq!(done.kept_skills, ["demo"]);
        let Json(undone) = disable(State(s.state.clone()), s.operator.clone(), on(&agent))
            .await
            .expect("disabled");
        assert!(undone.skills.is_empty() && undone.skills_gone.is_empty());
        assert_eq!(
            std::fs::read_to_string(workspace.join("skills/demo/SKILL.md")).unwrap(),
            "the agent's"
        );
    }

    #[tokio::test]
    async fn disabling_takes_out_the_skill_and_the_servers_and_keeps_the_limits() {
        let s = setup(false).await;
        let agent = agent_of_user(&s.state, s.operator.id, None).await;
        let Json(done) = enable(State(s.state.clone()), s.operator.clone(), on(&agent))
            .await
            .expect("enabled");
        assert!(done.changed);
        let Json(undone) = disable(State(s.state.clone()), s.operator.clone(), on(&agent))
            .await
            .expect("disabled");
        assert_eq!(undone.skills, ["demo"]);
        assert_eq!(undone.mcp_servers, ["demo-chats", "demo-files"]);
        assert!(!skills_dir(&s.state, &agent).join("demo").exists());
        let archived = std::fs::read_dir(
            crate::api::agents::workspace_for(&s.state, agent.id).join(".archive"),
        )
        .unwrap()
        .count();
        assert_eq!(archived, 1);
        let config = config_of(&s.state, &agent).await;
        assert!(config.get(CONFIG_KEY).is_none());
        assert_eq!(config["policy"]["mcp_servers"], json!({}));
        assert_eq!(config["policy"]["resource_limits"]["memory_mb"], 1536);
        assert!(
            undone.mcp_left_on,
            "MCP stays on, as the limits stay raised"
        );
        assert_eq!(config["policy"]["permissions"]["can_use_mcp"], true);
        let e = disable(State(s.state.clone()), s.operator.clone(), on(&agent))
            .await
            .expect_err("not enabled");
        assert!(matches!(e, ApiError::NotFound), "{e:?}");
    }

    #[tokio::test]
    async fn a_pack_removed_while_enabled_is_missing_and_still_disabled() {
        let s = setup(false).await;
        let agent = agent_of_user(&s.state, s.operator.id, None).await;
        let Json(done) = enable(State(s.state.clone()), s.operator.clone(), on(&agent))
            .await
            .expect("enabled");
        assert!(done.changed);
        std::fs::remove_file(s.host.dir().join("demo.toml")).expect("rm");
        assert!(s.state.mounts.packs.reload());
        let Json(page) = list(State(s.state.clone()), s.operator.clone())
            .await
            .expect("list");
        assert!(page.packs.is_empty());
        assert_eq!(page.missing.len(), 1);
        assert_eq!(page.missing[0].name, "demo");
        assert_eq!(page.missing[0].agents[0].id, agent.id.to_string());
        assert!(skills_dir(&s.state, &agent).join("demo/SKILL.md").exists());
        let Json(undone) = disable(State(s.state.clone()), s.operator.clone(), on(&agent))
            .await
            .expect("disabled");
        assert_eq!(undone.skills, ["demo"]);
        assert!(!skills_dir(&s.state, &agent).join("demo").exists());
    }

    #[tokio::test]
    async fn settings_are_set_by_the_keys_the_manifest_declares() {
        let s = setup(false).await;
        s.host.write(
            "/opt/lanting/tool/settings.conf",
            "# How hard it tries.\nlevel=1\n",
            0o644,
        );
        let e = settings_put(
            State(s.state.clone()),
            s.operator.clone(),
            Path("demo".into()),
            Json([("speed".to_string(), SettingValue::Int(2))].into()),
        )
        .await
        .expect_err("undeclared");
        assert!(matches!(e, ApiError::BadRequest(_)), "{e:?}");
        let Json(pack) = settings_put(
            State(s.state.clone()),
            s.operator.clone(),
            Path("demo".into()),
            Json([("level".to_string(), SettingValue::Int(3))].into()),
        )
        .await
        .expect("set");
        let level = pack
            .settings
            .iter()
            .find(|v| v.setting.name == "level")
            .expect("level");
        assert_eq!(level.value, SettingValue::Int(3));
        assert!(level.set);
        assert_eq!(
            std::fs::read_to_string(s.host.at("/opt/lanting/tool/settings.conf")).unwrap(),
            "# How hard it tries.\nlevel=3\n"
        );
        let e = settings_put(
            State(s.state.clone()),
            s.operator.clone(),
            Path("other".into()),
            Json([("level".to_string(), SettingValue::Int(3))].into()),
        )
        .await
        .expect_err("not installed");
        assert!(matches!(e, ApiError::NotFound), "{e:?}");
    }
}
