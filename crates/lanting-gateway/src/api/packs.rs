//! The installed capability packs, their settings, and enabling one for an
//! agent (issue #520). All of it is the gateway operator's: a pack is
//! installed on the host with `lanting pack`, never from here, and this
//! installs nothing.
//!
//! - `GET /settings/packs`: the installed packs, their settings with the
//!   values their files give them, and the agents each is enabled for, with
//!   the pack's MCP servers that do not run for each and why; and the packs
//!   agents have enabled that are no longer installed.
//! - `PUT /settings/packs/{name}/settings`: set some of a pack's settings,
//!   in the files its tools read on their next command, while no `lanting
//!   pack` changes the pack.
//! - `GET /agents/{id}/packs/{name}`: what enabling the pack would do, or
//!   why it would be refused, worked out as enabling works it out, for the
//!   operator to see before confirming.
//!
//!   For a pack whose tools need the network from the agent's sandbox
//!   (`network` in its manifest), this, `PUT` and the list say what network
//!   access the agent has ([`Network`]). Enabling is not refused for want
//!   of it and never turns it on: that is the agent owner's to do.
//! - `PUT /agents/{id}/packs/{name}`: enable an installed pack for an agent:
//!   its skills placed in the agent's workspace, the agent's limits raised
//!   to the pack's least where they are lower, MCP turned on in its own
//!   policy (`can_use_mcp`) where the pack has MCP servers and it is off,
//!   and the agent restarted if it runs. The pack's MCP servers are written
//!   nowhere: the agent gets them each time its policy is resolved, while
//!   the pack is enabled for it and installed
//!   ([`policy_resolver::add_pack_servers`]). For an agent held to its
//!   owner's role, a least above what the role allows, MCP off in the role,
//!   or a server of the pack's the role does not list as the pack has it,
//!   is refused, saying which; so is a least above `[agents]
//!   memory_total_mb`, and a server of the same name that runs otherwise,
//!   of the agent's own, of another pack enabled for it, or of its owner's
//!   policy where that is the agent's.
//! - `DELETE /agents/{id}/packs/{name}`: disable it: the skills enabling
//!   placed taken out (to `.archive/`, as removed skills are), the pack's
//!   MCP servers gone with it, the limits and `can_use_mcp` left as they
//!   are, and the agent restarted if it runs.
//!
//! What enabling did is kept in the agent's config, under `packs`
//! ([`CONFIG_KEY`]), by pack ([`Enabled`]): that the pack is enabled, which
//! gives the agent its servers, and the folders of `skills/` it placed,
//! which disabling takes out, with no need of the pack's manifest: a pack
//! removed from the host while enabled is shown as missing, gives no
//! servers, keeps its skills, and is disabled the same way. It is in the
//! config rather than a table of its own because it changes in the same
//! write as the agent's policy, goes with the agent when the agent is
//! deleted, and needs no migration. Only this module writes it: `PATCH
//! /agents/{id}` refuses to.

use std::collections::{BTreeMap, HashMap};
use std::str::FromStr as _;

use axum::Json;
use axum::extract::{Path, State};
use chrono::{DateTime, Utc};
use lanting_core::pack::{
    Description, InstalledPack, PackLimits, PackManifest, PackSetting, PackSource, PackTmpfs,
    SettingValue, Signature,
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

/// What an agent's tools reach of the network from its sandbox: the values
/// of `[network] default_egress`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Access {
    /// Nothing.
    Off,
    /// Allowed domains, through the egress proxy: each new one waits for
    /// the owner's answer.
    Allowlist,
    /// Every public address.
    All,
}

impl Access {
    /// Of the policy `policy`, as resolved.
    pub fn of(policy: &Policy) -> Self {
        let net = &policy.network_policy;
        if !(policy.permissions.can_access_network && net.egress_allowed) {
            Self::Off
        } else if net.egress_proxy {
            Self::Allowlist
        } else {
            Self::All
        }
    }
}

/// The network access of an agent, for a pack whose tools need it
/// (`network` in its manifest). Enabling a pack neither changes it nor is
/// refused for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Network {
    /// As the agent's policy is resolved now, which its next start goes by.
    pub access: Access,
    /// Whether the agent's owner may turn it on: false where the agent is
    /// held to its owner's role and that allows no network access.
    pub permitted: bool,
}

/// The network access of `agent`, whose policy, resolved, is `policy`, held
/// to its owner's role or not (`clamped`).
async fn network_of(state: &AppState, agent: &Agent, policy: &Policy, clamped: bool) -> Network {
    let access = Access::of(policy);
    // What it has, its owner may turn on.
    let permitted = access != Access::Off
        || !clamped
        || Access::of(&policy_resolver::for_owner(&state.db, agent).await) != Access::Off;
    Network { access, permitted }
}

/// [`network_of`] `agent` as it is now, for the pack of `manifest`; `None`
/// when its tools do not need the network.
async fn network_for(state: &AppState, agent: &Agent, manifest: &PackManifest) -> Option<Network> {
    if !manifest.network {
        return None;
    }
    let multi_user = state.trusted_proxies.is_some();
    let clamped = policy_resolver::clamps(&state.db, agent.owner_id, multi_user).await;
    let policy = policy_resolver::resolve(&state.db, agent, multi_user, None).await;
    Some(network_of(state, agent, &policy, clamped).await)
}

/// The packs enabled for the agent of `config` whose tools need the
/// network, of those installed (`installed`).
pub fn needing_network(config: &Value, installed: &packs::Installed) -> Vec<String> {
    enabled_of(config)
        .into_keys()
        .filter(|name| installed.get(name).is_some_and(|r| r.manifest.network))
        .collect()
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
    /// The pack's MCP servers that do not run for the agent, and why, as
    /// its policy is resolved now: such as one of the same name, the
    /// agent's own, its owner's or another pack's, that runs in its place.
    /// None for a pack not installed, which gives no servers.
    pub mcp_servers_off: BTreeMap<String, String>,
    /// The agent's network access, for a pack whose tools need it.
    pub network: Option<Network>,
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
    /// Its tools need the network from the agent's sandbox.
    pub network: bool,
    pub skills: Vec<String>,
    /// Every agent's sandbox has them, whether the pack is enabled for it
    /// or not.
    pub mounts: Vec<String>,
    /// The tmpfs mounts it asks for in every agent's sandbox; config.toml's
    /// `[[tmpfs_mounts]]` wins at the same path.
    pub tmpfs: Vec<PackTmpfs>,
    pub mcp_servers: Vec<ServerView>,
    pub settings: Vec<SettingView>,
    /// Why a settings file could not be read.
    pub settings_problems: Vec<String>,
    pub agents: Vec<AgentUsing>,
    /// A newer release of the pack, as its tag, that the gateway's daily
    /// look found (not with `update_check = false`, nor for a pack
    /// installed from a file): `lanting pack update` installs it, on the
    /// host.
    pub newer: Option<String>,
}

/// A pack enabled for agents that is not installed any more: it gives them
/// no MCP servers, and its skills stay in their workspaces until it is
/// disabled.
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
    /// The pack's MCP servers that run for the agent, as its policy is
    /// resolved now.
    pub mcp_servers: Vec<String>,
    /// The pack's MCP servers the agent's own MCP settings define already,
    /// as the pack has them: they run as the agent has them, the owner's
    /// chats switch with them.
    pub kept_mcp_servers: Vec<String>,
    /// Whether MCP was turned on for the agent (`can_use_mcp`, in its own
    /// policy), for the pack's MCP servers: it was off.
    pub mcp_turned_on: bool,
    /// Those of the pack's MCP servers that would like the owner's chats and
    /// do not have them: only the agent's owner turns them on, with an entry
    /// of the server's name in the agent's MCP settings.
    pub chats_off: Vec<String>,
    /// The pack's MCP servers that do not run for the agent, and why.
    pub mcp_servers_off: BTreeMap<String, String>,
    /// The agent's network access, which enabling leaves as it is, for a
    /// pack whose tools need it.
    pub network: Option<Network>,
    pub restart: Restart,
}

impl EnableView {
    /// For a pack enabled at `version` already: nothing done.
    fn unchanged(pack: String, version: String, network: Option<Network>) -> Self {
        Self {
            pack,
            version,
            changed: false,
            skills: Vec::new(),
            kept_skills: Vec::new(),
            limits: Vec::new(),
            mcp_servers: Vec::new(),
            kept_mcp_servers: Vec::new(),
            mcp_turned_on: false,
            chats_off: Vec::new(),
            mcp_servers_off: BTreeMap::new(),
            network,
            restart: Restart {
                restarted: false,
                error: None,
            },
        }
    }
}

/// What disabling a pack for an agent did.
#[derive(Debug, Clone, Serialize)]
pub struct DisableView {
    pub pack: String,
    /// The folders of `skills/` taken out, to `.archive/`.
    pub skills: Vec<String>,
    /// Those enabling placed that were gone already.
    pub skills_gone: Vec<String>,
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
    let installed = state.mounts.packs.snapshot();
    let multi_user = state.trusted_proxies.is_some();
    let mut using: BTreeMap<String, Vec<AgentUsing>> = BTreeMap::new();
    for agent in repo::list_all(&state.db).await? {
        let enabled = enabled_of(&agent.config);
        let goes_by_policy = enabled.keys().any(|name| {
            installed.get(name).is_some_and(|record| {
                record.manifest.network || !record.manifest.mcp_servers.is_empty()
            })
        });
        // Resolved once for the agent, for all its packs.
        let resolved = if goes_by_policy {
            let clamped = policy_resolver::clamps(&state.db, agent.owner_id, multi_user).await;
            let policy =
                policy_resolver::resolve(&state.db, &agent, multi_user, Some(&*installed)).await;
            let own = crate::secrets::own_mcp_servers(&agent.config, &policy);
            let network = network_of(state, &agent, &policy, clamped).await;
            Some((policy, own, clamped, network))
        } else {
            None
        };
        for (name, enabled) in enabled {
            let record = installed.get(&name);
            let mcp_servers_off = match (record, &resolved) {
                (Some(record), Some((policy, own, clamped, _))) => {
                    servers_off(policy, own, &record.manifest.mcp_servers, *clamped)
                }
                _ => BTreeMap::new(),
            };
            let network = match (record, &resolved) {
                (Some(record), Some((.., network))) if record.manifest.network => Some(*network),
                _ => None,
            };
            using.entry(name).or_default().push(AgentUsing {
                id: agent.id.to_string(),
                name: agent.name.clone(),
                owner_id: agent.owner_id.to_string(),
                outdated: record.is_some_and(|r| r.manifest.version != enabled.version),
                version: enabled.version,
                enabled_at: enabled.enabled_at,
                mcp_servers_off,
                network,
            });
        }
    }
    let host = state.mounts.packs.clone();
    let mut views = tokio::task::spawn_blocking(move || {
        installed
            .values()
            .map(|record| pack_view(&host, record))
            .collect::<Vec<_>>()
    })
    .await
    .map_err(joined)?;
    for view in &mut views {
        view.agents = using.remove(&view.name).unwrap_or_default();
        if let PackSource::Release { repository, .. } = &view.source {
            view.newer = state.upgrade.checks.pack_newer(repository, &view.version);
        }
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
        network: manifest.network,
        skills: manifest.skills.clone(),
        mounts: manifest.mounts.iter().map(|m| m.path.clone()).collect(),
        tmpfs: manifest.tmpfs.clone(),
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
        newer: None,
    }
}

