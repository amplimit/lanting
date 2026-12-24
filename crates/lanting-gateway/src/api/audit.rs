//! `/teams/{id}/audit-log`, `/settings/audit-log` and `/me/audit-log` —
//! audit log read API.
//!
//! Read-only. Pagination is `before=<rfc3339>&before_id=<id>&limit=100`
//! -style: pass `next_before` and `next_before_id` of a page back, get the
//! next one; `before` alone gives what is older than it, skipping the rest
//! of its millisecond. Default limit 100, max 500.
//!
//! Authorisation:
//! - Team scope: caller must be a team admin AND the team's `policy.
//!   admin_visibility.can_view_audit_log` must be true
//!   (default `true` for admins). Members without admin role get 403.
//! - Gateway scope (`/settings/audit-log`): the gateway's own events,
//!   updates, backups, sign-ins, accounts and its settings, by anyone. Its
//!   operators only (issue #512).
//! - User scope (`/me/audit-log`): the calling user can see actions
//!   they themselves performed. Always allowed.
//!
//! JSON only; CSV is `jq` user-side — `jq -r ...` from the command
//! line covers the rare
//! CSV need without a code path that grows stale.

use axum::Json;
use axum::extract::{Path, Query, State};
use chrono::{DateTime, Utc};
use lanting_core::{AgentId, TeamId, UserId};
use lanting_db::repo::audit::{self as repo, AddressMatch, AuditEntry, ListFilter};
use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use std::str::FromStr as _;

use crate::AppState;
use crate::api::ApiError;
use crate::auth::AuthedUser;
use crate::perm;

const DEFAULT_LIMIT: u32 = 100;
const MAX_LIMIT: u32 = 500;

#[derive(Debug, Deserialize)]
pub struct AuditQuery {
    pub user_id: Option<String>,
    pub agent_id: Option<String>,
    pub action_prefix: Option<String>,
    /// The client address of a sign-in: an address, or the beginning of one.
    pub ip: Option<String>,
    pub before: Option<DateTime<Utc>>,
    /// With `before`, the id of the last entry of the page before.
    pub before_id: Option<String>,
    pub limit: Option<u32>,
}

#[derive(Debug, Serialize)]
pub struct AuditEntryView {
    pub id: String,
    pub team_id: Option<String>,
    pub user_id: String,
    pub agent_id: Option<String>,
    pub action: String,
    pub details: serde_json::Value,
    pub created_at: DateTime<Utc>,
}

#[cfg(test)]
#[test]
fn an_agents_stderr_is_not_shown_in_the_audit_log() {
    let entry = AuditEntry {
        id: "e".into(),
        team_id: None,
        user_id: lanting_core::UserId::new(),
        agent_id: None,
        action: "agent.restart_abandoned".into(),
        details: serde_json::json!({"failures": 6, "stderr": ["user text in a panic"]}),
        created_at: Utc::now(),
    };
    let view = AuditEntryView::from(entry);
    assert_eq!(view.details, serde_json::json!({"failures": 6}));
}

