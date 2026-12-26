//! HTTP API surface for the gateway.
//!
//! Each submodule owns the routes for one entity. [`ApiError`] is the
//! gateway's uniform handler-return type and turns into a JSON error body
//! with an appropriate status code.

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use lanting_db::DbError;
use serde_json::json;

/// Longest one WebSocket send to a browser or channel adapter may take. A peer
/// that stops reading is disconnected after this instead of holding its
/// session open.
pub(crate) const WS_SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

pub mod agents;
pub mod approvals;
pub mod audit;
pub mod bootstrap;
pub mod channel;
pub mod chat_apps;
pub mod conversation;
pub mod credentials;
pub mod cron;
pub mod files;
pub mod llm;
pub mod login;
pub mod mcp;
pub mod me;
pub mod media;
pub mod members;
pub mod memory;
pub mod models;
pub mod packs;
pub mod requests;
pub mod roles;
pub mod search;
pub mod secrets;
pub mod skills;
pub mod tasks;
pub mod team_credentials;
pub mod teams;
pub mod update;
pub mod usage;
pub mod webchat_ws;
pub mod webhooks;

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ApiError {
    #[error("not found")]
    NotFound,

    #[error("conflict: {0}")]
    Conflict(String),

    /// Called more often than it takes (a webhook's calls a minute).
    #[error("too many requests: {0}")]
    TooManyRequests(String),

    /// Not now: the gateway is restarting.
    #[error("unavailable: {0}")]
    Unavailable(String),

    #[error("bad request: {0}")]
    BadRequest(String),

    /// Caller is not authenticated, OR an authentication token they
    /// presented didn't match. Distinct from `Forbidden` which means
    /// "authenticated but not allowed". Used by channel adapter WS
    /// upgrade when X-Adapter-Token is missing or wrong.
    #[error("unauthorized")]
    Unauthorized,

    /// Authenticated but the policy doesn't allow this action — quota
    /// exhausted, capability disabled, etc.
    #[error("forbidden: {0}")]
    Forbidden(String),

    #[error("upstream provider error: {0}")]
    Upstream(String),

    #[error("no usable credential for provider {0:?}")]
    NoCredential(String),

    /// The agent could not be brought up; says why, e.g. what its
    /// runtime printed before it exited. A 500 that, unlike `Internal`,
    /// keeps its message: proxies tend to replace a 502 or 503.
    #[error("{0}")]
    AgentFailed(String),

    #[error("internal: {0}")]
    Internal(String),

    /// A pack refused for an agent (issue #520): 403 or 409, as its
    /// `status` says, with why in words a client may put in its own
    /// (`refusal`, beside `error`).
    #[error("{}", refused_text(.0))]
    PackRefused(Box<packs::Refused>),

    /// A chat app, or a change to one, refused (issue #519): 400 or 409, as
    /// its `status` says, with why in words a client may put in its own
    /// (`refusal`, beside `error`).
    #[error("{}", chat_app_refused_text(.0))]
    ChatAppRefused(Box<chat_apps::Refused>),
}

/// How a chat app refused is said: as `BadRequest` or `Conflict` would say
/// it.
fn chat_app_refused_text(refused: &chat_apps::Refused) -> String {
    if refused.status == 409 {
        format!("conflict: {}", refused.error)
    } else {
        format!("bad request: {}", refused.error)
    }
}

/// How a pack refused for an agent is said: as `Forbidden` or `Conflict`
/// would say it.
fn refused_text(refused: &packs::Refused) -> String {
    if refused.status == 403 {
        format!("forbidden: {}", refused.error)
    } else {
        format!("conflict: {}", refused.error)
    }
}

impl From<DbError> for ApiError {
    fn from(e: DbError) -> Self {
        match e {
            DbError::NotFound => Self::NotFound,
            DbError::Conflict(c) => Self::Conflict(c.to_string()),
            DbError::InvalidValue { column, message } => {
                Self::BadRequest(format!("invalid {column}: {message}"))
            }
            other => Self::Internal(other.to_string()),
        }
    }
}

impl From<lanting_core::Error> for ApiError {
    fn from(e: lanting_core::Error) -> Self {
        use lanting_core::Error;
        match e {
            Error::InvalidPolicy(_) | Error::InvalidId(_) | Error::InvalidMessage(_) => {
                Self::BadRequest(e.to_string())
            }
            other => Self::Internal(other.to_string()),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, message) = match &self {
            Self::NotFound => (StatusCode::NOT_FOUND, self.to_string()),
            Self::Conflict(_) => (StatusCode::CONFLICT, self.to_string()),
            Self::TooManyRequests(_) => (StatusCode::TOO_MANY_REQUESTS, self.to_string()),
            Self::Unavailable(_) => (StatusCode::SERVICE_UNAVAILABLE, self.to_string()),
            Self::BadRequest(_) => (StatusCode::BAD_REQUEST, self.to_string()),
            Self::Unauthorized => (StatusCode::UNAUTHORIZED, self.to_string()),
            Self::Forbidden(_) => (StatusCode::FORBIDDEN, self.to_string()),
            Self::Upstream(_) => (StatusCode::BAD_GATEWAY, self.to_string()),
            Self::NoCredential(_) => (StatusCode::SERVICE_UNAVAILABLE, self.to_string()),
            Self::AgentFailed(_) => (StatusCode::INTERNAL_SERVER_ERROR, self.to_string()),
            Self::Internal(_) => (StatusCode::INTERNAL_SERVER_ERROR, "internal error".into()),
            Self::PackRefused(refused) => {
                let status = if refused.status == 403 {
                    StatusCode::FORBIDDEN
                } else {
                    StatusCode::CONFLICT
                };
                return (
                    status,
                    Json(json!({ "error": self.to_string(), "refusal": refused })),
                )
                    .into_response();
            }
            Self::ChatAppRefused(refused) => {
                let status = if refused.status == 409 {
                    StatusCode::CONFLICT
                } else {
                    StatusCode::BAD_REQUEST
                };
                return (
                    status,
                    Json(json!({ "error": self.to_string(), "refusal": refused })),
                )
                    .into_response();
            }
        };
        (status, Json(json!({ "error": message }))).into_response()
    }
}