/// `PUT /settings/packs/{name}/settings`: a JSON object of the settings to
/// change and their values; the others are left as they are. Written while
/// no `lanting pack` changes the pack, by its record as it is then
/// ([`packs::Packs::set_settings`]): one updated since this began is
/// refused. Audited with the names of the settings set, never their values.
pub async fn settings_put(
    State(state): State<AppState>,
    user: AuthedUser,
    Path(name): Path<String>,
    Json(values): Json<BTreeMap<String, SettingValue>>,
) -> Result<Json<PackView>, ApiError> {
    user.must_operate("a pack's settings")?;
    let seen = state.mounts.packs.record(&name).ok_or(ApiError::NotFound)?;
    if values.is_empty() {
        return Err(ApiError::BadRequest("no setting given".into()));
    }
    let set: Vec<String> = values.keys().cloned().collect();
    let record = {
        let _changing = CHANGING.lock().await;
        let host = state.mounts.packs.clone();
        let wanted = name.clone();
        tokio::task::spawn_blocking(move || host.set_settings(&wanted, &seen, &values))
            .await
            .map_err(joined)?
    };
    let record = record.map_err(|refused| match refused {
        packs::SettingsRefused::Gone => ApiError::NotFound,
        packs::SettingsRefused::Updated(now) => ApiError::Conflict(format!(
            "the {name} pack was updated to {now} meanwhile: look at its settings again"
        )),
        packs::SettingsRefused::Invalid(why) => ApiError::BadRequest(why),
        packs::SettingsRefused::NotWritten(why) => {
            ApiError::Conflict(format!("the settings were not written: {why}"))
        }
    })?;
    let details = json!({
        "pack": name,
        "version": record.manifest.version,
        "settings": set,
    });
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

/// What sets the most an agent held to its owner's role may have, as a
/// refusal names it: what is to be changed for it to have more.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Holder {
    /// The owner's role `role` in the agent's team, `team` (`None` when the
    /// team could not be read).
    Role { role: String, team: Option<String> },
    /// The owner's roles, the most of them applying, for an agent of no
    /// team.
    Roles { roles: Vec<RoleIn> },
    /// The defaults of an owner in no team.
    NoTeam,
    /// The policy of an owner no longer in the agent's team.
    LeftTeam,
    /// A role that could not be told.
    Unknown,
}

/// A role, in a team.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RoleIn {
    pub role: String,
    pub team: String,
}

impl Holder {
    /// As a sentence names it.
    fn text(&self) -> String {
        match self {
            Holder::Role {
                role,
                team: Some(team),
            } => format!("the owner's role {role} in the team {team}"),
            Holder::Role { role, team: None } => {
                format!("the owner's role {role} in the agent's team")
            }
            Holder::Roles { roles } => {
                let roles: Vec<String> = roles
                    .iter()
                    .map(|r| format!("{} in {}", r.role, r.team))
                    .collect();
                format!("the owner's roles ({})", roles.join(", "))
            }
            Holder::NoTeam => "the defaults of an owner in no team".into(),
            Holder::LeftTeam => "the policy of an owner no longer in the agent's team".into(),
            Holder::Unknown => "the owner's role".into(),
        }
    }

    /// What to do first for `change` (such as "raise the limits") to be
    /// made.
    fn fix(&self, change: &str) -> String {
        match self {
            Holder::Role { .. } => format!("{change} in that role first"),
            Holder::Roles { .. } => format!("{change} in one of those roles first"),
            Holder::NoTeam => "give the owner a role in a team that allows it first".into(),
            Holder::LeftTeam => "add the owner to the team again first".into(),
            Holder::Unknown => format!("{change} in the owner's role first"),
        }
    }
}

/// What sets the most the agent may have: the owner's role in the agent's
/// team, or the owner's roles (the most of them applies), or the defaults
/// of an owner in no team.
async fn holder_of(state: &AppState, agent: &Agent) -> Holder {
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
        return match role {
            Some(role) => Holder::Role {
                role: role.name,
                team: team.map(|team| team.name),
            },
            None => Holder::LeftTeam,
        };
    }
    match team_memberships::list_for_user(db, agent.owner_id).await {
        Ok(teams) if teams.is_empty() => Holder::NoTeam,
        Ok(teams) => Holder::Roles {
            roles: teams
                .into_iter()
                .map(|t| RoleIn {
                    role: t.role_name,
                    team: t.team_name,
                })
                .collect(),
        },
        Err(_) => Holder::Unknown,
    }
}

/// The pack `pack` refused for the limits `short`, which `holder` sets.
fn limits_refused(pack: &str, short: &[Limit], holder: Holder) -> Refused {
    let needs: Vec<String> = short
        .iter()
        .map(|l| format!("{} {}", l.limit, l.to))
        .collect();
    let allows: Vec<String> = short
        .iter()
        .map(|l| format!("{} {}", l.limit, l.from))
        .collect();
    let error = format!(
        "the {pack} pack needs {}, more than {} allows ({}): {}",
        needs.join(" and "),
        holder.text(),
        allows.join(" and "),
        holder.fix("raise the limits")
    );
    let limits = short
        .iter()
        .map(|l| Needed {
            limit: l.limit,
            needed: l.to,
            allowed: l.from,
        })
        .collect();
    Refused::forbidden(pack, Reason::RoleLimit { holder, limits }, error)
}

/// What of the owner's policy `owner`, which holds the agent, keeps the MCP
/// servers `servers` of a pack from running for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpShort {
    /// MCP is off in it (`can_use_mcp`).
    Off,
    /// It does not list these servers as the pack has them, or has them off:
    /// an agent held to its owner's role runs only the servers the role
    /// lists, as the role has them.
    Unlisted(Vec<String>),
}

/// What of `owner` keeps the MCP servers `servers` from running for an
/// agent held to it; `None` when nothing does. A server runs only where
/// `owner` lists one of its name, on, that runs as the pack's does, the
/// owner's chats aside ([`policy_resolver::runs_alike`]).
pub fn mcp_short(owner: &Policy, servers: &BTreeMap<String, McpServerConfig>) -> Option<McpShort> {
    if servers.is_empty() {
        return None;
    }
    if !owner.permissions.can_use_mcp {
        return Some(McpShort::Off);
    }
    let unlisted: Vec<String> = servers
        .iter()
        .filter(|(name, server)| {
            !owner
                .mcp_servers
                .get(*name)
                .is_some_and(|listed| listed.enabled && policy_resolver::runs_alike(listed, server))
        })
        .map(|(name, _)| name.clone())
        .collect();
    (!unlisted.is_empty()).then_some(McpShort::Unlisted(unlisted))
}

/// The pack `pack` refused for `short`, which `holder` sets.
fn mcp_refused(pack: &str, short: McpShort, holder: Holder) -> Refused {
    let ceiling = holder.text();
    match short {
        McpShort::Off => {
            let error = format!(
                "the {pack} pack has MCP servers, and {ceiling} does not allow MCP \
                 (can_use_mcp): {}",
                holder.fix("turn can_use_mcp on")
            );
            Refused::forbidden(pack, Reason::RoleMcpOff { holder }, error)
        }
        McpShort::Unlisted(servers) => {
            let (noun, them) = if servers.len() == 1 {
                ("server", "it")
            } else {
                ("servers", "them")
            };
            let error = format!(
                "the {pack} pack's MCP {noun} {} would not run: {ceiling} does not list {them} \
                 on as the pack has {them}, and an agent held to its owner's role runs only the \
                 servers the role lists: {}",
                servers.join(", "),
                holder.fix(&format!("list {them}"))
            );
            Refused::forbidden(pack, Reason::RoleServerMissing { holder, servers }, error)
        }
    }
}

/// The MCP servers of the agent's own policy, when it lists them; why they
/// cannot be read, when they cannot.
fn own_servers(config: &Value) -> Result<Option<HashMap<String, McpServerConfig>>, String> {
    match config.pointer("/policy/mcp_servers") {
        None | Some(Value::Null) => Ok(None),
        Some(raw) => serde_json::from_value(raw.clone()).map(Some).map_err(|e| {
            format!(
                "the agent's MCP servers cannot be read ({e}); fix them in its MCP settings first"
            )
        }),
    }
}

/// The MCP servers of the agent of `config`'s own policy, for enabling the
/// pack `pack`: refused (409) when they cannot be read.
fn own_servers_for(
    config: &Value,
    pack: &str,
) -> Result<HashMap<String, McpServerConfig>, ApiError> {
    own_servers(config)
        .map(Option::unwrap_or_default)
        .map_err(|error| {
            ApiError::from(Refused::conflict(pack, Reason::OwnServersUnreadable, error))
        })
}

/// What the agent has already of a pack's MCP servers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Servers {
    /// Those its own policy defines as the pack does: they run as the agent
    /// has them, the owner's chats switch with them.
    pub kept: Vec<String>,
    /// Those that would like the owner's chats, which the agent's own
    /// policy does not give them.
    pub chats_off: Vec<String>,
}

/// What the agent whose own policy lists the MCP servers `own`, and for
/// which the packs `others` (by pack, their servers) are enabled, has
/// already of the servers `servers` of the pack `pack`. A server of the
/// same name that does not run as the pack's does, the owner's chats aside
/// ([`policy_resolver::runs_alike`]), is refused: of the agent's own, it
/// would run in the pack's place; of another pack, one of the two would.
pub fn check_servers(
    own: &HashMap<String, McpServerConfig>,
    others: &BTreeMap<String, BTreeMap<String, McpServerConfig>>,
    servers: &BTreeMap<String, McpServerConfig>,
    pack: &str,
) -> Result<Servers, ApiError> {
    let mut found = Servers::default();
    for (name, server) in servers {
        if let Some(there) = own.get(name) {
            if !policy_resolver::runs_alike(there, server) {
                return Err(ApiError::from(Refused::conflict(
                    pack,
                    Reason::OwnServerDiffers {
                        server: name.clone(),
                    },
                    format!(
                        "the agent has an MCP server named {name} that is not the {pack} \
                         pack's: rename or remove it in the agent's MCP settings first"
                    ),
                )));
            }
            found.kept.push(name.clone());
        }
        for (other, theirs) in others {
            if theirs
                .get(name)
                .is_some_and(|their| !policy_resolver::runs_alike(their, server))
            {
                return Err(ApiError::from(Refused::conflict(
                    pack,
                    Reason::OtherPackServer {
                        other: other.clone(),
                        server: name.clone(),
                    },
                    format!(
                        "the {other} pack, enabled for the agent, has an MCP server named \
                         {name} that is not the {pack} pack's: disable that pack for the agent \
                         first"
                    ),
                )));
            }
        }
        if server.chats && !own.get(name).is_some_and(|there| there.chats) {
            found.chats_off.push(name.clone());
        }
    }
    Ok(found)
}

/// Why the pack's MCP server `name` (`wanted`, as the pack has it) does not
/// run for an agent whose policy, resolved, is `policy`, held to its
/// owner's role or not (`clamped`); `own`, the servers the agent's own
/// settings define as they run ([`crate::secrets::own_mcp_servers`]).
/// `None` when it runs.
pub fn why_off(
    policy: &Policy,
    own: &[String],
    name: &str,
    wanted: &McpServerConfig,
    clamped: bool,
) -> Option<String> {
    if !policy.permissions.can_use_mcp {
        return Some(
            "MCP is off for the agent (can_use_mcp): its owner turns it on in the agent's MCP \
             settings"
                .into(),
        );
    }
    let Some(runs) = policy.mcp_servers.get(name) else {
        return Some(if clamped {
            "the owner's role does not list an MCP server of this name that runs as the \
             pack's does, which an agent held to its owner's role needs"
                .into()
        } else {
            "it is not among the agent's MCP servers: the gateway's operator does not allow it"
                .into()
        });
    };
    if !policy_resolver::runs_alike(runs, wanted) {
        return Some(
            "another MCP server of this name, the agent's own, its owner's or another pack's, \
             runs in its place"
                .into(),
        );
    }
    if !runs.enabled {
        return Some(
            "it is turned off (enabled = false), in the agent's MCP settings or the owner's role"
                .into(),
        );
    }
    if runs.chats && !own.iter().any(|mine| mine == name) {
        return Some(
            "the owner's role gives it the owner's chats, which only the agent's own MCP \
             settings may: it does not start"
                .into(),
        );
    }
    None
}