impl From<AuditEntry> for AuditEntryView {
    fn from(mut e: AuditEntry) -> Self {
        // An agent's stderr can quote its conversations (a panic message,
        // an MCP server's log), which the audit log's readers may not be
        // allowed to see. Its owner sees it on the agent; the operator in
        // the journal and `lanting doctor`.
        if let Some(details) = e.details.as_object_mut() {
            details.remove("stderr");
        }
        Self {
            id: e.id,
            team_id: e.team_id.map(|t| t.to_string()),
            user_id: e.user_id.to_string(),
            agent_id: e.agent_id.map(|a| a.to_string()),
            action: e.action,
            details: e.details,
            created_at: e.created_at,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct AuditListResponse {
    pub entries: Vec<AuditEntryView>,
    /// Next-page anchor: pass this back as `?before=<value>` to walk
    /// older entries. `None` when the page is the last one.
    pub next_before: Option<DateTime<Utc>>,
    /// Passed back as `?before_id=` with `next_before`, the entries of the
    /// same millisecond as the last one shown come too.
    pub next_before_id: Option<String>,
}

/// `GET /teams/{id}/audit-log` — admin-only AND the admin's role
/// policy must grant `admin_visibility.can_view_audit_log`. The
/// default is `true` for the seeded admin role; admins who narrow
/// their own role policy can also lock themselves out of this view
/// — surfaced as 403 with a clear message.
pub async fn list_for_team(
    State(state): State<AppState>,
    user: AuthedUser,
    Path(team): Path<String>,
    Query(q): Query<AuditQuery>,
) -> Result<Json<AuditListResponse>, ApiError> {
    let team = parse_team(&team)?;
    perm::require_admin(&state.db, user.id, team).await?;

    // Look up the admin's per-team role and consult the policy flag.
    // The membership join is cheap and we already know `is_admin`
    // from the require_admin check above; we just need the policy.
    let membership = lanting_db::repo::team_memberships::find(&state.db, user.id, team)
        .await?
        .ok_or(ApiError::NotFound)?;
    let role = lanting_db::repo::roles::find_by_id(&state.db, membership.role_id)
        .await?
        .ok_or(ApiError::Internal("admin role row missing".into()))?;
    if !role.policy.admin_visibility.can_view_audit_log {
        return Err(ApiError::Forbidden(
            "your role's policy disables admin_visibility.can_view_audit_log".into(),
        ));
    }

    let filter = build_filter(Some(team), &q)?;
    let entries = repo::list(&state.db, filter).await?;
    Ok(Json(into_response(entries)))
}

/// `GET /settings/audit-log` — the gateway's own events, whoever did them
/// ([`crate::audit::GATEWAY_ACTIONS`]): its operators' only.
pub async fn list_for_gateway(
    State(state): State<AppState>,
    user: AuthedUser,
    Query(q): Query<AuditQuery>,
) -> Result<Json<AuditListResponse>, ApiError> {
    if !user.operator {
        return Err(ApiError::Forbidden(
            "the gateway's audit log: only its operator reads it".into(),
        ));
    }
    let filter = ListFilter {
        actions: crate::audit::GATEWAY_ACTIONS,
        ..build_filter(None, &q)?
    };
    let entries = repo::list(&state.db, filter).await?;
    Ok(Json(into_response(entries)))
}

/// `GET /me/audit-log` — caller's own actions only.
pub async fn list_for_self(
    State(state): State<AppState>,
    user: AuthedUser,
    Query(mut q): Query<AuditQuery>,
) -> Result<Json<AuditListResponse>, ApiError> {
    // Force the user_id filter to `self` regardless of what the query
    // string says — defence against accidentally exposing another
    // user's actions through this endpoint.
    q.user_id = Some(user.id.to_string());
    let filter = build_filter(None, &q)?;
    let entries = repo::list(&state.db, filter).await?;
    Ok(Json(into_response(entries)))
}

fn build_filter(team_id: Option<TeamId>, q: &AuditQuery) -> Result<ListFilter, ApiError> {
    let user_id = q
        .user_id
        .as_deref()
        .map(UserId::from_str)
        .transpose()
        .map_err(|_| ApiError::BadRequest("invalid user_id filter".into()))?;
    let agent_id = q
        .agent_id
        .as_deref()
        .map(AgentId::from_str)
        .transpose()
        .map_err(|_| ApiError::BadRequest("invalid agent_id filter".into()))?;
    Ok(ListFilter {
        team_id,
        user_id,
        agent_id,
        action_prefix: q.action_prefix.clone(),
        actions: &[],
        ip: q
            .ip
            .as_deref()
            .map(str::trim)
            .filter(|ip| !ip.is_empty())
            .map(address_match)
            .transpose()?,
        before: q.before,
        before_id: q.before.and(q.before_id.clone()),
        limit: q.limit.unwrap_or(DEFAULT_LIMIT).min(MAX_LIMIT),
    })
}

/// What `ip` of a query asks for: that address as the gateway writes it, or
/// the addresses whose text begins so (`1` is the beginning of `10.0.0.1`).
fn address_match(ip: &str) -> Result<AddressMatch, ApiError> {
    if let Ok(address) = IpAddr::from_str(ip) {
        return Ok(AddressMatch::Is(address.to_canonical().to_string()));
    }
    if ip.len() <= 45
        && ip
            .bytes()
            .all(|b| b.is_ascii_hexdigit() || b == b'.' || b == b':')
    {
        let ip = ip.to_ascii_lowercase();
        // An IPv4 address in IPv6 form is written as IPv4.
        let ip = match ip.strip_prefix("::ffff:") {
            Some(v4) if !v4.is_empty() && v4.bytes().all(|b| b.is_ascii_digit() || b == b'.') => {
                v4.to_string()
            }
            _ => ip,
        };
        return Ok(AddressMatch::Begins(ip));
    }
    Err(ApiError::BadRequest(
        "ip: an IP address, or the beginning of one".into(),
    ))
}

fn into_response(entries: Vec<AuditEntry>) -> AuditListResponse {
    let next_before = entries.last().map(|e| e.created_at);
    let next_before_id = entries.last().map(|e| e.id.clone());
    AuditListResponse {
        entries: entries.into_iter().map(AuditEntryView::from).collect(),
        next_before,
        next_before_id,
    }
}

fn parse_team(s: &str) -> Result<TeamId, ApiError> {
    TeamId::from_str(s).map_err(|_| ApiError::BadRequest("invalid team id".into()))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;
    use lanting_db::repo::teams::{NewTeam, create as create_team};
    use lanting_db::repo::users::{NewUser, create as create_user};
    use serde_json::json;

    fn reader(state: &AppState, operator: bool) -> AuthedUser {
        AuthedUser {
            id: state.bootstrap_user_id,
            display_name: "ada".into(),
            operator,
        }
    }

    fn asking(action_prefix: Option<&str>, user_id: Option<UserId>) -> AuditQuery {
        AuditQuery {
            user_id: user_id.map(|u| u.to_string()),
            agent_id: None,
            action_prefix: action_prefix.map(str::to_string),
            ip: None,
            before: None,
            before_id: None,
            limit: None,
        }
    }

    async fn shown(state: &AppState, q: AuditQuery) -> Vec<String> {
        let Json(page) = list_for_gateway(State(state.clone()), reader(state, true), Query(q))
            .await
            .expect("list");
        let mut actions: Vec<String> = page.entries.into_iter().map(|e| e.action).collect();
        actions.sort();
        actions
    }

    #[tokio::test]
    async fn the_operator_reads_the_gateways_own_events_by_anyone() {
        let (state, _) = crate::auth::tests::state_with(false).await;
        let bob = create_user(
            &state.db,
            NewUser {
                display_name: "bob",
            },
        )
        .await
        .unwrap()
        .id;
        let team = create_team(&state.db, NewTeam { name: "ops" })
            .await
            .unwrap()
            .id;
        let db = &state.db;
        crate::audit::record_user_action(db, bob, "update.started", json!({"to": "v1.0.0"})).await;
        crate::audit::record_user_action(db, bob, "backup.made", json!({})).await;
        crate::audit::record_user_action(db, bob, "login.signed_in", json!({})).await;
        crate::audit::record_user_action(
            db,
            state.bootstrap_user_id,
            "llm.models.updated",
            json!({}),
        )
        .await;
        // A team's, someone's own, and an agent's of which the agent is gone.
        crate::audit::record(db, bob, Some(team), None, "member.added", json!({})).await;
        crate::audit::record_user_action(db, bob, "user.timezone.updated", json!({})).await;
        crate::audit::record_user_action(db, bob, "web.fetch", json!({"url": "https://a.example"}))
            .await;

        assert_eq!(
            shown(&state, asking(None, None)).await,
            [
                "backup.made",
                "llm.models.updated",
                "login.signed_in",
                "update.started"
            ]
        );
        assert_eq!(
            shown(&state, asking(Some("update."), Some(bob))).await,
            ["update.started"]
        );
        assert!(
            shown(&state, asking(Some("web."), None)).await.is_empty(),
            "a prefix does not widen what is shown"
        );
    }

    #[tokio::test]
    async fn only_an_operator_reads_the_gateways_events() {
        let (state, _) = crate::auth::tests::state_with(false).await;
        let refused = list_for_gateway(
            State(state.clone()),
            reader(&state, false),
            Query(asking(None, None)),
        )
        .await;
        assert!(matches!(refused, Err(ApiError::Forbidden(_))));
    }

    #[tokio::test]
    async fn sign_ins_are_found_by_the_client_address() {
        let (state, _) = crate::auth::tests::state_with(false).await;
        let db = &state.db;
        let bob = state.bootstrap_user_id;
        for ip in ["203.0.113.5", "203.0.113.51", "2001:db8::7"] {
            crate::audit::record_user_action(db, bob, "login.signed_in", json!({ "ip": ip })).await;
        }
        let by = |ip: &str| AuditQuery {
            ip: Some(ip.to_string()),
            ..asking(None, None)
        };
        for (ip, found) in [
            ("203.0.113.5", 1),
            (" ::ffff:203.0.113.5 ", 1),
            ("203.0.113.", 2),
            ("::FFFF:203.0.113.", 2),
            ("2", 3),
            ("2001:DB8:", 1),
            ("", 3),
            ("192.0.2.1", 0),
        ] {
            assert_eq!(shown(&state, by(ip)).await.len(), found, "{ip:?}");
        }
        for bad in ["203.0.113.5' OR 1=1", "%", "localhost"] {
            let refused =
                list_for_gateway(State(state.clone()), reader(&state, true), Query(by(bad))).await;
            assert!(matches!(refused, Err(ApiError::BadRequest(_))), "{bad}");
        }
    }
}
