//! Updating Lanting and backing it up from the dashboard (issue #501).
//!
//! - `GET /settings/update`: the version that runs, the last look for a
//!   newer release and what would become of each component, whether the
//!   dashboard can start a run here (and why not), and the latest run.
//! - `POST /settings/update/check`: look again now (a look a moment after
//!   the last is answered with it, `cached: true`), and check the components
//!   in the background (`components_pending: true` until that is done).
//! - `POST /settings/update/start` `{"release": "vX.Y.Z", "confirm": true}`:
//!   back up, then install the release the gateway found, which must be the
//!   one the page showed.
//! - `GET /settings/update/run`: the latest run, for a page to follow it.
//! - `GET /settings/backups`: the backups in the gateway's `HOME`, and how to
//!   restore each on the server. None can be downloaded: a backup holds
//!   everyone's chats and files.
//! - `POST /settings/backups` `{"confirm": true}`: back up now.
//!
//! Only the gateway's operator may, and a page of another site may start
//! nothing, whether or not the dashboard asks for a login.

use axum::Json;
use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::AppState;
use crate::api::ApiError;
use crate::auth::AuthedUser;
use crate::upgrade::{Job, Tag};

/// What `must_operate` names.
const WHAT: &str = "updates and backups";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartUpdate {
    /// The release the page showed, as its tag.
    pub release: String,
    /// The operator saw what happens: the release, that agents restart,
    /// where the backup goes.
    pub confirm: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartBackup {
    pub confirm: bool,
}

/// Refuses a request a page of another site sent.
fn same_site(headers: &HeaderMap, state: &AppState) -> Result<(), ApiError> {
    if crate::login::foreign(headers, state) {
        return Err(ApiError::Forbidden(
            "this was sent by another site's page".into(),
        ));
    }
    Ok(())
}

/// The body, or why it is not one.
fn body<T>(body: Result<Json<T>, JsonRejection>) -> Result<T, ApiError> {
    body.map(|Json(body)| body)
        .map_err(|e| ApiError::BadRequest(e.body_text()))
}

/// Everything the update page shows; `cached` when the look asked for was
/// answered with the last.
async fn overview(state: &AppState, cached: bool) -> Value {
    let upgrade = &state.upgrade;
    let looked = upgrade.checks.looked();
    let components = upgrade.components();
    let latest = looked.latest.as_ref();
    let available = upgrade.availability().await;
    let current = env!("CARGO_PKG_VERSION");
    json!({
        "current": current,
        "check": {
            "auto": upgrade.settings.auto_check,
            "checked_at": looked.checked_at,
            "latest": latest.map(|l| &l.tag),
            "newer": latest.is_some_and(|l| lanting_core::release::newer(&l.tag, current)),
            "notes": latest.map(|l| &l.notes),
            "url": latest.and_then(|l| l.url.as_ref()),
            "published_at": latest.and_then(|l| l.published_at.as_ref()),
            "error": looked.error,
            "cached": cached,
            "components": components.rows,
            "components_at": components.at,
            "components_error": components.error,
            "components_pending": components.pending,
        },
        "dashboard": {
            "enabled": upgrade.settings.dashboard_may_start(),
            "available": available.is_ok(),
            "reason": available.as_ref().err(),
            "reason_text": available.as_ref().err().map(|r| r.says()),
        },
        "run": upgrade.run().await,
    })
}

/// `GET /settings/update`.
pub async fn get(State(state): State<AppState>, user: AuthedUser) -> Result<Json<Value>, ApiError> {
    user.must_operate(WHAT)?;
    Ok(Json(overview(&state, false).await))
}

/// `POST /settings/update/check`: as `GET /settings/update`, having looked
/// for the latest release; the components are checked meanwhile.
pub async fn check(
    State(state): State<AppState>,
    user: AuthedUser,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    user.must_operate(WHAT)?;
    same_site(&headers, &state)?;
    // The packs' newer releases too, where the gateway looks daily.
    let installed = state.mounts.packs.snapshot();
    let packs = state.upgrade.settings.auto_check.then_some(&*installed);
    let cached = state.upgrade.check(&state.http, packs).await;
    Ok(Json(overview(&state, cached).await))
}

/// The run started, as `202 Accepted`.
fn accepted(run: Value) -> Response {
    (StatusCode::ACCEPTED, Json(json!({ "run": run }))).into_response()
}

/// `POST /settings/update/start`.
pub async fn start(
    State(state): State<AppState>,
    user: AuthedUser,
    headers: HeaderMap,
    asked: Result<Json<StartUpdate>, JsonRejection>,
) -> Result<Response, ApiError> {
    user.must_operate(WHAT)?;
    same_site(&headers, &state)?;
    let asked = body(asked)?;
    if !asked.confirm {
        return Err(ApiError::BadRequest(
            "confirm the update: \"confirm\": true".into(),
        ));
    }
    if Tag::parse(&asked.release).is_none() {
        return Err(ApiError::BadRequest(format!(
            "{:?} is not a release, such as v0.4.2",
            asked.release
        )));
    }
    let upgrade = &state.upgrade;
    if !upgrade.settings.dashboard_may_start() {
        return Err(ApiError::Forbidden(
            crate::upgrade::Reason::Disabled.says().into(),
        ));
    }
    // The release comes from what the gateway found, never from the page.
    let tag = upgrade.release_for(&asked.release)?;
    let run = upgrade
        .start(
            Job::Update(tag),
            user.id,
            &state.db,
            state.bootstrap_user_id,
        )
        .await?;
    Ok(accepted(run))
}

/// `GET /settings/update/run`.
pub async fn run(State(state): State<AppState>, user: AuthedUser) -> Result<Json<Value>, ApiError> {
    user.must_operate(WHAT)?;
    Ok(Json(json!({ "run": state.upgrade.run().await })))
}

/// `GET /settings/backups`.
pub async fn backups(
    State(state): State<AppState>,
    user: AuthedUser,
) -> Result<Json<crate::upgrade::Backups>, ApiError> {
    user.must_operate(WHAT)?;
    let upgrade = std::sync::Arc::clone(&state.upgrade);
    let backups = tokio::task::spawn_blocking(move || upgrade.backups())
        .await
        .map_err(|e| ApiError::Internal(format!("listing backups: {e}")))?;
    Ok(Json(backups))
}

/// `POST /settings/backups`.
pub async fn back_up(
    State(state): State<AppState>,
    user: AuthedUser,
    headers: HeaderMap,
    asked: Result<Json<StartBackup>, JsonRejection>,
) -> Result<Response, ApiError> {
    user.must_operate(WHAT)?;
    same_site(&headers, &state)?;
    if !body(asked)?.confirm {
        return Err(ApiError::BadRequest(
            "confirm the backup: \"confirm\": true".into(),
        ));
    }
    let run = state
        .upgrade
        .start(Job::Backup, user.id, &state.db, state.bootstrap_user_id)
        .await?;
    Ok(accepted(run))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;
    use axum::http::header;
    use std::sync::Arc;

    use crate::upgrade::tests::{Script, on_host, server};

    fn headers(origin: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "127.0.0.1:3000".parse().unwrap());
        if let Some(origin) = origin {
            headers.insert(header::ORIGIN, origin.parse().unwrap());
        }
        headers
    }

    fn operator(state: &AppState, operator: bool) -> AuthedUser {
        AuthedUser {
            id: state.bootstrap_user_id,
            display_name: "ada".into(),
            operator,
        }
    }

    fn asking(release: &str) -> Result<Json<StartUpdate>, JsonRejection> {
        Ok(Json(StartUpdate {
            release: release.into(),
            confirm: true,
        }))
    }

    fn found() -> crate::update_check::Latest {
        crate::update_check::Latest {
            tag: "v999.0.0".into(),
            notes: "Notes.".into(),
            url: None,
            published_at: None,
        }
    }

    /// A gateway on a host whose programs answer as `script` does, which
    /// found `v999.0.0`.
    async fn gateway_with(root: &std::path::Path, script: Arc<Script>) -> AppState {
        let (mut state, _) = crate::auth::tests::state_with(false).await;
        let upgrade = on_host(root, script);
        upgrade.checks.note(Ok(found()));
        state.upgrade = Arc::new(upgrade);
        state
    }

    /// A gateway that runs as the unit, whose `lanting-update` is `unit`,
    /// and which found `v999.0.0`.
    async fn gateway(root: &std::path::Path, unit: &'static str) -> AppState {
        gateway_with(root, Arc::new(server(unit))).await
    }

    async fn status(
        state: &AppState,
        user: AuthedUser,
        origin: Option<&str>,
        asked: Result<Json<StartUpdate>, JsonRejection>,
    ) -> StatusCode {
        match start(State(state.clone()), user, headers(origin), asked).await {
            Ok(response) => response.status(),
            Err(e) => e.into_response().status(),
        }
    }

    async fn started(state: &AppState) -> Vec<Value> {
        lanting_db::repo::audit::list(
            &state.db,
            lanting_db::repo::audit::ListFilter {
                limit: 10,
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.action == "update.started")
        .map(|e| e.details)
        .collect()
    }

    #[tokio::test]
    async fn an_update_starts_only_for_the_operator_and_the_release_found() {
        let root = tempfile::tempdir().unwrap();
        let state = gateway(root.path(), "inactive").await;
        let same = Some("http://127.0.0.1:3000");

        let not_operator = operator(&state, false);
        assert_eq!(
            status(&state, not_operator, same, asking("v999.0.0")).await,
            StatusCode::FORBIDDEN
        );
        let elsewhere = Some("https://evil.example.com");
        assert_eq!(
            status(
                &state,
                operator(&state, true),
                elsewhere,
                asking("v999.0.0")
            )
            .await,
            StatusCode::FORBIDDEN,
            "another site's page"
        );
        for bad in ["0.4.2", "v999.0.0 --no-backup", "latest"] {
            assert_eq!(
                status(&state, operator(&state, true), same, asking(bad)).await,
                StatusCode::BAD_REQUEST,
                "{bad}"
            );
        }
        let unconfirmed = Ok(Json(StartUpdate {
            release: "v999.0.0".into(),
            confirm: false,
        }));
        assert_eq!(
            status(&state, operator(&state, true), same, unconfirmed).await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            status(&state, operator(&state, true), same, asking("v998.0.0")).await,
            StatusCode::CONFLICT,
            "not what the gateway found"
        );
        assert!(started(&state).await.is_empty());

        let response = start(
            State(state.clone()),
            operator(&state, true),
            headers(same),
            asking("v999.0.0"),
        )
        .await
        .expect("started");
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let run: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(run["run"]["effective"], "running");
        assert_eq!(run["run"]["step"], "launch");
        assert_eq!(run["run"]["to"], "v999.0.0");
        let events = started(&state).await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["to"], "v999.0.0");
        assert_eq!(events[0]["from"], env!("CARGO_PKG_VERSION"));
        assert_eq!(events[0]["run_id"], run["run"]["run_id"]);
        assert_eq!(events[0]["keep"], 5);
        assert!(events[0]["backup_dir"].as_str().unwrap().ends_with("home"));
    }

    #[tokio::test]
    async fn the_launched_command_holds_only_the_release_found_and_ids() {
        let root = tempfile::tempdir().unwrap();
        let script = Arc::new(server("inactive"));
        let state = gateway_with(root.path(), Arc::clone(&script)).await;
        let response = start(
            State(state.clone()),
            operator(&state, true),
            headers(None),
            asking("v999.0.0"),
        )
        .await
        .expect("started");
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let calls = script.calls.lock().unwrap().clone();
        let (program, args) = calls
            .iter()
            .find(|(program, _)| program.ends_with("systemd-run"))
            .expect("systemd-run");
        assert_eq!(program, "/usr/bin/systemd-run");
        assert!(
            args.contains(&"--service-type=exec".to_string()),
            "systemd 255"
        );
        let command: Vec<&str> = args
            .iter()
            .map(String::as_str)
            .skip_while(|a| !a.ends_with("/bin/lanting"))
            .collect();
        assert_eq!(command[1..4], ["update", "--version", "v999.0.0"]);
        assert_eq!(command[4], "--from-dashboard");
        assert!(uuid::Uuid::parse_str(command[5]).is_ok());
        let user = state.bootstrap_user_id.to_string();
        assert_eq!(command[6..], ["--started-by", user.as_str()]);
    }

    #[tokio::test]
    async fn nothing_starts_while_a_run_goes_or_where_it_cannot() {
        let root = tempfile::tempdir().unwrap();
        let same = Some("http://127.0.0.1:3000");

        let busy = gateway(root.path(), "active").await;
        assert_eq!(
            status(&busy, operator(&busy, true), same, asking("v999.0.0")).await,
            StatusCode::CONFLICT,
            "lanting-update is loaded"
        );

        let state = gateway(root.path(), "inactive").await;
        let lock = root.path().join("bin").join(".lanting-update.flock");
        std::fs::write(&lock, "1\n").unwrap();
        let holder = std::fs::File::open(&lock).unwrap();
        holder.lock().unwrap();
        assert_eq!(
            status(&state, operator(&state, true), same, asking("v999.0.0")).await,
            StatusCode::CONFLICT,
            "lanting update runs on the server"
        );
        drop(holder);
        // A lock that cannot be read says nothing either way.
        std::fs::remove_file(&lock).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", &lock).unwrap();
        assert_eq!(
            status(&state, operator(&state, true), same, asking("v999.0.0")).await,
            StatusCode::SERVICE_UNAVAILABLE,
            "cannot tell whether lanting update runs"
        );
        std::fs::remove_file(&lock).unwrap();

        state.upgrade.settings.reload(
            &crate::config::GatewayConfig::from_toml("update_from_dashboard = false").unwrap(),
        );
        assert_eq!(
            status(&state, operator(&state, true), same, asking("v999.0.0")).await,
            StatusCode::FORBIDDEN,
            "switched off"
        );
        let overview = overview(&state, false).await;
        assert_eq!(overview["dashboard"]["enabled"], false);
        assert_eq!(overview["dashboard"]["available"], false);
        assert_eq!(overview["dashboard"]["reason"], "disabled");
        assert_eq!(overview["check"]["latest"], "v999.0.0");
        assert_eq!(overview["check"]["notes"], "Notes.");
        assert_eq!(overview["check"]["newer"], true);
        assert_eq!(overview["run"], Value::Null);

        // Not the unit's main process.
        let script = Script::answering(|program, args| match (program, args) {
            ("systemctl", "show -p MainPID --value lanting") => (0, "1\n".into(), String::new()),
            _ => (0, String::new(), String::new()),
        });
        let moved = gateway_with(root.path(), Arc::new(script)).await;
        assert_eq!(
            status(&moved, operator(&moved, true), same, asking("v999.0.0")).await,
            StatusCode::FORBIDDEN
        );
        let overview = super::overview(&moved, false).await;
        assert_eq!(overview["dashboard"]["reason"], "not_systemd_unit");
    }

    #[tokio::test]
    async fn a_backup_is_asked_for_whole() {
        let root = tempfile::tempdir().unwrap();
        let state = gateway(root.path(), "inactive").await;
        let rejected = back_up(
            State(state.clone()),
            operator(&state, true),
            headers(None),
            Ok(Json(StartBackup { confirm: false })),
        )
        .await
        .expect_err("not confirmed");
        assert_eq!(rejected.into_response().status(), StatusCode::BAD_REQUEST);
        let response = back_up(
            State(state.clone()),
            operator(&state, true),
            headers(None),
            Ok(Json(StartBackup { confirm: true })),
        )
        .await
        .expect("started");
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let listed = backups(State(state.clone()), operator(&state, true))
            .await
            .expect("listed");
        assert_eq!(listed.0.keep, 5);
        assert!(listed.0.items.is_empty());
    }

    #[tokio::test]
    async fn bodies_with_more_than_asked_for_are_refused() {
        let root = tempfile::tempdir().unwrap();
        let state = gateway(root.path(), "inactive").await;
        let app = crate::management().with_state(state);
        for (path, body) in [
            (
                "/settings/update/start",
                r#"{"release": "v999.0.0", "confirm": true, "url": "https://evil.example.com/x"}"#,
            ),
            ("/settings/update/start", r#"{"release": "v999.0.0"}"#),
            ("/settings/update/start", "not json"),
            (
                "/settings/backups",
                r#"{"confirm": true, "path": "/tmp/x"}"#,
            ),
        ] {
            use tower::ServiceExt as _;
            let request = axum::http::Request::builder()
                .method("POST")
                .uri(path)
                .header(header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from(body))
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path} {body}");
        }

        // A body as large as anyone may send before signing in, and no more.
        let padded = format!("{{\"confirm\": true{}}}", " ".repeat(9 * 1024));
        for path in ["/settings/backups", "/settings/update/start"] {
            use tower::ServiceExt as _;
            let request = axum::http::Request::builder()
                .method("POST")
                .uri(path)
                .header(header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from(padded.clone()))
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}");
            let said = axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap();
            assert!(
                String::from_utf8_lossy(&said).contains("length limit"),
                "{path}: {}",
                String::from_utf8_lossy(&said)
            );
        }
    }

    #[tokio::test]
    async fn the_components_are_checked_only_where_a_run_may_start() {
        let root = tempfile::tempdir().unwrap();
        let script = Arc::new(server("inactive"));
        let state = gateway_with(root.path(), Arc::clone(&script)).await;
        let ran_lanting = || {
            script
                .calls
                .lock()
                .unwrap()
                .iter()
                .any(|(program, _)| program.ends_with("/lanting"))
        };
        state.upgrade.settings.reload(
            &crate::config::GatewayConfig::from_toml("update_from_dashboard = false").unwrap(),
        );
        let Json(answer) = check(State(state.clone()), operator(&state, true), headers(None))
            .await
            .expect("checked");
        assert_eq!(
            answer["check"]["cached"], true,
            "the release found a moment ago"
        );
        assert_eq!(answer["check"]["components"], json!([]));
        assert_eq!(answer["check"]["components_pending"], false);
        assert!(
            answer["check"]["components_error"]
                .as_str()
                .unwrap()
                .contains("update_from_dashboard = false")
        );
        tokio::task::yield_now().await;
        assert!(!ran_lanting(), "nothing run as root while switched off");

        state.upgrade.settings.reload(
            &crate::config::GatewayConfig::from_toml("update_from_dashboard = true").unwrap(),
        );
        let Json(answer) = check(State(state.clone()), operator(&state, true), headers(None))
            .await
            .expect("checked");
        assert_eq!(answer["check"]["components_pending"], true, "{answer}");
        for _ in 0..200 {
            if !state.upgrade.components().pending {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(ran_lanting());
        let Json(answer) = get(State(state.clone()), operator(&state, true))
            .await
            .expect("read");
        assert_eq!(answer["check"]["components_pending"], false);
        assert!(answer["check"]["components_at"].is_string());
    }
}