/// Those of the MCP servers `servers` of a pack that do not run for an
/// agent whose policy, resolved, is `policy`, and why ([`why_off`]).
pub fn servers_off(
    policy: &Policy,
    own: &[String],
    servers: &BTreeMap<String, McpServerConfig>,
    clamped: bool,
) -> BTreeMap<String, String> {
    servers
        .iter()
        .filter_map(|(server, wanted)| {
            why_off(policy, own, server, wanted, clamped).map(|why| (server.clone(), why))
        })
        .collect()
}

/// The first of the MCP servers `servers` of the pack `pack` that a server
/// of the same name of `policy`, the agent's as resolved before the pack is
/// enabled, would run in the place of: one that does not run as the pack's
/// does, the owner's chats aside ([`policy_resolver::runs_alike`]). Those of
/// the agent's own policy and of the other packs enabled for it are
/// refused before ([`check_servers`]), and an owner's role that holds the
/// agent runs only what it lists as the pack has it ([`mcp_short`]): this
/// is the owner's, given an agent not held to it, whose own policy lists no
/// MCP servers of its own.
pub fn owner_shadows(
    policy: &Policy,
    servers: &BTreeMap<String, McpServerConfig>,
    pack: &str,
) -> Result<(), ApiError> {
    for (name, server) in servers {
        if policy
            .mcp_servers
            .get(name)
            .is_some_and(|there| !policy_resolver::runs_alike(there, server))
        {
            return Err(ApiError::from(Refused::conflict(
                pack,
                Reason::OwnerServerDiffers {
                    server: name.clone(),
                },
                format!(
                    "the owner's policy gives the agent an MCP server named {name} that is not \
                     the {pack} pack's, which would run in its place: rename or remove it in \
                     the owner's role first"
                ),
            )));
        }
    }
    Ok(())
}

/// Why the MCP servers `servers`, to be written as the agent's own (its MCP
/// settings), are refused for the agent whose config is `current`: one of
/// them has the name of an MCP server of a pack enabled for it, as
/// installed (`installed`), and does not run as the pack's does, the
/// owner's chats aside ([`policy_resolver::runs_alike`]), so it would run
/// in the pack's place. One the agent has already as it is now is not
/// refused, so that the others may still be changed.
pub fn own_shadows(
    current: &Value,
    installed: &packs::Installed,
    servers: &HashMap<String, McpServerConfig>,
) -> Result<(), String> {
    let before = own_servers(current).ok().flatten().unwrap_or_default();
    for pack in enabled_of(current).into_keys() {
        let Some(record) = installed.get(&pack) else {
            continue;
        };
        for (name, theirs) in &record.manifest.mcp_servers {
            let Some(mine) = servers.get(name) else {
                continue;
            };
            let kept = before.get(name).is_some_and(|old| old.runs_as(mine));
            if !kept && !policy_resolver::runs_alike(mine, theirs) {
                return Err(format!(
                    "the {pack} pack, enabled for the agent, has an MCP server named {name}, \
                     and this one does not run as the pack's does, so it would run in the \
                     pack's place: name it otherwise, or have the gateway's operator disable \
                     the pack for the agent first"
                ));
            }
        }
    }
    Ok(())
}

/// The agent's config `current`, as it is when it is written, with the pack
/// `name` enabled (`enabled`, as its entry of [`CONFIG_KEY`]): its limits
/// below the pack's least `needs` raised to it in the agent's own policy, a
/// limit its own policy does not set being its owner's (`owner`), and, for
/// a pack with MCP servers (`servers`), MCP turned on there where it is off
/// and only then. Nothing else of its own policy is written, so a change
/// made to it since enabling began (`PATCH /agents/{id}`, the agent's MCP
/// settings) stays; nothing at all where nothing is raised or turned on.
/// With the limits raised and whether MCP was turned on.
pub fn enabled_config(
    current: &Value,
    owner: &Policy,
    name: &str,
    needs: &PackLimits,
    servers: bool,
    mut enabled: Enabled,
) -> Result<(Value, Vec<Limit>, bool), ApiError> {
    let mut config = current.as_object().cloned().unwrap_or_default();
    let mut own = config
        .get("policy")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let set = |limit: &str| {
        own.get("resource_limits")
            .and_then(|limits| limits.get(limit))
            .and_then(Value::as_u64)
    };
    let mut has = owner.resource_limits.clone();
    if let Some(memory_mb) = set("memory_mb") {
        has.memory_mb = memory_mb;
    }
    if let Some(pids_max) = set("pids_max").and_then(|n| u32::try_from(n).ok()) {
        has.pids_max = pids_max;
    }
    let raised = below(&has, needs);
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
    let on = own
        .get("permissions")
        .and_then(|permissions| permissions.get("can_use_mcp"))
        .and_then(Value::as_bool)
        .unwrap_or(owner.permissions.can_use_mcp);
    let turned_on = servers && !on;
    if turned_on {
        let mut permissions = own
            .get("permissions")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        permissions.insert("can_use_mcp".into(), Value::Bool(true));
        own.insert("permissions".into(), Value::Object(permissions));
    }
    if !raised.is_empty() || turned_on {
        let own = Value::Object(own);
        // As `PATCH /agents/{id}` checks it: an override the resolver
        // dropped would drop its restrictions too.
        crate::api::agents::check_policy_override(&own)?;
        config.insert("policy".into(), own);
    }
    enabled.mcp_turned_on = turned_on;
    let mut packs = config
        .get(CONFIG_KEY)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    packs.insert(
        name.to_string(),
        serde_json::to_value(&enabled).map_err(|e| ApiError::Internal(e.to_string()))?,
    );
    config.insert(CONFIG_KEY.into(), Value::Object(packs));
    Ok((Value::Object(config), raised, turned_on))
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

/// The skills just placed in `workspace` deleted again, as enabling did not
/// go through: nothing of them is the agent's, so they are not archived as
/// skills taken out are. Nothing is followed if it is a link.
async fn unplace(workspace: std::path::PathBuf, folders: Vec<String>) {
    let _ = tokio::task::spawn_blocking(move || {
        let Ok(ws) = crate::agent_files::WorkspaceDir::open(&workspace) else {
            return;
        };
        let Ok(Some(skills)) = ws.subdir("skills") else {
            return;
        };
        for folder in folders {
            let _ = skills.remove_tree(&folder);
        }
    })
    .await;
}

/// What enabling a pack goes by, once nothing refuses it.
#[derive(Debug)]
struct Admitted {
    /// The policy of the agent's owner.
    owner: Policy,
    /// Whether the agent is held to its owner's role.
    clamped: bool,
    multi_user: bool,
    installed: std::sync::Arc<packs::Installed>,
    /// The MCP servers of the other packs enabled for the agent, by pack.
    others: BTreeMap<String, BTreeMap<String, McpServerConfig>>,
    servers: Servers,
}

/// Whether the pack `name` of the manifest `manifest` may be enabled for
/// `agent`, as it is now: refused (403) for a least above what the owner's
/// role allows, or above `[agents] memory_total_mb`, or for MCP servers the
/// role does not let run; refused (409) for an MCP server of the same name
/// that would run in the place of one of the pack's.
async fn admit(
    state: &AppState,
    agent: &Agent,
    name: &str,
    manifest: &PackManifest,
) -> Result<Admitted, ApiError> {
    let multi_user = state.trusted_proxies.is_some();
    let clamped = policy_resolver::clamps(&state.db, agent.owner_id, multi_user).await;
    let owner = policy_resolver::for_owner(&state.db, agent).await;
    if clamped {
        let short = below(&owner.resource_limits, &manifest.limits);
        if !short.is_empty() {
            let holder = holder_of(state, agent).await;
            return Err(limits_refused(name, &short, holder).into());
        }
        if let Some(short) = mcp_short(&owner, &manifest.mcp_servers) {
            let holder = holder_of(state, agent).await;
            return Err(mcp_refused(name, short, holder).into());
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
            return Err(Refused::forbidden(
                name,
                Reason::TotalMemory {
                    needed: need,
                    allowed: total,
                },
                format!(
                    "the {name} pack needs memory_mb {need}, and [agents] memory_total_mb caps \
                     all agents together at {total} MB: raise it in config.toml first"
                ),
            )
            .into());
        }
    }
    let installed = state.mounts.packs.snapshot();
    let others: BTreeMap<String, BTreeMap<String, McpServerConfig>> = enabled_of(&agent.config)
        .into_keys()
        .filter_map(|other| {
            installed
                .get(&other)
                .map(|record| (other, record.manifest.mcp_servers.clone()))
        })
        .collect();
    let own = own_servers_for(&agent.config, name)?;
    let servers = check_servers(&own, &others, &manifest.mcp_servers, name)?;
    let before = policy_resolver::resolve(&state.db, agent, multi_user, Some(&*installed)).await;
    owner_shadows(&before, &manifest.mcp_servers, name)?;
    Ok(Admitted {
        owner,
        clamped,
        multi_user,
        installed,
        others,
        servers,
    })
}

/// A limit too low for a pack: what the pack needs, and what is allowed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Needed {
    /// `memory_mb` or `pids_max`.
    pub limit: &'static str,
    pub needed: u64,
    pub allowed: u64,
}

/// Why enabling a pack is refused, for a client to say in its own words.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Reason {
    /// 403: the pack needs more than `holder` allows.
    RoleLimit { holder: Holder, limits: Vec<Needed> },
    /// 403: the pack has MCP servers, and `holder` does not allow MCP
    /// (`can_use_mcp`).
    RoleMcpOff { holder: Holder },
    /// 403: `holder` does not list these MCP servers of the pack's, on, as
    /// the pack has them, and an agent held to it runs only those it lists.
    RoleServerMissing {
        holder: Holder,
        servers: Vec<String>,
    },
    /// 403: the pack needs more memory, in MB, than `[agents]
    /// memory_total_mb` gives all agents together.
    TotalMemory { needed: u64, allowed: u64 },
    /// 409: the agent's own MCP servers cannot be read.
    OwnServersUnreadable,
    /// 409: the agent's own MCP settings have a server of this name that is
    /// not the pack's.
    OwnServerDiffers { server: String },
    /// 409: the pack `other`, enabled for the agent, has an MCP server of
    /// this name that is not this pack's.
    OtherPackServer { other: String, server: String },
    /// 409: the owner's policy gives the agent an MCP server of this name
    /// that is not the pack's.
    OwnerServerDiffers { server: String },
    /// 409: `lanting pack` is changing the installed packs.
    PackBusy,
    /// 409: the pack's files cannot be read.
    FilesUnreadable,
    /// 409: the pack's skills could not be placed in the agent's workspace.
    SkillsNotPlaced,
}

/// Why enabling a pack for an agent is refused: as `PUT` answers it, under
/// `refusal`, beside `error`; and as `GET` says it would be.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Refused {
    /// 403: the owner's role, or `[agents] memory_total_mb`, does not allow
    /// it; 409: an MCP server of the same name would run in the place of
    /// one of the pack's, or the pack cannot be read or placed now.
    pub status: u16,
    /// Why, in English, as the API says it.
    pub error: String,
    pub pack: String,
    pub reason: Reason,
}

impl Refused {
    fn forbidden(pack: &str, reason: Reason, error: String) -> Self {
        Self {
            status: 403,
            error,
            pack: pack.to_string(),
            reason,
        }
    }

    fn conflict(pack: &str, reason: Reason, error: String) -> Self {
        Self {
            status: 409,
            error,
            pack: pack.to_string(),
            reason,
        }
    }
}

impl From<Refused> for ApiError {
    fn from(refused: Refused) -> Self {
        ApiError::PackRefused(Box::new(refused))
    }
}

/// What enabling a pack for an agent would do, worked out as enabling
/// works it out, without doing it: shown before the operator confirms.
#[derive(Debug, Clone, Serialize)]
pub struct PlanView {
    pub pack: String,
    pub version: String,
    /// Enabled for the agent already: enabling does nothing.
    pub enabled: bool,
    /// The folders of `skills/` its skills would be placed in; one that has
    /// something in it already is left as it is.
    pub skills: Vec<String>,
    /// The agent's limits that would be raised, in its own policy.
    pub limits: Vec<Limit>,
    /// MCP, off for the agent, would be turned on in its own policy.
    pub mcp_turned_on: bool,
    /// The pack's MCP servers, which the agent would get.
    pub mcp_servers: Vec<String>,
    /// Those the agent's own MCP settings define already, which run as
    /// written there.
    pub kept_mcp_servers: Vec<String>,
    /// Those that would like the owner's chats and would not have them.
    pub chats_off: Vec<String>,
    /// The agent's network access, which enabling would leave as it is, for
    /// a pack whose tools need it: said whether it is enabled already or
    /// not.
    pub network: Option<Network>,
    /// The agent runs: enabling restarts it.
    pub restarts: bool,
    /// Why enabling would be refused; `None` when it would not be.
    pub refused: Option<Refused>,
}

/// `GET /agents/{id}/packs/{name}`: what enabling the pack would do.
pub async fn plan(
    State(state): State<AppState>,
    user: AuthedUser,
    Path((id, name)): Path<(String, String)>,
) -> Result<Json<PlanView>, ApiError> {
    user.must_operate("enabling a pack for an agent")?;
    let agent = agent_of(&state, &id).await?;
    let manifest = state
        .mounts
        .packs
        .record(&name)
        .ok_or(ApiError::NotFound)?
        .manifest;
    let enabled = enabled_of(&agent.config).contains_key(&name);
    let (skills, unplaceable) = match packs::skill_folders(&name, &manifest.skills) {
        Ok(folders) => (folders, None),
        Err(why) => (Vec::new(), Some(why)),
    };
    let mut view = PlanView {
        pack: name.clone(),
        version: manifest.version.clone(),
        enabled,
        skills,
        limits: Vec::new(),
        mcp_turned_on: false,
        mcp_servers: manifest.mcp_servers.keys().cloned().collect(),
        kept_mcp_servers: Vec::new(),
        chats_off: Vec::new(),
        network: network_for(&state, &agent, &manifest).await,
        restarts: state.registry.is_registered(agent.id).await,
        refused: None,
    };
    if enabled {
        return Ok(Json(view));
    }
    // Refused first, as enabling reads the pack's skills first.
    if let Some(why) = unplaceable {
        view.refused = Some(skills_unreadable(&name, &why));
        return Ok(Json(view));
    }
    let worked = async {
        let admitted = admit(&state, &agent, &name, &manifest).await?;
        let enabled = Enabled {
            version: manifest.version.clone(),
            enabled_at: Utc::now(),
            enabled_by: user.id.to_string(),
            skills: Vec::new(),
            mcp_turned_on: false,
        };
        let (_, raised, turned_on) = enabled_config(
            &agent.config,
            &admitted.owner,
            &name,
            &manifest.limits,
            !manifest.mcp_servers.is_empty(),
            enabled,
        )?;
        Ok::<_, ApiError>((admitted.servers, raised, turned_on))
    }
    .await;
    match worked {
        Ok((servers, raised, turned_on)) => {
            view.limits = raised;
            view.mcp_turned_on = turned_on;
            view.kept_mcp_servers = servers.kept;
            view.chats_off = servers.chats_off;
        }
        Err(ApiError::PackRefused(refused)) => view.refused = Some(*refused),
        Err(e) => return Err(e),
    }
    Ok(Json(view))
}

/// The pack's skills cannot be read to be placed, `why`.
fn skills_unreadable(pack: &str, why: &str) -> Refused {
    let reason = if why == packs::BUSY {
        Reason::PackBusy
    } else {
        Reason::FilesUnreadable
    };
    Refused::conflict(
        pack,
        reason,
        format!("the pack's skills cannot be placed: {why}"),
    )
}

/// `PUT /agents/{id}/packs/{name}`.
pub async fn enable(
    State(state): State<AppState>,
    user: AuthedUser,
    Path((id, name)): Path<(String, String)>,
) -> Result<Json<EnableView>, ApiError> {
    user.must_operate("enabling a pack for an agent")?;
    let agent = agent_of(&state, &id).await?;
    let _changing = CHANGING.lock().await;
    // As it is now that no other change is under way.
    let agent = repo::find_by_id(&state.db, agent.id)
        .await?
        .ok_or(ApiError::NotFound)?;
    if let Some(enabled) = enabled_of(&agent.config).remove(&name) {
        let network = match state.mounts.packs.record(&name) {
            Some(record) => network_for(&state, &agent, &record.manifest).await,
            None => None,
        };
        return Ok(Json(EnableView::unchanged(name, enabled.version, network)));
    }
    // The pack's record as it is now, and its skills, read while a
    // `lanting pack` updating it is waited for: the two of one version.
    let host = state.mounts.packs.clone();
    let wanted = name.clone();
    let (record, skills) = tokio::task::spawn_blocking(move || host.read_skills(&wanted))
        .await
        .map_err(joined)?
        .map_err(|why| skills_unreadable(&name, &why))?
        .ok_or(ApiError::NotFound)?;
    let manifest = record.manifest;
    let Admitted {
        owner,
        clamped,
        multi_user,
        installed,
        others,
        servers,
    } = admit(&state, &agent, &name, &manifest).await?;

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
                Refused::conflict(
                    &name,
                    Reason::SkillsNotPlaced,
                    format!("the pack's skills were not placed: {why}"),
                )
            })?
    };

    let enabled = Enabled {
        version: manifest.version.clone(),
        enabled_at: Utc::now(),
        enabled_by: user.id.to_string(),
        skills: placed.written.clone(),
        mcp_turned_on: false,
    };
    let has_servers = !manifest.mcp_servers.is_empty();
    // Worked out from the config as it is when it is written, so a change
    // made to it meanwhile stays.
    let mut done: Option<(Vec<Limit>, bool)> = None;
    let written = repo::update_config(&state.db, agent.id, None, |current| {
        // The agent's own servers as they are now: one of the same name
        // added meanwhile (its MCP settings) is refused as it would have
        // been before.
        let own = own_servers_for(current, &name)?;
        check_servers(&own, &others, &manifest.mcp_servers, &name)?;
        let (config, raised, turned_on) = enabled_config(
            current,
            &owner,
            &name,
            &manifest.limits,
            has_servers,
            enabled,
        )?;
        done = Some((raised, turned_on));
        Ok::<_, ApiError>(config)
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
    let (raised, mcp_turned_on) = done.unwrap_or_default();

    let after = policy_resolver::resolve(&state.db, &updated, multi_user, Some(&*installed)).await;
    let mine = crate::secrets::own_mcp_servers(&updated.config, &after);
    let mcp_servers_off = servers_off(&after, &mine, &manifest.mcp_servers, clamped);
    let network = if manifest.network {
        Some(network_of(&state, &updated, &after, clamped).await)
    } else {
        None
    };
    let running: Vec<String> = manifest
        .mcp_servers
        .keys()
        .filter(|server| !mcp_servers_off.contains_key(*server))
        .cloned()
        .collect();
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
            "mcp_servers": running,
            "kept_mcp_servers": servers.kept,
            "mcp_turned_on": mcp_turned_on,
            "chats_off": servers.chats_off,
            "mcp_servers_off": mcp_servers_off.keys().collect::<Vec<_>>(),
        }),
    )
    .await;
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
        mcp_servers: running,
        kept_mcp_servers: servers.kept,
        mcp_turned_on,
        chats_off: servers.chats_off,
        mcp_servers_off,
        network,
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

    // The pack's MCP servers go with it: the agent's policy, resolved,
    // gives them only to the agents the pack is enabled for.
    let written = repo::update_config(&state.db, agent.id, None, |current| {
        let mut config = current.as_object().cloned().unwrap_or_default();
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
        mcp_left_on,
        restart,
    }))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;
    use crate::packs::tests::{Host, SETTINGS, SKILL, installed, manifest};
    use lanting_core::{RoleId, TeamId};
    use lanting_db::repo::agents::NewAgent;
    use lanting_db::repo::roles;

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

    async fn agent_of_user(state: &AppState, owner: UserId, team: Option<TeamId>) -> Agent {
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

    /// The agent's config replaced by `config`.
    async fn set_config(state: &AppState, agent: &Agent, config: Value) {
        repo::update_config(&state.db, agent.id, None, |_| {
            Ok::<_, std::convert::Infallible>(config)
        })
        .await
        .expect("config")
        .unwrap();
    }

    /// A user with the seeded role `role` in a team of their own, and the
    /// team.
    async fn in_role(state: &AppState, role: &str) -> (UserId, TeamId) {
        use lanting_db::repo::{team_memberships, teams, users};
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

    /// The agent's policy as it is resolved now, by the installed packs.
    async fn resolved(s: &Setup, agent: &Agent, multi_user: bool) -> Policy {
        let agent = repo::find_by_id(&s.state.db, agent.id)
            .await
            .expect("find")
            .expect("agent");
        let installed = s.state.mounts.packs.snapshot();
        policy_resolver::resolve(&s.state.db, &agent, multi_user, Some(&*installed)).await
    }

    /// The names of the MCP servers of `policy`, in order.
    fn names(policy: &Policy) -> Vec<String> {
        let mut names: Vec<String> = policy.mcp_servers.keys().cloned().collect();
        names.sort();
        names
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
    async fn enabling_places_the_skill_raises_the_limits_and_gives_the_servers_without_chats() {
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
        assert!(done.kept_mcp_servers.is_empty());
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
        assert_eq!(policy["permissions"]["can_use_mcp"], true);
        assert!(
            policy.get("mcp_servers").is_none(),
            "the pack's servers are not written in the agent's own policy: {policy}"
        );
        let session = resolved(&s, &agent, false).await;
        assert!(session.permissions.can_use_mcp);
        assert_eq!(session.resource_limits.memory_mb, 1536);
        assert_eq!(names(&session), ["demo-chats", "demo-files"]);
        assert_eq!(session.mcp_servers["demo-chats"].args, ["chats"]);
        assert_eq!(session.mcp_servers["demo-files"].args, ["files"]);
        assert!(
            session.mcp_servers.values().all(|server| !server.chats),
            "the owner's chats are never turned on for them"
        );
        let enabled = &enabled_of(&config)["demo"];
        assert_eq!(enabled.version, "0.1.0");
        assert_eq!(enabled.skills, ["demo"]);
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

        // Not installed: 404.
        let e = enable(
            State(s.state.clone()),
            s.operator.clone(),
            Path((agent.id.to_string(), "other".into())),
        )
        .await
        .expect_err("not installed");
        assert!(matches!(e, ApiError::NotFound), "{e:?}");
    }

    #[tokio::test]
    async fn the_owner_s_chats_are_the_agent_s_own_entry_and_stay_as_the_owner_set_them() {
        let s = setup(false).await;
        let agent = agent_of_user(&s.state, s.operator.id, None).await;
        let own = json!({"demo-chats": {"binary": "demo", "args": ["chats"], "chats": true}});
        set_config(
            &s.state,
            &agent,
            json!({"policy": {"mcp_servers": own.clone()}}),
        )
        .await;
        let Json(done) = enable(State(s.state.clone()), s.operator.clone(), on(&agent))
            .await
            .expect("enabled");
        assert_eq!(done.kept_mcp_servers, ["demo-chats"]);
        assert_eq!(done.mcp_servers, ["demo-chats", "demo-files"]);
        assert!(done.chats_off.is_empty());
        assert!(
            done.mcp_servers_off.is_empty(),
            "{:?}",
            done.mcp_servers_off
        );
        let config = config_of(&s.state, &agent).await;
        assert_eq!(config["policy"]["mcp_servers"], own);
        let session = resolved(&s, &agent, false).await;
        assert!(
            session.mcp_servers["demo-chats"].chats,
            "the owner turned them on"
        );
        assert!(!session.mcp_servers["demo-files"].chats);

        // Disabling leaves the agent's own servers as they are.
        let Json(undone) = disable(State(s.state.clone()), s.operator.clone(), on(&agent))
            .await
            .expect("disabled");
        assert_eq!(undone.skills, ["demo"]);
        let config = config_of(&s.state, &agent).await;
        assert_eq!(config["policy"]["mcp_servers"], own);
        assert_eq!(names(&resolved(&s, &agent, false).await), ["demo-chats"]);
    }

    #[test]
    fn a_server_of_the_same_name_must_run_as_the_pack_s() {
        let pack = installed(&demo()).manifest.mcp_servers;
        let none = check_servers(&HashMap::new(), &BTreeMap::new(), &pack, "demo").expect("none");
        assert!(none.kept.is_empty());
        assert_eq!(none.chats_off, ["demo-chats"]);

        // The agent's own, as the pack has it but for the owner's chats:
        // kept, with them.
        let mut alike = pack["demo-chats"].clone();
        alike.timeout_seconds = 5;
        let own = HashMap::from([("demo-chats".to_string(), alike)]);
        let kept = check_servers(&own, &BTreeMap::new(), &pack, "demo").expect("kept");
        assert_eq!(kept.kept, ["demo-chats"]);
        assert!(kept.chats_off.is_empty(), "{:?}", kept.chats_off);

        let mut elsewhere = pack["demo-files"].clone();
        elsewhere.args = vec!["everything".into()];
        let own = HashMap::from([("demo-files".to_string(), elsewhere.clone())]);
        let e =
            refusal_of(check_servers(&own, &BTreeMap::new(), &pack, "demo").expect_err("another"));
        assert!(
            e.error.contains("demo-files") && e.error.contains("not the demo pack's"),
            "{e:?}"
        );
        assert_eq!(e.status, 409);
        assert_eq!(
            e.reason,
            Reason::OwnServerDiffers {
                server: "demo-files".into()
            }
        );

        // Another pack's, of the same name.
        let others = BTreeMap::from([(
            "tools".to_string(),
            BTreeMap::from([("demo-files".to_string(), elsewhere)]),
        )]);
        let e = refusal_of(
            check_servers(&HashMap::new(), &others, &pack, "demo").expect_err("another's"),
        );
        assert!(
            e.error.contains("the tools pack") && e.error.contains("demo-files"),
            "{e:?}"
        );
        assert_eq!(
            e.reason,
            Reason::OtherPackServer {
                other: "tools".into(),
                server: "demo-files".into()
            }
        );
        let alike = BTreeMap::from([("tools".to_string(), pack.clone())]);
        assert!(check_servers(&HashMap::new(), &alike, &pack, "demo").is_ok());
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

    #[test]
    fn enabling_writes_only_what_it_changes_of_the_config_as_it_is_written() {
        let owner = Policy::default();
        let needs = PackLimits {
            memory_mb: Some(1536),
            pids_max: Some(256),
        };
        let enabled = Enabled {
            version: "0.1.0".into(),
            enabled_at: Utc::now(),
            enabled_by: "operator".into(),
            skills: Vec::new(),
            mcp_turned_on: false,
        };
        // Changed since enabling began: the memory raised further, a server
        // added, MCP turned on and the language set.
        let current = json!({
            "language": "zh",
            "policy": {
                "resource_limits": {"memory_mb": 4096},
                "mcp_servers": {"notes": {"binary": "notes"}},
                "permissions": {"can_use_mcp": true}
            }
        });
        let (config, raised, turned_on) =
            enabled_config(&current, &owner, "demo", &needs, true, enabled.clone())
                .expect("config");
        assert_eq!(
            raised,
            [Limit {
                limit: "pids_max",
                from: 64,
                to: 256
            }]
        );
        assert!(!turned_on, "MCP is on: it is not written again");
        assert_eq!(config["language"], "zh");
        assert_eq!(config["policy"]["resource_limits"]["memory_mb"], 4096);
        assert_eq!(config["policy"]["resource_limits"]["pids_max"], 256);
        assert_eq!(
            config["policy"]["mcp_servers"],
            current["policy"]["mcp_servers"]
        );
        assert_eq!(
            config["policy"]["permissions"],
            json!({"can_use_mcp": true})
        );
        assert_eq!(config[CONFIG_KEY]["demo"]["version"], "0.1.0");
        assert_eq!(config[CONFIG_KEY]["demo"]["mcp_turned_on"], false);

        // MCP off: turned on, and only that of the permissions.
        let (config, raised, turned_on) =
            enabled_config(&json!({}), &owner, "demo", &needs, true, enabled.clone())
                .expect("config");
        assert!(turned_on);
        assert_eq!(raised.len(), 2);
        assert_eq!(
            config["policy"]["permissions"],
            json!({"can_use_mcp": true})
        );
        assert!(config["policy"].get("mcp_servers").is_none(), "{config}");
        assert_eq!(config[CONFIG_KEY]["demo"]["mcp_turned_on"], true);

        // Nothing to raise or turn on: the agent's own policy untouched.
        let enough = json!({"policy": {"resource_limits": {"memory_mb": 0, "pids_max": 512}}});
        let (config, raised, turned_on) =
            enabled_config(&enough, &owner, "demo", &needs, false, enabled).expect("config");
        assert!(raised.is_empty() && !turned_on);
        assert_eq!(config["policy"], enough["policy"]);
    }

    #[tokio::test]
    async fn a_patch_made_while_a_pack_is_enabled_stays() {
        let s = setup(false).await;
        let agent = agent_of_user(&s.state, s.operator.id, None).await;
        let patched = json!({
            "language": "zh",
            "policy": {"resource_limits": {"memory_mb": 4096}}
        });
        let (enabled, patch) = tokio::join!(
            enable(State(s.state.clone()), s.operator.clone(), on(&agent)),
            crate::api::agents::patch(
                State(s.state.clone()),
                s.operator.clone(),
                Path(agent.id.to_string()),
                Json(crate::api::agents::PatchAgentRequest {
                    name: None,
                    config: patched.as_object().cloned(),
                }),
            ),
        );
        let Json(done) = enabled.expect("enabled");
        assert!(done.changed);
        let Json(patched) = patch.expect("patched");
        assert_eq!(patched.config["language"], "zh");
        // Whichever was written first, neither undid the other: enabling
        // raised nothing the patch had raised further.
        let config = config_of(&s.state, &agent).await;
        assert_eq!(config["language"], "zh", "{config}");
        assert!(enabled_of(&config).contains_key("demo"), "{config}");
        assert_eq!(
            config["policy"]["resource_limits"]["memory_mb"], 4096,
            "{config}"
        );
    }

    #[tokio::test]
    async fn a_least_above_the_owner_s_role_is_refused_saying_which() {
        let s = setup(true).await;
        let (member, team) = in_role(&s.state, "member").await;
        let agent = agent_of_user(&s.state, member, Some(team)).await;
        let refused = refusal_of(
            enable(State(s.state.clone()), s.operator.clone(), on(&agent))
                .await
                .expect_err("refused"),
        );
        assert_eq!(refused.status, 403);
        assert_eq!(refused.pack, "demo");
        match &refused.reason {
            Reason::RoleLimit { holder, limits } => {
                assert_eq!(
                    holder,
                    &Holder::Role {
                        role: "member".into(),
                        team: Some("Sales".into())
                    }
                );
                assert!(
                    limits
                        .iter()
                        .any(|l| l.limit == "memory_mb" && l.needed == 1536 && l.allowed < 1536),
                    "{limits:?}"
                );
            }
            other => panic!("{other:?}"),
        }
        let why = refused.error;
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
        assert!(
            matches!(
                refusal_of(e).reason,
                Reason::RoleLimit {
                    holder: Holder::NoTeam,
                    ..
                }
            ),
            "no team"
        );
    }

    /// A role, sales, of a team of its own, Sales, of the seeded member
    /// role's policy as `change` changes it, its limits raised to the demo
    /// pack's least, given to `user`; and the team and the role.
    async fn role_for(
        state: &AppState,
        user: UserId,
        change: impl FnOnce(&mut Policy),
    ) -> (TeamId, RoleId) {
        use lanting_db::repo::{team_memberships, teams};
        let db = &state.db;
        let mut policy = roles::find_by_team_and_name(db, None, "member")
            .await
            .expect("lookup")
            .expect("seeded role")
            .policy;
        policy.resource_limits.memory_mb = 2048;
        policy.resource_limits.pids_max = 512;
        change(&mut policy);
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
        team_memberships::add(db, user, team.id, role.id)
            .await
            .expect("membership");
        (team.id, role.id)
    }

    /// A user with the role [`role_for`] makes, and the team and the role.
    async fn in_sales(
        state: &AppState,
        change: impl FnOnce(&mut Policy),
    ) -> (UserId, TeamId, RoleId) {
        let user = lanting_db::repo::users::create(
            &state.db,
            lanting_db::repo::users::NewUser { display_name: "m" },
        )
        .await
        .expect("user");
        let (team, role) = role_for(state, user.id, change).await;
        (user.id, team, role)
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

    /// Why enabling a pack was refused, as `e` says.
    fn refusal_of(e: ApiError) -> Refused {
        match e {
            ApiError::PackRefused(refused) => *refused,
            other => panic!("{other:?}"),
        }
    }

    /// Why a pack was refused by the owner's role, in English.
    fn forbidden(e: ApiError) -> String {
        let refused = refusal_of(e);
        assert_eq!(refused.status, 403, "{refused:?}");
        refused.error
    }

    /// The role [`role_for`] makes, as a refusal names it.
    fn sales() -> Holder {
        Holder::Role {
            role: "sales".into(),
            team: Some("Sales".into()),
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
        let refused = refusal_of(
            enable(State(s.state.clone()), s.operator.clone(), on(&agent))
                .await
                .expect_err("refused"),
        );
        assert_eq!(refused.status, 403);
        assert_eq!(refused.reason, Reason::RoleMcpOff { holder: sales() });
        let why = refused.error;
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
    async fn a_server_the_role_does_not_list_as_the_pack_has_it_is_refused_and_one_it_lists_runs() {
        let s = setup(true).await;
        let (member, team, role) = in_sales(&s.state, |policy| {
            policy.permissions.can_use_mcp = true;
            policy.mcp_servers = listed(&["demo-files"]);
        })
        .await;
        let agent = agent_of_user(&s.state, member, Some(team)).await;
        let refused = refusal_of(
            enable(State(s.state.clone()), s.operator.clone(), on(&agent))
                .await
                .expect_err("refused"),
        );
        assert_eq!(
            refused.reason,
            Reason::RoleServerMissing {
                holder: sales(),
                servers: vec!["demo-chats".into()]
            }
        );
        let why = refused.error;
        assert!(why.contains("MCP server demo-chats would not run"), "{why}");
        assert!(!why.contains("demo-files"), "{why}");
        assert!(why.contains("role sales in the team Sales"), "{why}");
        assert!(why.contains("list it in that role first"), "{why}");
        assert!(config_of(&s.state, &agent).await.get(CONFIG_KEY).is_none());

        // Listed, but off: it does not run either.
        let db = &s.state.db;
        let mut policy = roles::find_by_id(db, role).await.unwrap().unwrap().policy;
        policy.mcp_servers = listed(&["demo-chats", "demo-files"]);
        policy.mcp_servers.get_mut("demo-chats").unwrap().enabled = false;
        roles::set_policy(db, role, &policy).await.expect("policy");
        let why = forbidden(
            enable(State(s.state.clone()), s.operator.clone(), on(&agent))
                .await
                .expect_err("refused"),
        );
        assert!(why.contains("MCP server demo-chats would not run"), "{why}");

        // Listed by its name, but run otherwise than the pack runs it.
        policy.mcp_servers = listed(&["demo-chats", "demo-files"]);
        policy.mcp_servers.get_mut("demo-files").unwrap().args = vec!["everything".into()];
        roles::set_policy(db, role, &policy).await.expect("policy");
        let why = forbidden(
            enable(State(s.state.clone()), s.operator.clone(), on(&agent))
                .await
                .expect_err("refused"),
        );
        assert!(why.contains("MCP server demo-files would not run"), "{why}");
        assert!(why.contains("as the pack has it"), "{why}");
        assert!(config_of(&s.state, &agent).await.get(CONFIG_KEY).is_none());

        // Listed as the pack has them, the owner's chats aside: enabled,
        // with nothing of the agent's own policy written, MCP and the
        // limits being the role's already.
        policy.mcp_servers = listed(&["demo-chats", "demo-files"]);
        roles::set_policy(db, role, &policy).await.expect("policy");
        let Json(done) = enable(State(s.state.clone()), s.operator.clone(), on(&agent))
            .await
            .expect("enabled");
        assert!(done.changed);
        assert!(
            done.mcp_servers_off.is_empty(),
            "{:?}",
            done.mcp_servers_off
        );
        assert_eq!(done.mcp_servers, ["demo-chats", "demo-files"]);
        assert!(!done.mcp_turned_on, "the role has MCP on");
        assert!(done.limits.is_empty(), "the role's limits are enough");
        let config = config_of(&s.state, &agent).await;
        assert!(config.get("policy").is_none(), "{config}");
        let session = resolved(&s, &agent, true).await;
        assert!(session.permissions.can_use_mcp);
        assert!(session.mcp_servers["demo-files"].enabled);
        assert!(session.mcp_servers["demo-chats"].enabled);
        assert!(session.mcp_servers.values().all(|server| !server.chats));

        // Run otherwise in the role later: the pack's does not run, and
        // why is said.
        policy.mcp_servers.get_mut("demo-files").unwrap().args = vec!["everything".into()];
        roles::set_policy(db, role, &policy).await.expect("policy");
        let after = resolved(&s, &agent, true).await;
        let mine = crate::secrets::own_mcp_servers(&config, &after);
        let pack = installed(&demo()).manifest.mcp_servers;
        let why = why_off(&after, &mine, "demo-files", &pack["demo-files"], true).expect("off");
        assert!(why.contains("runs in its place"), "{why}");
        assert_eq!(
            why_off(&after, &mine, "demo-chats", &pack["demo-chats"], true),
            None
        );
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
        // A server of the name that runs otherwise is not the pack's.
        owner.mcp_servers.get_mut("demo-files").unwrap().env =
            HashMap::from([("MODE".to_string(), "all".to_string())]);
        assert_eq!(
            mcp_short(&owner, &pack),
            Some(McpShort::Unlisted(vec!["demo-files".into()]))
        );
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
        assert_eq!(
            refusal_of(e).reason,
            Reason::TotalMemory {
                needed: 1536,
                allowed: 1024
            }
        );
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
    async fn skills_placed_for_a_config_that_cannot_be_written_are_deleted_not_archived() {
        let s = setup(false).await;
        let agent = agent_of_user(&s.state, s.operator.id, None).await;
        // Written another way than PATCH, which refuses it: enabling, which
        // would raise its limits, refuses it too, after placing the skill.
        set_config(
            &s.state,
            &agent,
            json!({"policy": {"permissions": {"can_use_shell": "yes"}}}),
        )
        .await;
        let e = enable(State(s.state.clone()), s.operator.clone(), on(&agent))
            .await
            .expect_err("a malformed policy");
        assert!(matches!(e, ApiError::BadRequest(_)), "{e:?}");
        assert!(!skills_dir(&s.state, &agent).join("demo").exists());
        let workspace = crate::api::agents::workspace_for(&s.state, agent.id);
        let archived = std::fs::read_dir(workspace.join(".archive")).map_or(0, |dir| dir.count());
        assert_eq!(archived, 0, "deleted, not archived");
        assert!(config_of(&s.state, &agent).await.get(CONFIG_KEY).is_none());
    }

    #[tokio::test]
    async fn disabling_takes_out_the_skill_and_the_servers_go_with_the_pack_and_the_limits_stay() {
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
        assert!(!skills_dir(&s.state, &agent).join("demo").exists());
        let archived = std::fs::read_dir(
            crate::api::agents::workspace_for(&s.state, agent.id).join(".archive"),
        )
        .unwrap()
        .count();
        assert_eq!(archived, 1);
        let config = config_of(&s.state, &agent).await;
        assert!(config.get(CONFIG_KEY).is_none());
        assert!(config["policy"].get("mcp_servers").is_none(), "{config}");
        assert_eq!(config["policy"]["resource_limits"]["memory_mb"], 1536);
        assert!(
            undone.mcp_left_on,
            "MCP stays on, as the limits stay raised"
        );
        assert_eq!(config["policy"]["permissions"]["can_use_mcp"], true);
        let session = resolved(&s, &agent, false).await;
        assert!(session.mcp_servers.is_empty(), "{:?}", names(&session));
        let e = disable(State(s.state.clone()), s.operator.clone(), on(&agent))
            .await
            .expect_err("not enabled");
        assert!(matches!(e, ApiError::NotFound), "{e:?}");
    }

    #[tokio::test]
    async fn disabling_leaves_the_agent_s_policy_as_it_was_before_enabling() {
        let s = setup(false).await;
        let agent = agent_of_user(&s.state, s.operator.id, None).await;
        let before = json!({"policy": {
            "permissions": {"can_use_mcp": true},
            "resource_limits": {"memory_mb": 4096, "pids_max": 1024},
            "mcp_servers": {"notes": {"binary": "notes"}}
        }});
        set_config(&s.state, &agent, before.clone()).await;
        let Json(done) = enable(State(s.state.clone()), s.operator.clone(), on(&agent))
            .await
            .expect("enabled");
        assert!(done.limits.is_empty());
        assert!(!done.mcp_turned_on, "MCP was on: it is not written again");
        let mut config = config_of(&s.state, &agent).await;
        assert!(config.as_object_mut().unwrap().remove(CONFIG_KEY).is_some());
        assert_eq!(config, before, "nothing of the agent's own policy written");
        assert_eq!(
            names(&resolved(&s, &agent, false).await),
            ["demo-chats", "demo-files", "notes"]
        );

        let Json(undone) = disable(State(s.state.clone()), s.operator.clone(), on(&agent))
            .await
            .expect("disabled");
        assert!(!undone.mcp_left_on);
        assert_eq!(config_of(&s.state, &agent).await, before);
        assert_eq!(names(&resolved(&s, &agent, false).await), ["notes"]);
    }

    #[tokio::test]
    async fn a_server_the_owner_s_policy_stops_giving_is_gone_for_the_agent() {
        let s = setup(false).await;
        let notes: McpServerConfig =
            serde_json::from_value(json!({"binary": "notes"})).expect("server");
        let (_, role) = role_for(&s.state, s.operator.id, |policy| {
            policy.permissions.can_use_mcp = true;
            policy.mcp_servers = HashMap::from([("notes".to_string(), notes)]);
        })
        .await;
        let agent = agent_of_user(&s.state, s.operator.id, None).await;
        let Json(done) = enable(State(s.state.clone()), s.operator.clone(), on(&agent))
            .await
            .expect("enabled");
        assert!(done.changed);
        assert!(!done.mcp_turned_on, "the owner's role has MCP on");
        let config = config_of(&s.state, &agent).await;
        assert!(
            config.pointer("/policy/mcp_servers").is_none(),
            "the owner's servers are not copied into the agent's own policy: {config}"
        );
        assert_eq!(
            names(&resolved(&s, &agent, false).await),
            ["demo-chats", "demo-files", "notes"]
        );

        let db = &s.state.db;
        let mut policy = roles::find_by_id(db, role).await.unwrap().unwrap().policy;
        policy.mcp_servers.clear();
        roles::set_policy(db, role, &policy).await.expect("policy");
        assert_eq!(
            names(&resolved(&s, &agent, false).await),
            ["demo-chats", "demo-files"],
            "gone from the owner's role, gone for the agent"
        );
    }

    #[tokio::test]
    async fn a_pack_removed_while_enabled_is_missing_gives_no_servers_and_is_still_disabled() {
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
        let session = resolved(&s, &agent, false).await;
        assert!(session.mcp_servers.is_empty(), "{:?}", names(&session));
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
        let audited = lanting_db::repo::audit::list(
            &s.state.db,
            lanting_db::repo::audit::ListFilter {
                action_prefix: Some("pack.settings".into()),
                limit: 10,
                ..Default::default()
            },
        )
        .await
        .expect("audit");
        assert_eq!(audited.len(), 1);
        assert_eq!(
            audited[0].details,
            json!({"pack": "demo", "version": "0.1.0", "settings": ["level"]}),
            "the names of the settings, never their values"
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

        // Updated by lanting pack once the page was read, its record not
        // read again yet: what was set for the old one is refused.
        s.host.install(
            "demo",
            &installed(&demo().replace("0.1.0", "0.2.0"))
                .text()
                .expect("record"),
        );
        let e = settings_put(
            State(s.state.clone()),
            s.operator.clone(),
            Path("demo".into()),
            Json([("level".to_string(), SettingValue::Int(5))].into()),
        )
        .await
        .expect_err("updated meanwhile");
        assert!(
            matches!(&e, ApiError::Conflict(why) if why.contains("updated to 0.2.0")),
            "{e:?}"
        );
        assert_eq!(
            std::fs::read_to_string(s.host.at("/opt/lanting/tool/settings.conf")).unwrap(),
            "# How hard it tries.\nlevel=3\n"
        );
    }

    /// The demo pack's MCP server `name` run otherwise than the pack runs
    /// it.
    fn otherwise(name: &str) -> McpServerConfig {
        let mut server = installed(&demo()).manifest.mcp_servers[name].clone();
        server.args = vec!["everything".into()];
        server
    }

    #[tokio::test]
    async fn an_owner_s_server_of_the_same_name_that_runs_otherwise_is_refused() {
        let s = setup(false).await;
        role_for(&s.state, s.operator.id, |policy| {
            policy.permissions.can_use_mcp = true;
            policy.mcp_servers =
                HashMap::from([("demo-files".to_string(), otherwise("demo-files"))]);
        })
        .await;
        let agent = agent_of_user(&s.state, s.operator.id, None).await;
        let e = enable(State(s.state.clone()), s.operator.clone(), on(&agent))
            .await
            .expect_err("refused");
        let refused = refusal_of(e);
        assert_eq!(refused.status, 409);
        assert_eq!(
            refused.reason,
            Reason::OwnerServerDiffers {
                server: "demo-files".into()
            }
        );
        let why = refused.error;
        assert!(
            why.contains("owner's policy") && why.contains("demo-files"),
            "{why}"
        );
        assert!(config_of(&s.state, &agent).await.get(CONFIG_KEY).is_none());
        assert!(!skills_dir(&s.state, &agent).join("demo").exists());

        // The agent's own MCP servers listed: the owner's are not its own.
        set_config(
            &s.state,
            &agent,
            json!({"policy": {"mcp_servers": {"notes": {"binary": "notes"}}}}),
        )
        .await;
        let Json(done) = enable(State(s.state.clone()), s.operator.clone(), on(&agent))
            .await
            .expect("enabled");
        assert!(
            done.mcp_servers_off.is_empty(),
            "{:?}",
            done.mcp_servers_off
        );
    }

    #[tokio::test]
    async fn the_packs_page_says_which_servers_do_not_run_for_each_agent_and_why() {
        let s = setup(false).await;
        let (_, role) = role_for(&s.state, s.operator.id, |policy| {
            policy.permissions.can_use_mcp = true;
        })
        .await;
        let agent = agent_of_user(&s.state, s.operator.id, None).await;
        let Json(done) = enable(State(s.state.clone()), s.operator.clone(), on(&agent))
            .await
            .expect("enabled");
        assert!(done.changed);
        let page = |s: &Setup| {
            let state = s.state.clone();
            let operator = s.operator.clone();
            async move {
                let Json(page) = list(State(state), operator).await.expect("list");
                page.packs[0].agents[0].mcp_servers_off.clone()
            }
        };
        assert!(page(&s).await.is_empty());

        // The owner's role given a server of the same name since, run
        // otherwise: it runs in the pack's place, which only this says.
        let db = &s.state.db;
        let mut policy = roles::find_by_id(db, role).await.unwrap().unwrap().policy;
        policy.mcp_servers = HashMap::from([("demo-files".to_string(), otherwise("demo-files"))]);
        roles::set_policy(db, role, &policy).await.expect("policy");
        let off = page(&s).await;
        assert_eq!(off.keys().collect::<Vec<_>>(), ["demo-files"]);
        assert!(off["demo-files"].contains("runs in its place"), "{off:?}");
        assert_eq!(
            resolved(&s, &agent, false).await.mcp_servers["demo-files"].args,
            ["everything"]
        );
    }

    #[tokio::test]
    async fn an_mcp_server_of_the_agent_s_that_would_run_in_a_pack_s_place_is_refused() {
        let s = setup(false).await;
        let agent = agent_of_user(&s.state, s.operator.id, None).await;
        let Json(done) = enable(State(s.state.clone()), s.operator.clone(), on(&agent))
            .await
            .expect("enabled");
        assert!(done.changed);
        let patch = |servers: HashMap<String, McpServerConfig>| {
            crate::api::mcp::patch(
                State(s.state.clone()),
                s.operator.clone(),
                Path(agent.id.to_string()),
                Json(crate::api::mcp::McpPatch {
                    can_use_mcp: None,
                    servers: Some(servers),
                }),
            )
        };
        let e = patch(HashMap::from([(
            "demo-files".to_string(),
            otherwise("demo-files"),
        )]))
        .await
        .expect_err("refused");
        assert!(
            matches!(&e, ApiError::Conflict(why) if why.contains("the demo pack") && why.contains("demo-files")),
            "{e:?}"
        );
        assert!(
            config_of(&s.state, &agent)
                .await
                .pointer("/policy/mcp_servers")
                .is_none()
        );

        // As the pack runs it: the agent's own, which may have the owner's
        // chats.
        let mut chats = installed(&demo()).manifest.mcp_servers["demo-chats"].clone();
        chats.timeout_seconds = 5;
        let Json(view) = patch(HashMap::from([("demo-chats".to_string(), chats)]))
            .await
            .expect("as the pack's");
        assert!(view.servers.contains_key("demo-chats"));
        let session = resolved(&s, &agent, false).await;
        assert!(session.mcp_servers["demo-chats"].chats);

        // One the agent has already, from before the pack was updated, is
        // kept as it is, so the others may still be changed.
        let mut config = config_of(&s.state, &agent).await;
        config["policy"]["mcp_servers"] = json!({"demo-files": otherwise("demo-files")});
        set_config(&s.state, &agent, config).await;
        let Json(kept) = patch(HashMap::from([
            ("demo-files".to_string(), otherwise("demo-files")),
            (
                "notes".to_string(),
                serde_json::from_value(json!({"binary": "notes"})).expect("server"),
            ),
        ]))
        .await
        .expect("kept");
        assert!(kept.servers.contains_key("notes"));
        assert_eq!(
            config_of(&s.state, &agent).await["policy"]["mcp_servers"]["demo-files"]["args"],
            json!(["everything"])
        );
    }

    #[tokio::test]
    async fn a_role_s_server_with_the_owner_s_chats_runs_for_the_pack_without_them() {
        let s = setup(true).await;
        let (member, team, _) = in_sales(&s.state, |policy| {
            policy.permissions.can_use_mcp = true;
            policy.mcp_servers = listed(&["demo-chats", "demo-files"]);
            policy.mcp_servers.get_mut("demo-chats").unwrap().chats = true;
        })
        .await;
        let agent = agent_of_user(&s.state, member, Some(team)).await;
        let Json(done) = enable(State(s.state.clone()), s.operator.clone(), on(&agent))
            .await
            .expect("enabled");
        assert!(
            done.mcp_servers_off.is_empty(),
            "{:?}",
            done.mcp_servers_off
        );
        assert_eq!(done.mcp_servers, ["demo-chats", "demo-files"]);
        let session = resolved(&s, &agent, true).await;
        assert!(session.mcp_servers["demo-chats"].enabled);
        assert!(!session.mcp_servers["demo-chats"].chats);

        // The agent's own policy listing other servers: the role's entry,
        // added for the pack, without them too.
        let mut config = config_of(&s.state, &agent).await;
        config["policy"] = json!({"mcp_servers": listed(&["demo-files"])});
        set_config(&s.state, &agent, config).await;
        let session = resolved(&s, &agent, true).await;
        assert_eq!(names(&session), ["demo-chats", "demo-files"]);
        assert!(!session.mcp_servers["demo-chats"].chats);
    }

    #[tokio::test]
    async fn what_enabling_would_do_is_said_before_and_nothing_is_done() {
        let s = setup(true).await;
        let plan_of = |s: &Setup, agent: &Agent| {
            let state = s.state.clone();
            let operator = s.operator.clone();
            let path = on(agent);
            async move {
                let Json(plan) = plan(State(state), operator, path).await.expect("plan");
                plan
            }
        };

        // Held to a role that allows the pack's least, with MCP and its
        // servers: the limits raised and MCP turned on, as enabling does.
        let (member, team, _) = in_sales(&s.state, |policy| {
            policy.permissions.can_use_mcp = true;
            policy.mcp_servers = listed(&["demo-chats", "demo-files"]);
        })
        .await;
        let agent = agent_of_user(&s.state, member, Some(team)).await;
        set_config(
            &s.state,
            &agent,
            json!({"policy": {"resource_limits": {"memory_mb": 1024}, "permissions": {"can_use_mcp": false}}}),
        )
        .await;
        let before = plan_of(&s, &agent).await;
        assert_eq!(before.refused, None);
        assert!(!before.enabled);
        assert_eq!(before.skills, ["demo"]);
        assert_eq!(
            before.limits,
            [Limit {
                limit: "memory_mb",
                from: 1024,
                to: 1536
            }],
            "pids_max is the role's 512 already"
        );
        assert!(before.mcp_turned_on);
        assert_eq!(before.mcp_servers, ["demo-chats", "demo-files"]);
        assert_eq!(before.chats_off, ["demo-chats"]);
        assert!(!before.restarts, "not running");
        assert!(
            config_of(&s.state, &agent).await.get(CONFIG_KEY).is_none(),
            "nothing done"
        );
        assert!(!skills_dir(&s.state, &agent).join("demo").exists());

        let Json(done) = enable(State(s.state.clone()), s.operator.clone(), on(&agent))
            .await
            .expect("enabled");
        assert_eq!(done.limits, before.limits, "as said");
        assert_eq!(done.mcp_turned_on, before.mcp_turned_on);
        assert_eq!(done.skills, before.skills);
        assert!(plan_of(&s, &agent).await.enabled);

        // A least above the owner's role: refused as enabling refuses it.
        let s = setup(true).await;
        let (other, team) = in_role(&s.state, "member").await;
        let agent = agent_of_user(&s.state, other, Some(team)).await;
        let refused = plan_of(&s, &agent).await.refused.expect("refused");
        assert_eq!(refused.status, 403);
        assert!(
            refused.error.contains("role member in the team Sales"),
            "{refused:?}"
        );
        assert!(
            matches!(refused.reason, Reason::RoleLimit { .. }),
            "{refused:?}"
        );
        let e = enable(State(s.state.clone()), s.operator.clone(), on(&agent))
            .await
            .expect_err("refused");
        assert_eq!(refusal_of(e), refused, "as said");

        // The answer: the message, and why, for a client to say it.
        let response = axum::response::IntoResponse::into_response(ApiError::from(refused));
        assert_eq!(response.status(), axum::http::StatusCode::FORBIDDEN);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let body: Value = serde_json::from_slice(&body).expect("json");
        assert!(
            body["error"]
                .as_str()
                .is_some_and(|e| e.starts_with("forbidden: the demo pack needs")),
            "{body}"
        );
        assert_eq!(body["refusal"]["status"], 403);
        assert_eq!(body["refusal"]["pack"], "demo");
        assert_eq!(body["refusal"]["reason"]["kind"], "role_limit");
        assert_eq!(
            body["refusal"]["reason"]["holder"],
            json!({"kind": "role", "role": "member", "team": "Sales"})
        );
        assert_eq!(body["refusal"]["reason"]["limits"][0]["limit"], "memory_mb");
        assert_eq!(body["refusal"]["reason"]["limits"][0]["needed"], 1536);

        // Only the operator asks.
        let someone = AuthedUser {
            operator: false,
            ..s.operator.clone()
        };
        let e = plan(State(s.state.clone()), someone, on(&agent))
            .await
            .expect_err("not the operator");
        assert!(matches!(e, ApiError::Forbidden(_)), "{e:?}");
    }

    /// The demo pack without its servers and limits, its tools needing the
    /// network or not (`network`), installed.
    fn install_network(s: &Setup, network: bool) {
        let top = format!("skills = [\"SKILL.md\"]\nnetwork = {network}\n");
        let record = installed(&manifest("demo", &top, ""));
        s.host.install("demo", &record.text().expect("record"));
        assert!(s.state.mounts.packs.reload());
    }

    fn egress(allowed: bool, proxy: bool) -> Value {
        json!({"policy": {
            "permissions": {"can_access_network": true},
            "network_policy": {"egress_allowed": allowed, "egress_proxy": proxy}
        }})
    }

    /// What the list says of the demo pack's one agent.
    async fn listed_network(s: &Setup) -> Option<Network> {
        let view = view(&s.state).await.expect("view");
        assert_eq!(view.packs[0].agents.len(), 1);
        view.packs[0].agents[0].network
    }

    #[tokio::test]
    async fn a_pack_that_needs_the_network_says_what_access_the_agent_has() {
        let s = setup(false).await;
        install_network(&s, true);
        for (allowed, proxy, access) in [
            (false, true, Access::Off),
            (true, true, Access::Allowlist),
            (true, false, Access::All),
        ] {
            let said = Some(Network {
                access,
                permitted: true,
            });
            let agent = agent_of_user(&s.state, s.operator.id, None).await;
            set_config(&s.state, &agent, egress(allowed, proxy)).await;
            let Json(before) = plan(State(s.state.clone()), s.operator.clone(), on(&agent))
                .await
                .expect("plan");
            assert_eq!(before.network, said);
            assert_eq!(before.refused, None, "never refused for want of it");
            let Json(done) = enable(State(s.state.clone()), s.operator.clone(), on(&agent))
                .await
                .expect("enabled");
            assert!(done.changed);
            assert_eq!(done.network, said);
            let config = config_of(&s.state, &agent).await;
            assert_eq!(
                config["policy"],
                egress(allowed, proxy)["policy"],
                "enabling leaves the access as it is"
            );
            assert_eq!(listed_network(&s).await, said);

            // Turned off once the pack is enabled.
            repo::update_config(&s.state.db, agent.id, None, |current| {
                let mut config = current.clone();
                config["policy"] = egress(false, proxy)["policy"].clone();
                Ok::<_, std::convert::Infallible>(config)
            })
            .await
            .expect("config")
            .unwrap();
            let off = Some(Network {
                access: Access::Off,
                permitted: true,
            });
            assert_eq!(listed_network(&s).await, off);
            let Json(now) = plan(State(s.state.clone()), s.operator.clone(), on(&agent))
                .await
                .expect("plan");
            assert!(now.enabled);
            assert_eq!(now.network, off);
            let Json(again) = enable(State(s.state.clone()), s.operator.clone(), on(&agent))
                .await
                .expect("already");
            assert!(!again.changed);
            assert_eq!(again.network, off);
            repo::delete(&s.state.db, agent.id).await.expect("deleted");
        }
    }

    #[tokio::test]
    async fn network_access_is_held_to_the_owner_s_role() {
        let s = setup(true).await;
        install_network(&s, true);
        // The agent's own settings turn it on; the role does not allow it.
        let (member, team, _) = in_sales(&s.state, |policy| {
            policy.network_policy.egress_allowed = false;
        })
        .await;
        let agent = agent_of_user(&s.state, member, Some(team)).await;
        set_config(&s.state, &agent, egress(true, false)).await;
        let Json(done) = enable(State(s.state.clone()), s.operator.clone(), on(&agent))
            .await
            .expect("not refused");
        let denied = Some(Network {
            access: Access::Off,
            permitted: false,
        });
        assert_eq!(done.network, denied);
        assert_eq!(listed_network(&s).await, denied);
        assert_eq!(
            serde_json::to_value(done.network).expect("json"),
            json!({"access": "off", "permitted": false})
        );
        let config = config_of(&s.state, &agent).await;
        assert_eq!(
            needing_network(&config, &s.state.mounts.packs.snapshot()),
            ["demo"]
        );

        // A role whose access goes through the proxy: the agent's does too.
        let s = setup(true).await;
        install_network(&s, true);
        let (member, team, _) = in_sales(&s.state, |policy| {
            policy.permissions.can_access_network = true;
            policy.network_policy.egress_allowed = true;
            policy.network_policy.egress_proxy = true;
        })
        .await;
        let agent = agent_of_user(&s.state, member, Some(team)).await;
        for (own, access) in [
            (egress(true, false), Access::Allowlist),
            (egress(false, false), Access::Off),
        ] {
            set_config(&s.state, &agent, own).await;
            let Json(said) = plan(State(s.state.clone()), s.operator.clone(), on(&agent))
                .await
                .expect("plan");
            assert_eq!(
                said.network,
                Some(Network {
                    access,
                    permitted: true
                })
            );
        }
    }

    /// The demo pack's `network` as enabling it for `agent` would say.
    async fn planned_network(s: &Setup, agent: &Agent) -> Option<Network> {
        let Json(said) = plan(State(s.state.clone()), s.operator.clone(), on(agent))
            .await
            .expect("plan");
        said.network
    }

    #[tokio::test]
    async fn network_access_goes_by_the_permission_and_protected_secrets_too() {
        let s = setup(false).await;
        install_network(&s, true);
        let agent = agent_of_user(&s.state, s.operator.id, None).await;
        let mut config = egress(true, false);
        config["policy"]["permissions"]["can_access_network"] = json!(false);
        set_config(&s.state, &agent, config).await;
        assert_eq!(
            planned_network(&s, &agent).await,
            Some(Network {
                access: Access::Off,
                permitted: true
            }),
            "egress without the permission is none"
        );

        // Protected secrets go only through the proxy.
        let mut config = egress(true, false);
        config["protect_secrets"] = json!(true);
        set_config(&s.state, &agent, config).await;
        assert_eq!(
            planned_network(&s, &agent).await,
            Some(Network {
                access: Access::Allowlist,
                permitted: true
            })
        );
    }

    #[tokio::test]
    async fn an_owner_in_no_team_may_not_turn_network_access_on() {
        let s = setup(true).await;
        install_network(&s, true);
        let user = lanting_db::repo::users::create(
            &s.state.db,
            lanting_db::repo::users::NewUser { display_name: "m" },
        )
        .await
        .expect("user");
        let agent = agent_of_user(&s.state, user.id, None).await;
        set_config(&s.state, &agent, egress(true, false)).await;
        assert_eq!(
            planned_network(&s, &agent).await,
            Some(Network {
                access: Access::Off,
                permitted: false
            })
        );
    }

    #[tokio::test]
    async fn an_agent_s_owner_is_told_which_of_its_packs_need_the_network() {
        let s = setup(true).await;
        install_network(&s, true);
        let (member, team, _) = in_sales(&s.state, |policy| {
            policy.network_policy.egress_allowed = false;
        })
        .await;
        let agent = agent_of_user(&s.state, member, Some(team)).await;
        let owner = AuthedUser {
            id: member,
            display_name: "m".into(),
            operator: false,
        };
        let web = |s: &Setup| {
            let state = s.state.clone();
            let owner = owner.clone();
            let id = agent.id.to_string();
            async move {
                let Json(view) = crate::api::search::agent_get(State(state), owner, Path(id))
                    .await
                    .expect("web access");
                serde_json::to_value(view).expect("json")
            }
        };
        assert_eq!(web(&s).await["network_packs"], json!([]), "not enabled");
        let _ = enable(State(s.state.clone()), s.operator.clone(), on(&agent))
            .await
            .expect("enabled");
        let said = web(&s).await;
        assert_eq!(said["network_packs"], json!(["demo"]));
        assert_eq!(said["egress_allowed"], false);
        assert_eq!(said["egress_permitted"], false);
        install_network(&s, false);
        assert_eq!(
            web(&s).await["network_packs"],
            json!([]),
            "needs it no more"
        );
    }

    #[tokio::test]
    async fn a_pack_that_does_not_need_the_network_says_nothing_of_it() {
        let s = setup(false).await;
        install_network(&s, false);
        let agent = agent_of_user(&s.state, s.operator.id, None).await;
        set_config(&s.state, &agent, egress(false, false)).await;
        let Json(before) = plan(State(s.state.clone()), s.operator.clone(), on(&agent))
            .await
            .expect("plan");
        assert_eq!(before.network, None);
        let Json(done) = enable(State(s.state.clone()), s.operator.clone(), on(&agent))
            .await
            .expect("enabled");
        assert_eq!(done.network, None);
        assert_eq!(listed_network(&s).await, None);
        let config = config_of(&s.state, &agent).await;
        assert!(needing_network(&config, &s.state.mounts.packs.snapshot()).is_empty());
    }

    #[tokio::test]
    async fn skills_that_cannot_be_placed_are_said_before_as_enabling_refuses_them() {
        let s = setup(false).await;
        let agent = agent_of_user(&s.state, s.operator.id, None).await;
        // Two skills that would be placed in the same folder.
        let record = installed(&manifest("demo", "skills = [\"a/open\", \"b/open\"]\n", ""));
        s.host.install("demo", &record.text().expect("record"));
        assert!(s.state.mounts.packs.reload());

        let Json(said) = plan(State(s.state.clone()), s.operator.clone(), on(&agent))
            .await
            .expect("plan");
        assert!(said.skills.is_empty(), "{said:?}");
        let refused = said.refused.expect("refused");
        assert_eq!(refused.status, 409);
        assert_eq!(refused.reason, Reason::FilesUnreadable);
        assert!(refused.error.contains("skills/demo-open/"), "{refused:?}");
        let e = enable(State(s.state.clone()), s.operator.clone(), on(&agent))
            .await
            .expect_err("refused");
        assert_eq!(refusal_of(e), refused, "as said");
        assert!(
            config_of(&s.state, &agent).await.get(CONFIG_KEY).is_none(),
            "nothing done"
        );
    }

    #[tokio::test]
    async fn the_packs_page_says_which_newer_release_the_daily_look_found() {
        let s = setup(false).await;
        let newer = |s: &Setup| {
            let state = s.state.clone();
            let operator = s.operator.clone();
            async move {
                let Json(page) = list(State(state), operator).await.expect("list");
                page.packs[0].newer.clone()
            }
        };
        assert_eq!(newer(&s).await, None, "not looked for yet");
        let records = s.state.mounts.packs.snapshot();
        s.state
            .upgrade
            .checks
            .check_packs_with_found(&records, "v0.2.0")
            .await;
        assert_eq!(newer(&s).await.as_deref(), Some("v0.2.0"));
        s.state
            .upgrade
            .checks
            .check_packs_with_found(&records, "v0.1.0")
            .await;
        assert_eq!(newer(&s).await, None, "the one installed");

        // A pack from a file is not looked for, whatever a release says.
        let mut record = installed(&demo());
        record.source = PackSource::File {
            path: "/root/demo.tar.gz".into(),
        };
        s.host.install("demo", &record.text().expect("record"));
        assert!(s.state.mounts.packs.reload());
        s.state
            .upgrade
            .checks
            .check_packs_with_found(&records, "v0.3.0")
            .await;
        assert_eq!(newer(&s).await, None);
    }

    #[tokio::test]
    async fn the_agent_s_mcp_settings_list_the_servers_its_packs_give_it() {
        let s = setup(false).await;
        let (_, role) = role_for(&s.state, s.operator.id, |policy| {
            policy.permissions.can_use_mcp = true;
        })
        .await;
        let agent = agent_of_user(&s.state, s.operator.id, None).await;
        let mcp = |s: &Setup| {
            let state = s.state.clone();
            let operator = s.operator.clone();
            let id = agent.id.to_string();
            async move {
                let Json(view) = crate::api::mcp::get(State(state), operator, Path(id))
                    .await
                    .expect("mcp");
                view
            }
        };
        assert!(mcp(&s).await.packs.is_empty(), "no pack enabled");

        let Json(done) = enable(State(s.state.clone()), s.operator.clone(), on(&agent))
            .await
            .expect("enabled");
        assert!(done.changed);
        let view = mcp(&s).await;
        assert!(
            view.servers.is_empty(),
            "the pack's are not the agent's own"
        );
        let listed: Vec<(&str, &str, bool, bool)> = view
            .packs
            .iter()
            .map(|p| (p.name.as_str(), p.pack.as_str(), p.chats, p.own))
            .collect();
        assert_eq!(
            listed,
            [
                ("demo-chats", "demo", true, false),
                ("demo-files", "demo", false, false)
            ]
        );
        assert!(
            view.packs.iter().all(|p| p.off.is_none()),
            "{:?}",
            view.packs
        );

        // The owner's role given a server of the same name, run otherwise:
        // said beside the pack's.
        let db = &s.state.db;
        let mut policy = roles::find_by_id(db, role).await.unwrap().unwrap().policy;
        policy.mcp_servers = HashMap::from([("demo-files".to_string(), otherwise("demo-files"))]);
        roles::set_policy(db, role, &policy).await.expect("policy");
        let view = mcp(&s).await;
        let files = view
            .packs
            .iter()
            .find(|p| p.name == "demo-files")
            .expect("listed");
        assert!(
            files
                .off
                .as_deref()
                .is_some_and(|why| why.contains("runs in its place")),
            "{:?}",
            files.off
        );

        // Removed from the host: none.
        std::fs::remove_file(s.host.dir().join("demo.toml")).expect("rm");
        assert!(s.state.mounts.packs.reload());
        assert!(mcp(&s).await.packs.is_empty());
    }

    #[tokio::test]
    async fn sessions_get_the_servers_of_the_packs_installed_now() {
        let s = setup(false).await;
        let agent = agent_of_user(&s.state, s.operator.id, None).await;
        let Json(done) = enable(State(s.state.clone()), s.operator.clone(), on(&agent))
            .await
            .expect("enabled");
        assert!(done.changed);
        // As the gateway sets it at startup; no other test sets it.
        policy_resolver::set_installed_packs(s.state.mounts.packs.clone());
        let agent = repo::find_by_id(&s.state.db, agent.id)
            .await
            .expect("find")
            .expect("agent");
        let session = policy_resolver::for_session(&s.state.db, &agent, false).await;
        assert_eq!(names(&session), ["demo-chats", "demo-files"]);

        std::fs::remove_file(s.host.dir().join("demo.toml")).expect("rm");
        assert!(s.state.mounts.packs.reload());
        let session = policy_resolver::for_session(&s.state.db, &agent, false).await;
        assert!(session.mcp_servers.is_empty(), "{:?}", names(&session));
    }
}
