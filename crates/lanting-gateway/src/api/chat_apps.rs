//! `/settings/chat-apps` (issue #519): the chat apps the operator connects
//! on the dashboard. The gateway keeps them in its database, beside the
//! accounts of config.toml's `[[channels.<channel>.accounts]]`, and applies
//! a change at once, through the channel router, without a restart.
//!
//! An account config.toml has is config.toml's: it is listed here, and only
//! its policies change here, written to config.toml as the agent's page
//! writes them (issue #273). A chat app's adapter token is made by the
//! gateway and kept as the credential `channel:<kind>` / `<account_id>`, as
//! for config.toml's accounts; its platform secrets (a Lark app's secret, a
//! bot's token) are kept as `channel-app:<kind>` / `<account_id>.<field>`,
//! which never lets an adapter in, is not listed with the credentials, and
//! is never given back: it is only replaced.

use std::collections::BTreeMap;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use lanting_core::AgentId;
use lanting_db::DbError;
use lanting_db::repo::channel_accounts::{
    self as repo, AccountFields, ChannelAccount as Kept, Leftovers,
};
use lanting_db::repo::credentials::{self as creds, CredentialScope, NewCredential};
use lanting_proto::channel::{ChannelSettings, ChannelState, ChannelStatus};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::str::FromStr as _;

use crate::AppState;
use crate::api::ApiError;
use crate::audit;
use crate::auth::AuthedUser;
use crate::channel_router::{self, AccountKey, ChannelTables};
use crate::channel_units::{KindView, Look, UnitView};
use crate::config::{ChannelAccount, DmPolicy, GroupPolicy};

const WHAT: &str = "chat apps";

/// What a chat app's platform secrets are kept under, before its kind.
const APP_SECRETS: &str = "channel-app:";

/// Whether credentials of `provider` are a chat app's platform secrets.
#[must_use]
pub fn is_app_secret(provider: &str) -> bool {
    provider.starts_with(APP_SECRETS)
}

/// Longest account id: it names the adapter's service too.
const MAX_ID_CHARS: usize = 64;
/// Entries of `allow_from`, `allow_groups` or `admins`, and characters of
/// each.
const MAX_LISTED: usize = 1000;
const MAX_LISTED_CHARS: usize = 200;
/// Characters of a setting's value.
const MAX_SETTING_CHARS: usize = 256;
/// Bytes of a platform secret.
const MAX_SECRET_BYTES: usize = 4096;

/// A kind of chat app: what its adapter needs of the platform.
#[derive(Debug, Serialize)]
pub struct Kind {
    pub kind: &'static str,
    /// Fields that are not secret, kept in the chat app's settings.
    pub settings: &'static [Setting],
    /// Fields that are secret, set one by one and never shown.
    pub secrets: &'static [&'static str],
}

#[derive(Debug, Serialize)]
pub struct Setting {
    pub name: &'static str,
    /// A new chat app needs it, and one that has it keeps it; one made
    /// before it was needed runs without it until it is set.
    pub required: bool,
    /// The values it takes; empty, any text. None is taken for the one
    /// left out: the operator chooses.
    pub choices: &'static [&'static str],
}

/// The kinds a chat app can be. Lark and Feishu take events over the long
/// connection, which needs no public address. Which of the two a Lark app
/// is of, `domain`, is chosen by the operator: one of the wrong one is
/// refused by the platform as an unknown app.
pub const KINDS: &[Kind] = &[
    Kind {
        kind: "telegram",
        settings: &[],
        secrets: &["bot_token"],
    },
    Kind {
        kind: "lark",
        settings: &[
            Setting {
                name: "app_id",
                required: true,
                choices: &[],
            },
            Setting {
                name: "domain",
                required: true,
                choices: &["lark", "feishu"],
            },
        ],
        secrets: &["app_secret"],
    },
    Kind {
        kind: "discord",
        settings: &[],
        secrets: &["bot_token"],
    },
];

/// Why a chat app, or a change to one, is refused, for a client to say in
/// its own words.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Reason {
    /// 400: a chat app is one of `kinds`.
    UnknownKind { kinds: Vec<&'static str> },
    /// 400: an id is 1 to `max` lowercase letters, digits, `-` and `_`,
    /// starting with a letter or a digit.
    BadId { max: usize },
    /// 400: the adapter's unit name for the id, each `-` written as
    /// `\x2d`, is longer than the `max` bytes systemd takes.
    IdTooLong { max: usize },
    /// 400: `field` lists more than `max` ids.
    TooMany { field: &'static str, max: usize },
    /// 400: an id in `field` is empty, longer than `max` characters or
    /// holds a control character.
    BadListed { field: &'static str, max: usize },
    /// 400: `bot_username` is more than `max` letters, digits and `_`.
    BadBotUsername { max: usize },
    /// 400: `settings` is not an object.
    SettingsNotObject,
    /// 400: a secret given among the settings, named, never echoed.
    SecretInSettings { field: String },
    /// 400: the kind has no setting `field`.
    UnknownSetting { field: String },
    /// 400: the setting `field` is not text.
    SettingNotText { field: String },
    /// 400: the setting `field` is empty, longer than `max` characters or
    /// holds a control character.
    BadSetting { field: String, max: usize },
    /// 400: the setting `field` is one of `choices`.
    NotAChoice {
        field: String,
        choices: &'static [&'static str],
    },
    /// 400: the kind needs the setting `field`.
    SettingMissing { field: &'static str },
    /// 400: `agent_id` is not an agent's id.
    BadAgent,
    /// 400: no agent has the id `agent_id`.
    NoAgent,
    /// 400: the gateway has no key to keep secrets with: `LANTING_AGE_KEY`.
    NoKey,
    /// 400: the kind's secrets are `secrets`.
    UnknownSecret { secrets: &'static [&'static str] },
    /// 400: the secret `field` is empty, longer than `max` bytes or holds a
    /// control character.
    BadSecret { field: &'static str, max: usize },
    /// 409: config.toml has the account: it is config.toml's.
    InConfig,
    /// 409: of config.toml's account, only `dm_policy` and `group_policy`
    /// change here.
    ConfigPoliciesOnly,
    /// 409: an account of config.toml lets its adapter in with the
    /// credential `credential`, the chat app's adapter token.
    ConfigUsesToken { credential: String },
    /// 409: there is a chat app of that kind and id already.
    Exists,
    /// 409: the chat app has a policy this version does not know: it can
    /// only be removed.
    UnknownPolicy,
    /// 409: the chat app changed since it was read.
    Changed,
    /// 409: the gateway runs the chat app's adapter, and gives the adapter
    /// token to it alone.
    TokenNotShown,
}

/// A chat app, or a change to one, refused: as the API answers it, under
/// `refusal`, beside `error`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Refused {
    /// 400 or 409.
    pub status: u16,
    /// Why, in English, as the API says it.
    pub error: String,
    pub reason: Reason,
}

/// A request refused as one that cannot be (400).
fn bad(reason: Reason, error: String) -> ApiError {
    ApiError::ChatAppRefused(Box::new(Refused {
        status: 400,
        error,
        reason,
    }))
}

/// A request refused as the chat app is now (409).
fn conflict(reason: Reason, error: String) -> ApiError {
    ApiError::ChatAppRefused(Box::new(Refused {
        status: 409,
        error,
        reason,
    }))
}

/// Whether a chat app can be of the kind `channel`.
#[must_use]
pub fn is_kind(channel: &str) -> bool {
    KINDS.iter().any(|k| k.kind == channel)
}

fn kind_of(channel: &str) -> Result<&'static Kind, ApiError> {
    KINDS.iter().find(|k| k.kind == channel).ok_or_else(|| {
        let kinds: Vec<&'static str> = KINDS.iter().map(|k| k.kind).collect();
        let error = format!("a chat app is one of {}", kinds.join(", "));
        bad(Reason::UnknownKind { kinds }, error)
    })
}

/// The provider of a chat app's adapter token.
fn token_provider(channel: &str) -> String {
    format!("channel:{channel}")
}

/// The provider of a chat app's platform secrets.
fn secrets_provider(channel: &str) -> String {
    format!("{APP_SECRETS}{channel}")
}

/// The name a platform secret is kept under.
fn secret_name(account_id: &str, field: &str) -> String {
    format!("{account_id}.{field}")
}

fn check_id(kind: &str, id: &str) -> Result<(), ApiError> {
    let max = crate::channel_units::UNIT_NAME_MAX;
    if crate::channel_units::unit_name(kind, id).len() > max {
        return Err(bad(
            Reason::IdTooLong { max },
            format!(
                "with each `-` written as `\\x2d`, the adapter's unit name for this id is longer \
                 than the {max} bytes systemd takes: use fewer `-`"
            ),
        ));
    }
    let fits = !id.is_empty()
        && id.chars().count() <= MAX_ID_CHARS
        && id.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_'));
    if fits {
        return Ok(());
    }
    Err(bad(
        Reason::BadId { max: MAX_ID_CHARS },
        format!(
            "an account id is 1 to {MAX_ID_CHARS} lowercase letters, digits, `-` and `_`, \
             starting with a letter or a digit"
        ),
    ))
}

fn check_list(field: &'static str, list: Vec<String>) -> Result<Vec<String>, ApiError> {
    if list.len() > MAX_LISTED {
        return Err(bad(
            Reason::TooMany {
                field,
                max: MAX_LISTED,
            },
            format!("{field} lists at most {MAX_LISTED} ids"),
        ));
    }
    let list: Vec<String> = list.into_iter().map(|s| s.trim().to_string()).collect();
    if list.iter().any(|s| {
        s.is_empty() || s.chars().count() > MAX_LISTED_CHARS || s.chars().any(char::is_control)
    }) {
        return Err(bad(
            Reason::BadListed {
                field,
                max: MAX_LISTED_CHARS,
            },
            format!(
                "each id in {field} is 1 to {MAX_LISTED_CHARS} characters, without control \
                 characters"
            ),
        ));
    }
    Ok(list)
}

/// Characters of a bot's username.
const MAX_BOT_USERNAME_CHARS: usize = 64;

fn check_bot_username(name: Option<String>) -> Result<Option<String>, ApiError> {
    let Some(name) = name.map(|n| n.trim().trim_start_matches('@').to_string()) else {
        return Ok(None);
    };
    if name.is_empty() {
        return Ok(None);
    }
    if name.chars().count() > MAX_BOT_USERNAME_CHARS
        || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return Err(bad(
            Reason::BadBotUsername {
                max: MAX_BOT_USERNAME_CHARS,
            },
            format!("bot_username is up to {MAX_BOT_USERNAME_CHARS} letters, digits and `_`"),
        ));
    }
    Ok(Some(name))
}

/// `settings` of a `kind` chat app, checked: only its fields that are not
/// secret. A secret given here is refused by name, never echoed. A setting
/// the kind requires is refused missing, unless `was`, the settings of the
/// chat app changed, lacks it too: one made before it was required keeps
/// running as it did until it is set.
fn check_settings(kind: &Kind, settings: Value, was: Option<&Value>) -> Result<Value, ApiError> {
    let Value::Object(given) = settings else {
        return Err(bad(
            Reason::SettingsNotObject,
            "settings is an object of the platform's fields".into(),
        ));
    };
    let mut kept = serde_json::Map::new();
    for (name, value) in given {
        if kind.secrets.contains(&name.as_str()) {
            let error = format!(
                "{name} is a secret: set it with PUT /settings/chat-apps/{}/<account>/secrets/{name}",
                kind.kind
            );
            return Err(bad(Reason::SecretInSettings { field: name }, error));
        }
        let Some(setting) = kind.settings.iter().find(|s| s.name == name) else {
            let error = format!("a {} chat app has no setting {name:?}", kind.kind);
            return Err(bad(Reason::UnknownSetting { field: name }, error));
        };
        let Value::String(text) = value else {
            let error = format!("{name} is text");
            return Err(bad(Reason::SettingNotText { field: name }, error));
        };
        let text = text.trim().to_string();
        if text.is_empty()
            || text.chars().count() > MAX_SETTING_CHARS
            || text.chars().any(char::is_control)
        {
            let error = format!(
                "{name} is 1 to {MAX_SETTING_CHARS} characters, without control characters"
            );
            return Err(bad(
                Reason::BadSetting {
                    field: name,
                    max: MAX_SETTING_CHARS,
                },
                error,
            ));
        }
        if !setting.choices.is_empty() && !setting.choices.contains(&text.as_str()) {
            let error = format!("{name} is one of {}", setting.choices.join(", "));
            return Err(bad(
                Reason::NotAChoice {
                    field: name,
                    choices: setting.choices,
                },
                error,
            ));
        }
        kept.insert(name, Value::String(text));
    }
    let had = |name: &str| was.is_none_or(|was| was.get(name).is_some());
    if let Some(missing) = kind
        .settings
        .iter()
        .find(|s| s.required && !kept.contains_key(s.name) && had(s.name))
    {
        return Err(bad(
            Reason::SettingMissing {
                field: missing.name,
            },
            format!("a {} chat app needs {}", kind.kind, missing.name),
        ));
    }
    Ok(Value::Object(kept))
}

/// The agent `id` names, which must be one.
async fn check_agent(state: &AppState, id: Option<&str>) -> Result<Option<AgentId>, ApiError> {
    let Some(id) = id else {
        return Ok(None);
    };
    let agent =
        AgentId::from_str(id).map_err(|_| bad(Reason::BadAgent, "invalid agent_id".into()))?;
    lanting_db::repo::agents::find_by_id(&state.db, agent)
        .await?
        .ok_or_else(|| bad(Reason::NoAgent, "agent_id names no agent".into()))?;
    Ok(Some(agent))
}

fn keyring(state: &AppState) -> Result<&crate::keyring::KeyRing, ApiError> {
    state.keyring.as_ref().ok_or_else(|| {
        bad(
            Reason::NoKey,
            "credential encryption is not configured: set LANTING_AGE_KEY and restart the gateway"
                .into(),
        )
    })
}

/// `value`, encrypted for a credential.
async fn seal(state: &AppState, value: &[u8]) -> Result<Vec<u8>, ApiError> {
    keyring(state)?.seal(value).await.map_err(|e| {
        tracing::error!(error = %e, "keyring encrypt failed for a chat app's credential");
        ApiError::Internal("credential encryption failed".into())
    })
}

/// Forget the keyring's cache of the credentials `removed` held.
fn forget(state: &AppState, removed: &[Vec<u8>]) {
    if let Some(ring) = &state.keyring {
        for ciphertext in removed {
            ring.forget(ciphertext);
        }
    }
}

/// Whether the credential `provider` / `name` of `scope` `scope_id` is the
/// adapter token of a chat app the gateway keeps: changed only on its
/// page, by the operator. Not while config.toml has the account, or lets
/// one of its accounts in with that token: the chat app's page changes
/// none of it then, and the token is config.toml's to manage.
pub async fn is_chat_app_token(
    state: &AppState,
    scope: CredentialScope,
    scope_id: &str,
    provider: &str,
    name: Option<&str>,
) -> Result<bool, ApiError> {
    let (Some(channel), Some(name)) = (provider.strip_prefix("channel:"), name) else {
        return Ok(false);
    };
    if scope != CredentialScope::User || scope_id != state.bootstrap_user_id.to_string() {
        return Ok(false);
    }
    let config = state.channel_router.config();
    if config.account(channel, name).is_some() || config_uses_token(&config, channel, name) {
        return Ok(false);
    }
    Ok(repo::find(&state.db, channel, name).await?.is_some())
}

/// Keep `value`, encrypted, as the credential `provider` / `name` of the
/// gateway in place of what it held, and note the change on the chat app
/// `channel` / `account_id`, with `token` as a new adapter token: in one
/// transaction. The chat app now.
async fn keep_credential(
    state: &AppState,
    channel: &str,
    account_id: &str,
    token: bool,
    (provider, name): (&str, &str),
    value: &[u8],
) -> Result<Kept, ApiError> {
    let sealed = seal(state, value).await?;
    let owner = state.bootstrap_user_id.to_string();
    let (now, was) = repo::set_credential(
        &state.db,
        channel,
        account_id,
        token,
        &NewCredential {
            scope: CredentialScope::User,
            scope_id: &owner,
            provider,
            name: Some(name),
            api_key_ciphertext: &sealed,
            priority: 0,
            limits: json!({}),
        },
    )
    .await?;
    forget(state, was.as_slice());
    Ok(now)
}

/// A new adapter token.
fn new_token() -> Result<String, ApiError> {
    Ok(lanting_db::repo::webhooks::generate_secret()?)
}

/// Whether one of config.toml's accounts lets its adapter in with the
/// credential the chat app `channel` / `account_id` keeps its token as.
fn config_uses_token(config: &ChannelTables, channel: &str, account_id: &str) -> bool {
    let token_ref = channel_router::dashboard_token_ref(channel, account_id);
    config
        .channels
        .values()
        .flat_map(|entry| &entry.accounts)
        .any(|a| a.adapter_token_ref == token_ref)
}

/// The chat app the gateway keeps as `channel` / `account_id`, to change:
/// refused while config.toml has the account, or lets one of its accounts
/// in with the chat app's token, and when it has a policy this version
/// does not know.
async fn kept(state: &AppState, channel: &str, account_id: &str) -> Result<Kept, ApiError> {
    let config = state.channel_router.config();
    if config.account(channel, account_id).is_some() {
        return Err(conflict(
            Reason::InConfig,
            format!(
                "config.toml has the account {channel}/{account_id}: it is config.toml's, and \
                 only its policies change here"
            ),
        ));
    }
    if config_uses_token(&config, channel, account_id) {
        return Err(conflict(
            Reason::ConfigUsesToken {
                credential: channel_router::dashboard_token_ref(channel, account_id),
            },
            format!(
                "an account of config.toml lets its adapter in with the token of {channel}/\
                 {account_id}; change that in config.toml first"
            ),
        ));
    }
    let row = repo::find(&state.db, channel, account_id)
        .await?
        .ok_or(ApiError::NotFound)?;
    if channel_router::dashboard_account(&row).is_none() {
        return Err(conflict(
            Reason::UnknownPolicy,
            format!(
                "the chat app {channel}/{account_id} has a policy this version does not know: it \
                 can only be removed"
            ),
        ));
    }
    Ok(row)
}

/// Apply the chat apps the gateway keeps as the database has them now.
async fn apply(state: &AppState) -> Result<(), ApiError> {
    state.channel_router.reload_dashboard(&state.db).await?;
    Ok(())
}

/// [`apply`] after a change the database has made already, which stands
/// either way: a failure is logged, and the next change applies it. Its
/// adapter, in managed mode, is sent the settings again when they changed.
async fn apply_made(state: &AppState, channel: &str, account_id: &str) {
    if let Err(e) = apply(state).await {
        tracing::error!(
            channel,
            account = account_id,
            error = ?e,
            "the chat app is changed in the database, but could not be applied yet"
        );
    }
    push_settings(state, channel, account_id).await;
}

/// Characters of an adapter's error kept.
const MAX_ERROR_CHARS: usize = 500;

/// The platform's secrets of the chat app `channel` / `account_id` that are
/// set, by field. One that cannot be opened is left out, and logged.
async fn platform_secrets(
    state: &AppState,
    channel: &str,
    account_id: &str,
) -> Result<BTreeMap<String, String>, ApiError> {
    let mut secrets = BTreeMap::new();
    let (Ok(kind), Some(ring)) = (kind_of(channel), state.keyring.as_ref()) else {
        return Ok(secrets);
    };
    let owner = state.bootstrap_user_id.to_string();
    for field in kind.secrets {
        let Some(row) = creds::find_by_handle(
            &state.db,
            CredentialScope::User,
            &owner,
            &secrets_provider(channel),
            &secret_name(account_id, field),
        )
        .await?
        else {
            continue;
        };
        if !row.enabled {
            continue;
        }
        match ring
            .open(&row.api_key_ciphertext)
            .await
            .map(String::from_utf8)
        {
            Ok(Ok(value)) => {
                secrets.insert((*field).to_string(), value);
            }
            Ok(Err(_)) => tracing::warn!(
                channel,
                account = account_id,
                field,
                "a chat app's secret is not text; it is left out of its settings"
            ),
            Err(e) => tracing::warn!(
                channel,
                account = account_id,
                field,
                error = %e,
                "could not open a chat app's secret; it is left out of its settings"
            ),
        }
    }
    Ok(secrets)
}

/// What the gateway says to the adapter of the chat app `channel` /
/// `account_id` in managed mode (issue #519): its settings, and its secrets
/// unless they are `withheld`, and why. `None` when the gateway keeps no
/// such chat app.
///
/// # Errors
///
/// The database could not be read.
pub(crate) async fn settings_frame(
    state: &AppState,
    channel: &str,
    account_id: &str,
    withheld: Option<String>,
) -> Result<Option<ChannelSettings>, ApiError> {
    let Some(row) = repo::find(&state.db, channel, account_id).await? else {
        return Ok(None);
    };
    let withheld = match withheld {
        None if state.keyring.is_none() => Some(
            "the gateway has no key to open the secrets with (LANTING_AGE_KEY is not set)".into(),
        ),
        withheld => withheld,
    };
    let secrets = match withheld {
        None => platform_secrets(state, channel, account_id).await?,
        Some(_) => BTreeMap::new(),
    };
    let settings = match row.fields.settings {
        Value::Object(settings) => settings,
        _ => serde_json::Map::new(),
    };
    Ok(Some(ChannelSettings {
        account_id: account_id.to_string(),
        revision: u64::try_from(row.revision).unwrap_or(0),
        settings,
        secrets,
        withheld,
    }))
}

/// Send the adapter of `channel` / `account_id`, when one in managed mode
/// holds it, the settings as they are now, when they changed since it was
/// last sent them (issue #519). A change to a secret is sent this way too:
/// the adapter starts its side of the platform again with it, and its
/// session stays.
pub(crate) async fn push_settings(state: &AppState, channel: &str, account_id: &str) {
    let key = AccountKey::new(channel, account_id);
    let Some((tx, withheld)) = state.channel_router.managed_session(&key).await else {
        return;
    };
    match settings_frame(state, channel, account_id, withheld).await {
        Ok(Some(settings)) => {
            let revision = settings.revision;
            if state
                .channel_router
                .send_settings(&key, &tx, settings)
                .await
            {
                tracing::info!(
                    channel,
                    account = account_id,
                    revision,
                    "sent a managed adapter its chat app's settings again"
                );
            }
        }
        Ok(None) => {}
        Err(e) => tracing::error!(
            channel,
            account = account_id,
            error = ?e,
            "could not read a chat app's settings for its adapter"
        ),
    }
}

/// Keep `error` as the chat app's last error, or clear it with `None`, when
/// the gateway keeps `key` as a chat app; logged when it cannot be.
pub(crate) async fn keep_error(state: &AppState, key: &AccountKey, error: Option<&str>) {
    if let Err(e) = repo::set_last_error(&state.db, &key.channel, &key.account_id, error).await {
        tracing::warn!(
            channel = %key.channel,
            account = %key.account_id,
            error = %e,
            "could not keep a chat app's last error"
        );
    }
}

/// The forms `secret` may take in what an adapter says: as it is,
/// percent-encoded (either case of hex digit) and in base64 (standard or
/// URL-safe, padded or not); and, as base64 of it within more bytes (`id:`
/// before it, as Basic authorization has), at each of the three places it
/// may start in a group of three bytes, the characters only it gives.
fn secret_forms(secret: &str) -> Vec<String> {
    use base64::Engine as _;
    use std::fmt::Write as _;
    let (mut upper, mut lower) = (String::new(), String::new());
    for byte in secret.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            upper.push(char::from(byte));
            lower.push(char::from(byte));
        } else {
            let _ = write!(upper, "%{byte:02X}");
            let _ = write!(lower, "%{byte:02x}");
        }
    }
    let engines = [
        &base64::engine::general_purpose::STANDARD,
        &base64::engine::general_purpose::STANDARD_NO_PAD,
        &base64::engine::general_purpose::URL_SAFE,
        &base64::engine::general_purpose::URL_SAFE_NO_PAD,
    ];
    let mut forms = vec![secret.to_string(), upper, lower];
    forms.extend(engines.iter().map(|engine| engine.encode(secret)));
    for before in 0..3usize {
        let mut bytes = vec![0u8; before];
        bytes.extend_from_slice(secret.as_bytes());
        // A character stands for 6 bits: those wholly of the secret's bits.
        let (from, to) = ((8 * before).div_ceil(6), 8 * bytes.len() / 6);
        for engine in [
            &base64::engine::general_purpose::STANDARD_NO_PAD,
            &base64::engine::general_purpose::URL_SAFE_NO_PAD,
        ] {
            let encoded = engine.encode(&bytes);
            if let Some(part) = encoded.get(from..to)
                && part.len() >= SECRET_START_CHARS
            {
                forms.push(part.to_string());
            }
        }
    }
    forms.sort();
    forms.dedup();
    forms
}

/// What looks like a token whatever it is of: a bearer token, Basic
/// credentials, a Telegram bot's token, a Lark tenant access token; and what
/// each is replaced with.
fn token_shapes() -> &'static [(regex::Regex, &'static str)] {
    static SHAPES: std::sync::OnceLock<Vec<(regex::Regex, &'static str)>> =
        std::sync::OnceLock::new();
    SHAPES.get_or_init(|| {
        [
            (r"(?i)\bbearer\s+\S+", "Bearer [secret]"),
            (r"(?i)\bbasic\s+\S+", "Basic [secret]"),
            (r"bot\d+:[\w-]+", "[secret]"),
            (r"\bt-[\w-]{8,}", "[secret]"),
        ]
        .into_iter()
        .filter_map(|(shape, with)| regex::Regex::new(shape).ok().map(|re| (re, with)))
        .collect()
    })
}

/// The characters of a secret's start, at the end of an error, that are
/// taken for the secret cut short.
const SECRET_START_CHARS: usize = 8;

/// `text`, an adapter's error, as the gateway keeps and shows it: on one
/// line; without any of `secrets` (the chat app's, its adapter token, those
/// the session was sent), as they are or encoded, nor what looks like a
/// token, nor a secret's start of at least [`SECRET_START_CHARS`]
/// characters it ends with, as an error cut short does; and at most
/// [`MAX_ERROR_CHARS`] characters.
fn shown_error(text: &str, secrets: &[&str]) -> String {
    let mut shown: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let mut forms: Vec<String> = secrets
        .iter()
        .filter(|s| !s.is_empty())
        .flat_map(|s| secret_forms(s))
        .collect();
    // The longest first, so that no part of one is left of another.
    forms.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    forms.dedup();
    for form in &forms {
        shown = shown.replace(form.as_str(), "[secret]");
    }
    for (shape, with) in token_shapes() {
        shown = shape.replace_all(&shown, *with).into_owned();
    }
    let end = shown
        .trim_end_matches(|c: char| c.is_whitespace() || c == '.' || c == '\u{2026}')
        .len();
    'cut: for form in &forms {
        let starts = form.char_indices().map(|(i, _)| i).skip(SECRET_START_CHARS);
        let mut starts: Vec<usize> = starts.collect();
        starts.reverse();
        for at in starts {
            if shown[..end].ends_with(&form[..at]) {
                shown.replace_range(end - at..end, "[secret]");
                break 'cut;
            }
        }
    }
    let shown = shown.trim();
    match shown.char_indices().nth(MAX_ERROR_CHARS) {
        Some((cut, _)) => format!("{}...", &shown[..cut]),
        None => shown.to_string(),
    }
}

/// The adapter token of the chat app `key` now, when it can be opened.
pub(crate) async fn adapter_token(state: &AppState, key: &AccountKey) -> Option<String> {
    let row = creds::find_by_handle(
        &state.db,
        CredentialScope::User,
        &state.bootstrap_user_id.to_string(),
        &token_provider(&key.channel),
        &key.account_id,
    )
    .await
    .ok()??;
    let opened = state.keyring.as_ref()?.open(&row.api_key_ciphertext).await;
    opened.ok().and_then(|token| String::from_utf8(token).ok())
}

/// The adapter token and platform secrets of `key` now, to keep out of
/// what an adapter says.
async fn said_secrets(state: &AppState, key: &AccountKey) -> Vec<String> {
    let mut secrets: Vec<String> = platform_secrets(state, &key.channel, &key.account_id)
        .await
        .unwrap_or_default()
        .into_values()
        .collect();
    secrets.extend(adapter_token(state, key).await);
    secrets
}

/// `text` cut at [`channel_router::MAX_STATUS_ERROR_BYTES`], where a
/// character ends.
fn status_error(text: &str) -> &str {
    let mut end = text.len().min(channel_router::MAX_STATUS_ERROR_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// What the session `tx` of `key` says of its side of the platform (issue
/// #519): kept while it holds the account and, of a chat app the gateway
/// keeps, as its last error: set by `auth_failed` and `failed`, cleared by
/// `connected`. The router tells what it said before and what is of older
/// settings, before anything is read; the last error is written at most once
/// every [`channel_router::STATUS_WRITE_EVERY`].
pub(crate) async fn note_status(
    state: &AppState,
    key: &AccountKey,
    tx: &tokio::sync::mpsc::Sender<lanting_proto::channel::ChannelFrame>,
    status: ChannelStatus,
) {
    let error = status
        .error
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| status_error(text).to_string());
    let noted = state
        .channel_router
        .note_status(key, tx, status.state, error, status.revision)
        .await;
    let name = status.state.as_str();
    match noted {
        channel_router::StatusNoted::Unchanged => {}
        // At most once a second is it logged at info, as it is written.
        channel_router::StatusNoted::Shown => {
            tracing::debug!(channel = %key.channel, account = %key.account_id, state = name, revision = ?status.revision, "channel adapter's state");
        }
        channel_router::StatusNoted::Write => write_status(state, key).await,
        channel_router::StatusNoted::WriteAfter(wait) => {
            tracing::debug!(channel = %key.channel, account = %key.account_id, state = name, revision = ?status.revision, "channel adapter's state, kept in a moment");
            // Written whether the session lasts that long or not.
            let (state, key) = (state.clone(), key.clone());
            tokio::spawn(async move {
                state.channel_router.wait_to_write(wait).await;
                write_status(&state, &key).await;
            });
        }
    }
}

/// Keep, as the last error of the chat app `key`, what a session of it said
/// last that sets or clears it, when the gateway keeps `key` as a chat app
/// and that is not written yet.
async fn write_status(state: &AppState, key: &AccountKey) {
    use secrecy::ExposeSecret as _;
    let Some(((now, error), said)) = state.channel_router.status_to_write(key).await else {
        return;
    };
    let error = match error {
        Some(text) => {
            let now_kept = said_secrets(state, key).await;
            let secrets: Vec<&str> = said
                .iter()
                .map(|s| s.expose_secret())
                .chain(now_kept.iter().map(String::as_str))
                .collect();
            Some(shown_error(&text, &secrets))
        }
        None => None,
    };
    let name = now.as_str();
    let kept = match now {
        ChannelState::Connected => {
            tracing::info!(channel = %key.channel, account = %key.account_id, "channel adapter connected to its platform");
            None
        }
        _ => {
            tracing::warn!(channel = %key.channel, account = %key.account_id, state = name, error = ?error, "channel adapter cannot reach its platform");
            Some(match &error {
                Some(error) => format!("{name}: {error}"),
                None => name.to_string(),
            })
        }
    };
    if state
        .channel_router
        .tables()
        .from_dashboard
        .contains_key(key)
    {
        keep_error(state, key, kept.as_deref()).await;
    }
}

/// One chat app, as listed. Never a secret: of each, only whether it is set.
#[derive(Debug, Serialize)]
pub struct ChatAppView {
    pub channel: String,
    pub account_id: String,
    /// `config` (config.toml's) or `dashboard` (kept by the gateway).
    pub source: &'static str,
    /// Only its policies change here, written to config.toml; or, with
    /// `unknown_policy`, it can only be removed.
    pub read_only: bool,
    /// Kept by the gateway with a policy this version does not know, as a
    /// later one may have written: it is not run, and can only be removed.
    pub unknown_policy: bool,
    /// Kept by the gateway, but config.toml has the account too, which is
    /// what runs while it does.
    pub shadowed: bool,
    pub agent_id: Option<String>,
    /// As config.toml writes it: `allowlist`, `open` or `off`.
    pub dm_policy: String,
    pub allow_from: Vec<String>,
    pub group_policy: String,
    pub allow_groups: Vec<String>,
    pub admins: Vec<String>,
    pub bot_username: Option<String>,
    /// The platform's fields that are not secret.
    pub settings: Value,
    /// For each of the platform's secrets, `set` or `missing`.
    pub secrets: BTreeMap<&'static str, &'static str>,
    pub paused: bool,
    /// Of a chat app kept by the gateway: grows with every change.
    pub revision: Option<i64>,
    /// An adapter is connected for the account now.
    pub connected: bool,
    /// The adapter connected runs in managed mode: it is sent its settings
    /// by the gateway (issue #519).
    pub managed: bool,
    /// What the adapter connected last said of its side of the platform:
    /// `connecting`, `connected`, `auth_failed`, `failed`.
    pub adapter_state: Option<&'static str>,
    /// Why the adapter connected in managed mode is not sent the secrets:
    /// its connection is neither loopback nor TLS.
    pub secrets_withheld: Option<String>,
    /// What last kept the adapter from its platform, as it said, or that
    /// the secrets were withheld; cleared once it connects to it.
    pub last_error: Option<String>,
    pub last_error_at: Option<DateTime<Utc>>,
    /// Of a chat app kept by the gateway: the systemd unit the gateway runs
    /// its adapter as, how systemd says it is, and why the gateway does not
    /// run it, when it does not (issue #519).
    pub unit: Option<UnitView>,
    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
}

/// The chat apps, and the kinds one can be.
#[derive(Debug, Serialize)]
pub struct ChatAppsView {
    pub kinds: &'static [Kind],
    /// Of each kind, whether the gateway can run its adapters, and what to
    /// do when it cannot (install it, say).
    pub adapters: Vec<KindView>,
    /// The gateway has the key it keeps secrets with (`LANTING_AGE_KEY`):
    /// without it no chat app is made, and none is sent its secrets.
    pub secrets_key: bool,
    /// The agents a chat app can be bound to: every agent of the gateway.
    pub agents: Vec<AgentChoice>,
    pub accounts: Vec<ChatAppView>,
}

/// An agent a chat app can be bound to, and whose it is.
#[derive(Debug, Serialize)]
pub struct AgentChoice {
    pub id: String,
    pub name: String,
    pub owner: Option<String>,
}

/// Every agent of the gateway, by owner and name.
async fn agent_choices(state: &AppState) -> Result<Vec<AgentChoice>, ApiError> {
    let owners: BTreeMap<String, String> = lanting_db::repo::users::list(&state.db)
        .await?
        .into_iter()
        .map(|u| (u.id.to_string(), u.display_name))
        .collect();
    let mut agents: Vec<AgentChoice> = lanting_db::repo::agents::list_all(&state.db)
        .await?
        .into_iter()
        .map(|a| AgentChoice {
            id: a.id.to_string(),
            owner: owners.get(&a.owner_id.to_string()).cloned(),
            name: a.name,
        })
        .collect();
    agents.sort_by(|a, b| (&a.owner, &a.name).cmp(&(&b.owner, &b.name)));
    Ok(agents)
}

async fn config_view(
    state: &AppState,
    config: &ChannelTables,
    channel: &str,
    account: &ChannelAccount,
) -> ChatAppView {
    let session = state
        .channel_router
        .session(&AccountKey::new(channel, &account.id))
        .await;
    ChatAppView {
        channel: channel.to_string(),
        account_id: account.id.clone(),
        source: "config",
        read_only: true,
        unknown_policy: false,
        shadowed: false,
        agent_id: channel_router::agent_for_account(&config.bindings, channel, &account.id)
            .map(str::to_string),
        dm_policy: account.dm_policy.name().into(),
        allow_from: account.allow_from.clone(),
        group_policy: account.group_policy.name().into(),
        allow_groups: account.allow_groups.clone(),
        admins: account.admins.clone(),
        bot_username: account.bot_username.clone(),
        settings: json!({}),
        secrets: BTreeMap::new(),
        paused: false,
        revision: None,
        connected: session.is_some(),
        managed: false,
        adapter_state: session.and_then(|s| s.state).map(ChannelState::as_str),
        secrets_withheld: None,
        last_error: None,
        last_error_at: None,
        unit: None,
        created_at: None,
        updated_at: None,
    }
}

/// Whether the gateway is to run the adapter of the chat app `row`: it is
/// known, not paused, and config.toml does not have the account.
fn wanted(config: &ChannelTables, row: &Kept) -> bool {
    !row.fields.paused
        && config.account(&row.channel, &row.account_id).is_none()
        && channel_router::dashboard_account(row).is_some()
}

async fn dashboard_view(
    state: &AppState,
    config: &ChannelTables,
    row: &Kept,
) -> Result<ChatAppView, ApiError> {
    let key = AccountKey::new(&row.channel, &row.account_id);
    let mut units = state
        .channel_units
        .views(&[(key.clone(), wanted(config, row))])
        .await;
    dashboard_view_with(state, config, row, units.remove(&key)).await
}

async fn dashboard_view_with(
    state: &AppState,
    config: &ChannelTables,
    row: &Kept,
    unit: Option<UnitView>,
) -> Result<ChatAppView, ApiError> {
    let known = channel_router::dashboard_account(row).is_some();
    let shadowed = config.account(&row.channel, &row.account_id).is_some();
    let mut secrets = BTreeMap::new();
    if let Ok(kind) = kind_of(&row.channel) {
        let owner = state.bootstrap_user_id.to_string();
        for field in kind.secrets {
            let set = creds::find_by_handle(
                &state.db,
                CredentialScope::User,
                &owner,
                &secrets_provider(&row.channel),
                &secret_name(&row.account_id, field),
            )
            .await?
            .is_some();
            secrets.insert(*field, if set { "set" } else { "missing" });
        }
    }
    let key = AccountKey::new(&row.channel, &row.account_id);
    let session = if known && !shadowed {
        state.channel_router.session(&key).await
    } else {
        None
    };
    let fields = &row.fields;
    Ok(ChatAppView {
        channel: row.channel.clone(),
        account_id: row.account_id.clone(),
        source: "dashboard",
        read_only: !known,
        unknown_policy: !known,
        shadowed,
        agent_id: fields.agent_id.map(|id| id.to_string()),
        dm_policy: fields.dm_policy.clone(),
        allow_from: fields.allow_from.clone(),
        group_policy: fields.group_policy.clone(),
        allow_groups: fields.allow_groups.clone(),
        admins: fields.admins.clone(),
        bot_username: fields.bot_username.clone(),
        settings: fields.settings.clone(),
        secrets,
        paused: fields.paused,
        revision: Some(row.revision),
        connected: session.is_some(),
        managed: session.as_ref().is_some_and(|s| s.managed),
        adapter_state: session
            .as_ref()
            .and_then(|s| s.state)
            .map(ChannelState::as_str),
        secrets_withheld: session.and_then(|s| s.withheld),
        last_error: row.last_error.clone(),
        last_error_at: row.last_error_at,
        unit,
        created_at: Some(row.created_at),
        updated_at: Some(row.updated_at),
    })
}

/// `GET /settings/chat-apps`: config.toml's accounts and the chat apps the
/// gateway keeps, operator only.
pub async fn list(
    State(state): State<AppState>,
    user: AuthedUser,
) -> Result<Json<ChatAppsView>, ApiError> {
    user.must_operate(WHAT)?;
    let config = state.channel_router.config();
    let mut accounts = Vec::new();
    for (channel, entry) in &config.channels {
        for account in &entry.accounts {
            accounts.push(config_view(&state, &config, channel, account).await);
        }
    }
    let rows = repo::list(&state.db).await?;
    let keys: Vec<(AccountKey, bool)> = rows
        .iter()
        .map(|row| {
            (
                AccountKey::new(&row.channel, &row.account_id),
                wanted(&config, row),
            )
        })
        .collect();
    let kinds: Vec<&str> = KINDS.iter().map(|k| k.kind).collect();
    let Look {
        units: mut unit_views,
        kinds: adapters,
    } = state.channel_units.look(&keys, &kinds).await;
    for (row, (key, _)) in rows.iter().zip(&keys) {
        accounts.push(dashboard_view_with(&state, &config, row, unit_views.remove(key)).await?);
    }
    accounts.sort_by(|a, b| {
        (&a.channel, &a.account_id, a.source).cmp(&(&b.channel, &b.account_id, b.source))
    });
    Ok(Json(ChatAppsView {
        kinds: KINDS,
        adapters,
        secrets_key: state.keyring.is_some(),
        agents: agent_choices(&state).await?,
        accounts,
    }))
}

/// `GET /settings/chat-apps/{channel}/{account}`: config.toml's account,
/// or else the chat app the gateway keeps.
pub async fn get(
    State(state): State<AppState>,
    user: AuthedUser,
    Path((channel, account_id)): Path<(String, String)>,
) -> Result<Json<ChatAppView>, ApiError> {
    user.must_operate(WHAT)?;
    Ok(Json(view(&state, &channel, &account_id).await?))
}

async fn view(state: &AppState, channel: &str, account_id: &str) -> Result<ChatAppView, ApiError> {
    let config = state.channel_router.config();
    if let Some(account) = config.account(channel, account_id) {
        return Ok(config_view(state, &config, channel, account).await);
    }
    let row = repo::find(&state.db, channel, account_id)
        .await?
        .ok_or(ApiError::NotFound)?;
    dashboard_view(state, &config, &row).await
}

/// `POST /settings/chat-apps`: a chat app to keep. Its platform secrets are
/// set after, one by one.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewChatApp {
    pub channel: String,
    pub account_id: String,
    #[serde(default)]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub dm_policy: DmPolicy,
    #[serde(default)]
    pub allow_from: Vec<String>,
    #[serde(default)]
    pub group_policy: GroupPolicy,
    #[serde(default)]
    pub allow_groups: Vec<String>,
    #[serde(default)]
    pub admins: Vec<String>,
    #[serde(default)]
    pub bot_username: Option<String>,
    #[serde(default)]
    pub settings: Option<Value>,
}

/// What `POST /settings/chat-apps` and `POST .../token` answer: the chat
/// app, and its adapter token only when asked for with `show_token=true`,
/// for an adapter run by hand, this once.
#[derive(Debug, Serialize)]
pub struct TokenGiven {
    pub chat_app: ChatAppView,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adapter_token: Option<String>,
}

/// `?show_token=true` on `POST /settings/chat-apps` and `POST .../token`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShowToken {
    #[serde(default)]
    pub show_token: bool,
}

/// Refuses to show the adapter token of `key` where the gateway would run
/// its adapter: the gateway gives it to the instance it starts, and to
/// nothing else (issue #519).
async fn may_show_token(
    state: &AppState,
    key: &AccountKey,
    show: &ShowToken,
) -> Result<(), ApiError> {
    if show.show_token && state.channel_units.may_run(key).await {
        return Err(conflict(
            Reason::TokenNotShown,
            format!(
                "the gateway runs the adapter of {}/{} itself and gives it its adapter token: it \
                 is not shown",
                key.channel, key.account_id
            ),
        ));
    }
    Ok(())
}

/// `POST /settings/chat-apps`: keep a chat app, with an adapter token the
/// gateway makes, and apply it at once: its adapter can connect.
pub async fn create(
    State(state): State<AppState>,
    user: AuthedUser,
    Query(show): Query<ShowToken>,
    Json(req): Json<NewChatApp>,
) -> Result<(StatusCode, Json<TokenGiven>), ApiError> {
    user.must_operate(WHAT)?;
    let kind = kind_of(&req.channel)?;
    check_id(kind.kind, &req.account_id)?;
    may_show_token(&state, &AccountKey::new(kind.kind, &req.account_id), &show).await?;
    let fields = AccountFields {
        agent_id: check_agent(&state, req.agent_id.as_deref()).await?,
        dm_policy: req.dm_policy.name().into(),
        allow_from: check_list("allow_from", req.allow_from)?,
        group_policy: req.group_policy.name().into(),
        allow_groups: check_list("allow_groups", req.allow_groups)?,
        admins: check_list("admins", req.admins)?,
        bot_username: check_bot_username(req.bot_username)?,
        settings: check_settings(kind, req.settings.unwrap_or_else(|| json!({})), None)?,
        paused: false,
    };
    keyring(&state)?;
    let (channel, account_id) = (kind.kind, req.account_id.as_str());
    let _changing = state.channel_router.changing().await;
    let config = state.channel_router.config();
    if config.account(channel, account_id).is_some() {
        return Err(conflict(
            Reason::InConfig,
            format!("config.toml has the account {channel}/{account_id} already"),
        ));
    }
    if config_uses_token(&config, channel, account_id) {
        let credential = channel_router::dashboard_token_ref(channel, account_id);
        let error = format!(
            "an account of config.toml lets its adapter in with the credential {credential}; give \
             the chat app another id"
        );
        return Err(conflict(Reason::ConfigUsesToken { credential }, error));
    }
    let token = new_token()?;
    let sealed = seal(&state, token.as_bytes()).await?;
    let owner = state.bootstrap_user_id.to_string();
    let provider = token_provider(channel);
    // An account of that name left its credentials, or who it let in,
    // behind: they go, so the new one inherits none of it.
    let handles = [(provider.clone(), account_id.to_string())];
    let secrets = secrets_provider(channel);
    let (row, removed) = repo::create(
        &state.db,
        channel,
        account_id,
        &fields,
        Leftovers {
            owner: &owner,
            credentials: &handles,
            secrets: Some(&secrets),
            access: true,
        },
        &NewCredential {
            scope: CredentialScope::User,
            scope_id: &owner,
            provider: &provider,
            name: Some(account_id),
            api_key_ciphertext: &sealed,
            priority: 0,
            limits: json!({}),
        },
    )
    .await
    .map_err(|e| match e {
        DbError::Conflict(_) => conflict(
            Reason::Exists,
            format!("there is a chat app {channel}/{account_id} already"),
        ),
        other => other.into(),
    })?;
    forget(&state, &removed);
    apply_made(&state, channel, account_id).await;
    audit::record(
        &state.db,
        user.id,
        None,
        None,
        "chat_app.created",
        json!({
            "channel": channel,
            "account_id": account_id,
            "agent_id": row.fields.agent_id.map(|id| id.to_string()),
            "dm_policy": row.fields.dm_policy,
            "group_policy": row.fields.group_policy,
        }),
    )
    .await;
    let chat_app = dashboard_view(&state, &config, &row).await?;
    Ok((
        StatusCode::CREATED,
        Json(TokenGiven {
            chat_app,
            adapter_token: show.show_token.then_some(token),
        }),
    ))
}

/// A field that is present, `null` included.
fn present<'de, D>(d: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(d).map(Some)
}

/// `PATCH /settings/chat-apps/{channel}/{account}`: what changes; what is
/// left out stays. `settings`, given, replaces them all.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatAppChange {
    /// The revision the change was made from: refused when it changed
    /// since.
    #[serde(default)]
    pub revision: Option<i64>,
    #[serde(default, deserialize_with = "present")]
    pub agent_id: Option<Option<String>>,
    #[serde(default)]
    pub dm_policy: Option<DmPolicy>,
    #[serde(default)]
    pub allow_from: Option<Vec<String>>,
    #[serde(default)]
    pub group_policy: Option<GroupPolicy>,
    #[serde(default)]
    pub allow_groups: Option<Vec<String>>,
    #[serde(default)]
    pub admins: Option<Vec<String>>,
    #[serde(default, deserialize_with = "present")]
    pub bot_username: Option<Option<String>>,
    #[serde(default)]
    pub settings: Option<Value>,
}

/// `PATCH /settings/chat-apps/{channel}/{account}`: change a chat app the
/// gateway keeps, applied at once; of config.toml's account, only its
/// policies, written to config.toml.
pub async fn update(
    State(state): State<AppState>,
    user: AuthedUser,
    Path((channel, account_id)): Path<(String, String)>,
    Json(req): Json<ChatAppChange>,
) -> Result<Json<ChatAppView>, ApiError> {
    user.must_operate(WHAT)?;
    if state
        .channel_router
        .config()
        .account(&channel, &account_id)
        .is_some()
    {
        return config_policies(&state, &user, &channel, &account_id, req).await;
    }
    let kind = kind_of(&channel)?;
    let _changing = state.channel_router.changing().await;
    let row = kept(&state, &channel, &account_id).await?;
    if req.revision.is_some_and(|r| r != row.revision) {
        return Err(conflict(
            Reason::Changed,
            "the chat app changed since it was read; read it again".into(),
        ));
    }
    let was = row.fields.clone();
    let mut fields = row.fields.clone();
    if let Some(agent_id) = req.agent_id {
        fields.agent_id = check_agent(&state, agent_id.as_deref()).await?;
    }
    if let Some(p) = req.dm_policy {
        fields.dm_policy = p.name().into();
    }
    if let Some(list) = req.allow_from {
        fields.allow_from = check_list("allow_from", list)?;
    }
    if let Some(p) = req.group_policy {
        fields.group_policy = p.name().into();
    }
    if let Some(list) = req.allow_groups {
        fields.allow_groups = check_list("allow_groups", list)?;
    }
    if let Some(list) = req.admins {
        fields.admins = check_list("admins", list)?;
    }
    if let Some(name) = req.bot_username {
        fields.bot_username = check_bot_username(name)?;
    }
    if let Some(settings) = req.settings {
        fields.settings = check_settings(kind, settings, Some(&was.settings))?;
    }
    let changed = changed_fields(&was, &fields);
    if changed.is_empty() {
        return Ok(Json(view(&state, &channel, &account_id).await?));
    }
    repo::update(&state.db, &channel, &account_id, row.revision, &fields).await?;
    apply_made(&state, &channel, &account_id).await;
    groups_turned_on(
        &state,
        &channel,
        &account_id,
        &was.group_policy,
        &fields.group_policy,
    )
    .await;
    audit::record(
        &state.db,
        user.id,
        None,
        None,
        "chat_app.updated",
        json!({
            "channel": channel,
            "account_id": account_id,
            "changed": changed,
        }),
    )
    .await;
    Ok(Json(view(&state, &channel, &account_id).await?))
}

/// The names of the fields `now` changes of `was`.
fn changed_fields(was: &AccountFields, now: &AccountFields) -> Vec<&'static str> {
    let mut changed = Vec::new();
    let mut note = |name: &'static str, differs: bool| {
        if differs {
            changed.push(name);
        }
    };
    note("agent_id", was.agent_id != now.agent_id);
    note("dm_policy", was.dm_policy != now.dm_policy);
    note("allow_from", was.allow_from != now.allow_from);
    note("group_policy", was.group_policy != now.group_policy);
    note("allow_groups", was.allow_groups != now.allow_groups);
    note("admins", was.admins != now.admins);
    note("bot_username", was.bot_username != now.bot_username);
    note("settings", was.settings != now.settings);
    note("paused", was.paused != now.paused);
    changed
}

/// Groups turned away while groups were off may be told of again once they
/// are on.
async fn groups_turned_on(state: &AppState, channel: &str, account_id: &str, was: &str, now: &str) {
    if was == GroupPolicy::Off.name()
        && now != GroupPolicy::Off.name()
        && let Err(e) =
            lanting_db::repo::channel_access::forget_group_notices(&state.db, channel, account_id)
                .await
    {
        tracing::warn!(error = %e, "could not let the owner be told again of groups turned away");
    }
}

/// [`update`] of config.toml's account: its policies only, written to
/// config.toml as the agent's page writes them (issue #273).
async fn config_policies(
    state: &AppState,
    user: &AuthedUser,
    channel: &str,
    account_id: &str,
    req: ChatAppChange,
) -> Result<Json<ChatAppView>, ApiError> {
    let ChatAppChange {
        revision: _,
        agent_id,
        dm_policy,
        allow_from,
        group_policy,
        allow_groups,
        admins,
        bot_username,
        settings,
    } = req;
    if agent_id.is_some()
        || allow_from.is_some()
        || allow_groups.is_some()
        || admins.is_some()
        || bot_username.is_some()
        || settings.is_some()
    {
        return Err(conflict(
            Reason::ConfigPoliciesOnly,
            format!(
                "config.toml has the account {channel}/{account_id}: only its dm_policy and \
                 group_policy change here; change the rest in config.toml"
            ),
        ));
    }
    let change = crate::api::channel::PolicyChange {
        channel: channel.to_string(),
        account_id: account_id.to_string(),
        dm_policy,
        group_policy,
    };
    if let Some((was_dm, was_groups)) = crate::api::channel::set_policy(state, &change).await? {
        audit::record(
            &state.db,
            user.id,
            None,
            None,
            "channel_account.policy.changed",
            json!({
                "channel": channel,
                "account_id": account_id,
                "dm_policy": dm_policy.map(DmPolicy::name),
                "group_policy": group_policy.map(GroupPolicy::name),
                "was": {
                    "dm_policy": was_dm.name(),
                    "group_policy": was_groups.name(),
                },
            }),
        )
        .await;
    }
    Ok(Json(view(state, channel, account_id).await?))
}

/// The policies of the chat app `key` the gateway keeps, as the agent's
/// page sets them (issue #273): what they were, or `None` when this changes
/// nothing.
pub(crate) async fn set_policy(
    state: &AppState,
    key: &AccountKey,
    dm_policy: Option<DmPolicy>,
    group_policy: Option<GroupPolicy>,
) -> Result<Option<(DmPolicy, GroupPolicy)>, ApiError> {
    let _changing = state.channel_router.changing().await;
    let row = kept(state, &key.channel, &key.account_id).await?;
    let app = channel_router::dashboard_account(&row).ok_or_else(|| {
        conflict(
            Reason::UnknownPolicy,
            "the chat app has a policy this gateway does not know".into(),
        )
    })?;
    let was = (app.account.dm_policy, app.account.group_policy);
    if dm_policy.is_none_or(|p| p == was.0) && group_policy.is_none_or(|p| p == was.1) {
        return Ok(None);
    }
    let mut fields = row.fields.clone();
    fields.dm_policy = dm_policy.unwrap_or(was.0).name().into();
    fields.group_policy = group_policy.unwrap_or(was.1).name().into();
    repo::update(
        &state.db,
        &key.channel,
        &key.account_id,
        row.revision,
        &fields,
    )
    .await?;
    apply_made(state, &key.channel, &key.account_id).await;
    Ok(Some(was))
}

/// `POST /settings/chat-apps/{channel}/{account}/pause`: stop running the
/// chat app: its adapter's session is closed and it is refused, and its
/// messages are not routed, until it is resumed.
pub async fn pause(
    State(state): State<AppState>,
    user: AuthedUser,
    Path((channel, account_id)): Path<(String, String)>,
) -> Result<Json<ChatAppView>, ApiError> {
    set_paused(&state, &user, &channel, &account_id, true).await
}

/// `POST /settings/chat-apps/{channel}/{account}/resume`.
pub async fn resume(
    State(state): State<AppState>,
    user: AuthedUser,
    Path((channel, account_id)): Path<(String, String)>,
) -> Result<Json<ChatAppView>, ApiError> {
    set_paused(&state, &user, &channel, &account_id, false).await
}

async fn set_paused(
    state: &AppState,
    user: &AuthedUser,
    channel: &str,
    account_id: &str,
    paused: bool,
) -> Result<Json<ChatAppView>, ApiError> {
    user.must_operate(WHAT)?;
    let _changing = state.channel_router.changing().await;
    let row = kept(state, channel, account_id).await?;
    if row.fields.paused != paused {
        let mut fields = row.fields.clone();
        fields.paused = paused;
        repo::update(&state.db, channel, account_id, row.revision, &fields).await?;
        apply_made(state, channel, account_id).await;
        audit::record(
            &state.db,
            user.id,
            None,
            None,
            if paused {
                "chat_app.paused"
            } else {
                "chat_app.resumed"
            },
            json!({ "channel": channel, "account_id": account_id }),
        )
        .await;
    }
    Ok(Json(view(state, channel, account_id).await?))
}

/// `DELETE /settings/chat-apps/{channel}/{account}`: remove a chat app the
/// gateway keeps, with its adapter token and platform secrets; its
/// adapter's session is closed. One that config.toml has too can be
/// removed: config.toml's account stays, and so does a token it uses.
pub async fn delete(
    State(state): State<AppState>,
    user: AuthedUser,
    Path((channel, account_id)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    user.must_operate(WHAT)?;
    let _changing = state.channel_router.changing().await;
    let config = state.channel_router.config();
    let owner = state.bootstrap_user_id.to_string();
    // A token one of config.toml's accounts uses stays, and so does who
    // config.toml's account let in.
    let handles: Vec<(String, String)> = (!config_uses_token(&config, &channel, &account_id))
        .then(|| (token_provider(&channel), account_id.clone()))
        .into_iter()
        .collect();
    let secrets = secrets_provider(&channel);
    let removed = repo::delete(
        &state.db,
        &channel,
        &account_id,
        Leftovers {
            owner: &owner,
            credentials: &handles,
            secrets: Some(&secrets),
            access: config.account(&channel, &account_id).is_none(),
        },
    )
    .await?;
    forget(&state, &removed);
    apply_made(&state, &channel, &account_id).await;
    audit::record(
        &state.db,
        user.id,
        None,
        None,
        "chat_app.deleted",
        json!({ "channel": channel, "account_id": account_id }),
    )
    .await;
    Ok(StatusCode::NO_CONTENT)
}

/// `PUT /settings/chat-apps/{channel}/{account}/secrets/{field}`: one of
/// the platform's secrets, replaced, never given back.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretValue {
    pub value: String,
}

impl std::fmt::Debug for SecretValue {
    // The value stays out of logs.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretValue").finish_non_exhaustive()
    }
}

/// What setting a secret answers: that it is set, and the chat app's
/// revision; never the value.
#[derive(Debug, Serialize)]
pub struct SecretSet {
    pub field: &'static str,
    pub state: &'static str,
    pub revision: i64,
}

/// `PUT /settings/chat-apps/{channel}/{account}/secrets/{field}`.
pub async fn set_secret(
    State(state): State<AppState>,
    user: AuthedUser,
    Path((channel, account_id, field)): Path<(String, String, String)>,
    Json(req): Json<SecretValue>,
) -> Result<Json<SecretSet>, ApiError> {
    user.must_operate(WHAT)?;
    let kind = kind_of(&channel)?;
    let Some(field) = kind.secrets.iter().copied().find(|f| *f == field) else {
        return Err(bad(
            Reason::UnknownSecret {
                secrets: kind.secrets,
            },
            format!(
                "a {} chat app's secrets are {}",
                kind.kind,
                kind.secrets.join(", ")
            ),
        ));
    };
    let value = req.value.trim();
    if value.is_empty() || value.len() > MAX_SECRET_BYTES || value.chars().any(char::is_control) {
        return Err(bad(
            Reason::BadSecret {
                field,
                max: MAX_SECRET_BYTES,
            },
            format!("{field} is 1 to {MAX_SECRET_BYTES} bytes, without control characters"),
        ));
    }
    let _changing = state.channel_router.changing().await;
    kept(&state, &channel, &account_id).await?;
    let now = keep_credential(
        &state,
        &channel,
        &account_id,
        false,
        (
            &secrets_provider(&channel),
            &secret_name(&account_id, field),
        ),
        value.as_bytes(),
    )
    .await?;
    apply_made(&state, &channel, &account_id).await;
    audit::record(
        &state.db,
        user.id,
        None,
        None,
        "chat_app.secret.set",
        json!({
            "channel": channel,
            "account_id": account_id,
            "field": field,
            "revision": now.revision,
        }),
    )
    .await;
    Ok(Json(SecretSet {
        field,
        state: "set",
        revision: now.revision,
    }))
}

/// A new adapter token for the chat app `channel` / `account_id`, kept in
/// place of the old one and applied, which closes the session it let in:
/// the token and the chat app now.
async fn token_anew(
    state: &AppState,
    channel: &str,
    account_id: &str,
) -> Result<(String, Kept), ApiError> {
    keyring(state)?;
    let _changing = state.channel_router.changing().await;
    kept(state, channel, account_id).await?;
    let token = new_token()?;
    let now = keep_credential(
        state,
        channel,
        account_id,
        true,
        (&token_provider(channel), account_id),
        token.as_bytes(),
    )
    .await?;
    apply_made(state, channel, account_id).await;
    Ok((token, now))
}

/// `POST /settings/chat-apps/{channel}/{account}/token`: a new adapter
/// token, in place of the old one, whose session is closed at once.
pub async fn regenerate_token(
    State(state): State<AppState>,
    user: AuthedUser,
    Path((channel, account_id)): Path<(String, String)>,
    Query(show): Query<ShowToken>,
) -> Result<Json<TokenGiven>, ApiError> {
    user.must_operate(WHAT)?;
    may_show_token(&state, &AccountKey::new(&channel, &account_id), &show).await?;
    let (token, now) = token_anew(&state, &channel, &account_id).await?;
    audit::record(
        &state.db,
        user.id,
        None,
        None,
        "chat_app.token.regenerated",
        json!({
            "channel": channel,
            "account_id": account_id,
            "token_revision": now.token_revision,
        }),
    )
    .await;
    let config = state.channel_router.config();
    Ok(Json(TokenGiven {
        chat_app: dashboard_view(&state, &config, &now).await?,
        adapter_token: show.show_token.then_some(token),
    }))
}

/// A new adapter token for the chat app `key`, made as the gateway takes its
/// adapter on (issue #519): no token shown or used before lets anything in
/// once the gateway runs it. Audited as the gateway's; `None`, logged, when
/// it cannot be made.
pub(crate) async fn renew_token(state: &AppState, key: &AccountKey) -> Option<String> {
    match token_anew(state, &key.channel, &key.account_id).await {
        Ok((token, now)) => {
            audit::record(
                &state.db,
                state.bootstrap_user_id,
                None,
                None,
                "chat_app.token.regenerated",
                json!({
                    "channel": key.channel,
                    "account_id": key.account_id,
                    "token_revision": now.token_revision,
                    "by": "gateway",
                    "why": "the gateway starts the chat app's adapter",
                }),
            )
            .await;
            Some(token)
        }
        Err(e) => {
            tracing::warn!(channel = %key.channel, account = %key.account_id, error = ?e, "could not give a chat app a new adapter token as the gateway takes its adapter on");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;
    use crate::config::ChannelEntry;
    use lanting_db::repo::audit::{self as audit_repo, ListFilter};
    use tokio::sync::mpsc;

    const APP_SECRET: &str = "lark-app-secret-0123456789abcdef";

    struct Fixture {
        state: AppState,
        operator: AuthedUser,
        someone: AuthedUser,
        agent: AgentId,
    }

    async fn fixture() -> Fixture {
        let (mut state, bootstrap) = crate::auth::tests::state_with(false).await;
        state.keyring = Some(crate::keyring::KeyRing::from_passphrase("chat-apps-test"));
        let user = lanting_db::repo::users::find_by_id(&state.db, bootstrap)
            .await
            .expect("user")
            .expect("bootstrap");
        let other = lanting_db::repo::users::create(
            &state.db,
            lanting_db::repo::users::NewUser { display_name: "x" },
        )
        .await
        .expect("other");
        let agent = lanting_db::repo::agents::create(
            &state.db,
            lanting_db::repo::agents::NewAgent {
                owner_id: bootstrap,
                team_id: None,
                name: "bound",
                config: json!({}),
            },
        )
        .await
        .expect("agent")
        .id;
        Fixture {
            state,
            operator: AuthedUser::of(user, true),
            someone: AuthedUser::of(other, false),
            agent,
        }
    }

    fn lark(agent: Option<AgentId>) -> NewChatApp {
        NewChatApp {
            channel: "lark".into(),
            account_id: "sales".into(),
            agent_id: agent.map(|a| a.to_string()),
            dm_policy: DmPolicy::Open,
            allow_from: Vec::new(),
            group_policy: GroupPolicy::Off,
            allow_groups: Vec::new(),
            admins: Vec::new(),
            bot_username: None,
            settings: Some(json!({"app_id": "cli_a1", "domain": "feishu"})),
        }
    }

    /// `?show_token=true`: tests run no adapter, so it is shown.
    fn token_shown() -> Query<ShowToken> {
        Query(ShowToken { show_token: true })
    }

    fn path(channel: &str, account: &str) -> Path<(String, String)> {
        Path((channel.to_string(), account.to_string()))
    }

    fn row_fields(agent_id: Option<AgentId>, dm_policy: &str) -> AccountFields {
        AccountFields {
            agent_id,
            dm_policy: dm_policy.into(),
            allow_from: Vec::new(),
            group_policy: "open".into(),
            allow_groups: Vec::new(),
            admins: Vec::new(),
            bot_username: None,
            settings: json!({}),
            paused: false,
        }
    }

    /// A chat app kept in the database without this API, as another
    /// version of the gateway may have.
    async fn keep_row(state: &AppState, channel: &str, account_id: &str, fields: &AccountFields) {
        let owner = state.bootstrap_user_id.to_string();
        let provider = token_provider(channel);
        repo::create(
            &state.db,
            channel,
            account_id,
            fields,
            Leftovers {
                owner: &owner,
                credentials: &[],
                secrets: None,
                access: false,
            },
            &NewCredential {
                scope: CredentialScope::User,
                scope_id: &owner,
                provider: &provider,
                name: Some(account_id),
                api_key_ciphertext: b"sealed",
                priority: 0,
                limits: json!({}),
            },
        )
        .await
        .expect("kept");
    }

    /// `sender` let in on `channel` / `account_id`, as an invite does.
    async fn let_in(state: &AppState, channel: &str, account_id: &str, sender: &str) {
        sqlx::query(
            "INSERT INTO channel_allowlist (channel, account_id, sender_id) VALUES (?1, ?2, ?3)",
        )
        .bind(channel)
        .bind(account_id)
        .bind(sender)
        .execute(&state.db)
        .await
        .expect("let in");
    }

    async fn allowed(state: &AppState, channel: &str, account_id: &str, sender: &str) -> bool {
        lanting_db::repo::channel_access::is_allowed(&state.db, channel, account_id, sender)
            .await
            .expect("allowed")
    }

    async fn credentials_kept(state: &AppState) -> Vec<(String, Option<String>)> {
        creds::list_for_scope(
            &state.db,
            CredentialScope::User,
            &state.bootstrap_user_id.to_string(),
        )
        .await
        .expect("credentials")
        .into_iter()
        .map(|c| (c.provider, c.name))
        .collect()
    }

    async fn audit_details(state: &AppState) -> Vec<String> {
        audit_repo::list(
            &state.db,
            ListFilter {
                limit: 100,
                ..Default::default()
            },
        )
        .await
        .expect("audit")
        .iter()
        .map(|r| format!("{} {}", r.action, r.details))
        .collect()
    }

    #[tokio::test]
    async fn a_chat_app_runs_at_once_and_no_secret_is_ever_given_back() {
        let f = fixture().await;
        let mut said = Vec::new();
        let key = AccountKey::new("lark", "sales");

        let (status, Json(made)) = create(
            State(f.state.clone()),
            f.operator.clone(),
            token_shown(),
            Json(lark(Some(f.agent))),
        )
        .await
        .expect("create");
        assert_eq!(status, StatusCode::CREATED);
        let token = made.adapter_token.clone().expect("shown");
        assert_eq!(token.len(), 64);
        said.push(serde_json::to_string(&made.chat_app).unwrap());
        // It runs at once: the account and its binding, let in by the token
        // kept as the credential the existing adapter auth reads.
        let tables = f.state.channel_router.tables();
        let account = tables.account("lark", "sales").expect("configured");
        assert_eq!(account.adapter_token_ref, "secret:channel:lark:sales");
        assert_eq!(account.dm_policy, DmPolicy::Open);
        assert_eq!(
            channel_router::agent_for_account(&tables.bindings, "lark", "sales"),
            Some(f.agent.to_string().as_str())
        );
        let kept = creds::find_by_handle(
            &f.state.db,
            CredentialScope::User,
            &f.state.bootstrap_user_id.to_string(),
            "channel:lark",
            "sales",
        )
        .await
        .expect("lookup")
        .expect("token kept");
        let opened = f
            .state
            .keyring
            .as_ref()
            .unwrap()
            .open(&kept.api_key_ciphertext)
            .await
            .expect("open");
        assert_eq!(opened, token.as_bytes());

        // A platform secret is set, and only its state comes back.
        let Json(set) = set_secret(
            State(f.state.clone()),
            f.operator.clone(),
            Path(("lark".into(), "sales".into(), "app_secret".into())),
            Json(SecretValue {
                value: APP_SECRET.into(),
            }),
        )
        .await
        .expect("secret");
        assert_eq!((set.field, set.state), ("app_secret", "set"));
        said.push(serde_json::to_string(&set).unwrap());
        // Not an adapter token, nor a credential listed or changed.
        let Json(listed) =
            crate::api::credentials::list(State(f.state.clone()), f.operator.clone())
                .await
                .expect("credentials");
        assert!(listed.iter().all(|c| !is_app_secret(&c.provider)));
        said.push(format!("{listed:?}"));

        // A session let in now ends when the token is given anew.
        let (tx, _rx) = mpsc::channel(8);
        assert!(f.state.channel_router.register(key.clone(), tx).await);
        assert!(f.state.channel_router.is_live(&key).await);
        let Json(again) = regenerate_token(
            State(f.state.clone()),
            f.operator.clone(),
            path("lark", "sales"),
            token_shown(),
        )
        .await
        .expect("regenerate");
        assert_ne!(again.adapter_token.as_deref(), Some(token.as_str()));
        assert!(
            !f.state.channel_router.is_live(&key).await,
            "the old token's session is closed"
        );
        assert_eq!(
            f.state
                .channel_router
                .tables()
                .token(&key)
                .map(|t| t.revision),
            Some(2)
        );
        said.push(serde_json::to_string(&again.chat_app).unwrap());

        let Json(all) = list(State(f.state.clone()), f.operator.clone())
            .await
            .expect("list");
        let shown = &all.accounts[0];
        assert_eq!((shown.source, shown.read_only), ("dashboard", false));
        assert_eq!(shown.secrets.get("app_secret"), Some(&"set"));
        assert_eq!(
            shown.settings,
            json!({"app_id": "cli_a1", "domain": "feishu"})
        );
        said.push(serde_json::to_string(&all).unwrap());
        let Json(one) = get(
            State(f.state.clone()),
            f.operator.clone(),
            path("lark", "sales"),
        )
        .await
        .expect("get");
        said.push(serde_json::to_string(&one).unwrap());

        let Json(changed) = update(
            State(f.state.clone()),
            f.operator.clone(),
            path("lark", "sales"),
            Json(ChatAppChange {
                allow_from: Some(vec!["lark:ou_1".into()]),
                dm_policy: Some(DmPolicy::Allowlist),
                ..Default::default()
            }),
        )
        .await
        .expect("update");
        said.push(serde_json::to_string(&changed).unwrap());
        assert_eq!(
            f.state
                .channel_router
                .tables()
                .account("lark", "sales")
                .unwrap()
                .allow_from,
            ["lark:ou_1"]
        );

        // Paused, it is not run: its session closes and its adapter is refused.
        let (tx, _rx) = mpsc::channel(8);
        assert!(f.state.channel_router.register(key.clone(), tx).await);
        let Json(paused) = pause(
            State(f.state.clone()),
            f.operator.clone(),
            path("lark", "sales"),
        )
        .await
        .expect("pause");
        assert!(paused.paused);
        assert!(!f.state.channel_router.is_live(&key).await);
        assert!(
            f.state
                .channel_router
                .tables()
                .account("lark", "sales")
                .is_none()
        );
        let _ = resume(
            State(f.state.clone()),
            f.operator.clone(),
            path("lark", "sales"),
        )
        .await
        .expect("resume");
        assert!(
            f.state
                .channel_router
                .tables()
                .account("lark", "sales")
                .is_some()
        );

        // Removed, its session closes and its credentials go.
        let (tx, _rx) = mpsc::channel(8);
        assert!(f.state.channel_router.register(key.clone(), tx).await);
        let gone = delete(
            State(f.state.clone()),
            f.operator.clone(),
            path("lark", "sales"),
        )
        .await
        .expect("delete");
        assert_eq!(gone, StatusCode::NO_CONTENT);
        assert!(!f.state.channel_router.is_live(&key).await);
        assert!(
            f.state
                .channel_router
                .tables()
                .account("lark", "sales")
                .is_none()
        );
        let owner = f.state.bootstrap_user_id.to_string();
        let left = creds::list_for_scope(&f.state.db, CredentialScope::User, &owner)
            .await
            .expect("credentials");
        assert!(left.is_empty(), "{left:?}");

        let audited = audit_details(&f.state).await;
        for action in [
            "chat_app.created",
            "chat_app.secret.set",
            "chat_app.token.regenerated",
            "chat_app.updated",
            "chat_app.paused",
            "chat_app.resumed",
            "chat_app.deleted",
        ] {
            assert!(
                audited.iter().any(|a| a.starts_with(action)),
                "{action}: {audited:?}"
            );
        }
        said.extend(audited);
        for text in &said {
            for secret in [
                APP_SECRET,
                token.as_str(),
                again.adapter_token.as_deref().unwrap(),
            ] {
                assert!(!text.contains(secret), "a secret came back: {text}");
            }
        }
    }

    #[tokio::test]
    async fn config_toml_s_account_wins_and_only_its_policies_change() {
        let f = fixture().await;
        let dir = tempfile::tempdir().expect("dir");
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[[channels.telegram.accounts]]\nid = \"bot\"\nadapter_token_ref = \
             \"secret:channel:telegram:kept\"\n",
        )
        .expect("config");
        let mut state = f.state.clone();
        state.config_path = config_path.clone();
        let mut channels = channel_router::Channels::new();
        channels.insert(
            "telegram".into(),
            ChannelEntry {
                accounts: vec![ChannelAccount {
                    id: "bot".into(),
                    adapter_token_ref: "secret:channel:telegram:kept".into(),
                    dm_policy: DmPolicy::Allowlist,
                    allow_from: Vec::new(),
                    admins: Vec::new(),
                    bot_username: None,
                    group_policy: GroupPolicy::Off,
                    allow_groups: Vec::new(),
                }],
            },
        );
        let _ = state.channel_router.swap(ChannelTables {
            channels,
            ..Default::default()
        });

        let mut same = lark(None);
        same.channel = "telegram".into();
        same.account_id = "bot".into();
        same.settings = None;
        assert!(matches!(
            create(
                State(state.clone()),
                f.operator.clone(),
                token_shown(),
                Json(same)
            )
            .await,
            Err(ApiError::ChatAppRefused(r)) if r.status == 409
        ));
        // A chat app kept under the same name, as when config.toml gained
        // the account after: config.toml's runs, the database's is listed
        // as shadowed and is not changed.
        keep_row(
            &state,
            "telegram",
            "bot",
            &row_fields(Some(f.agent), "open"),
        )
        .await;
        state
            .channel_router
            .reload_dashboard(&state.db)
            .await
            .expect("reload");
        let tables = state.channel_router.tables();
        let key = AccountKey::new("telegram", "bot");
        assert_eq!(
            tables.token(&key).map(|t| t.reference),
            Some("secret:channel:telegram:kept")
        );
        assert!(!tables.from_dashboard.contains_key(&key));
        assert!(
            tables.bindings.is_empty(),
            "the shadowed chat app binds nothing"
        );
        assert_eq!(
            tables.account("telegram", "bot").unwrap().dm_policy,
            DmPolicy::Allowlist
        );
        let Json(all) = list(State(state.clone()), f.operator.clone())
            .await
            .expect("list");
        let sources: Vec<(&str, bool, bool)> = all
            .accounts
            .iter()
            .map(|a| (a.source, a.read_only, a.shadowed))
            .collect();
        assert_eq!(
            sources,
            [("config", true, false), ("dashboard", false, true)]
        );
        for refused in [
            pause(
                State(state.clone()),
                f.operator.clone(),
                path("telegram", "bot"),
            )
            .await,
            update(
                State(state.clone()),
                f.operator.clone(),
                path("telegram", "bot"),
                Json(ChatAppChange {
                    allow_from: Some(vec!["tg:1".into()]),
                    ..Default::default()
                }),
            )
            .await,
        ] {
            assert!(
                matches!(&refused, Err(ApiError::ChatAppRefused(r)) if r.status == 409),
                "{refused:?}"
            );
        }
        assert!(matches!(
            regenerate_token(
                State(state.clone()),
                f.operator.clone(),
                path("telegram", "bot"),
                token_shown()
            )
            .await,
            Err(ApiError::ChatAppRefused(r)) if r.status == 409
        ));

        // Its policies are written to config.toml, as the agent's page does.
        let Json(open) = update(
            State(state.clone()),
            f.operator.clone(),
            path("telegram", "bot"),
            Json(ChatAppChange {
                dm_policy: Some(DmPolicy::Open),
                ..Default::default()
            }),
        )
        .await
        .expect("policy");
        assert_eq!((open.source, open.dm_policy.as_str()), ("config", "open"));
        assert!(
            std::fs::read_to_string(&config_path)
                .expect("read")
                .contains("dm_policy = \"open\"")
        );
        assert_eq!(
            state
                .channel_router
                .tables()
                .account("telegram", "bot")
                .unwrap()
                .dm_policy,
            DmPolicy::Open
        );
        // The shadowed one is removed without touching config.toml's, nor
        // who config.toml's account let in.
        let_in(&state, "telegram", "bot", "tg:9").await;
        delete(
            State(state.clone()),
            f.operator.clone(),
            path("telegram", "bot"),
        )
        .await
        .expect("delete");
        assert!(
            state
                .channel_router
                .tables()
                .account("telegram", "bot")
                .is_some()
        );
        assert!(allowed(&state, "telegram", "bot", "tg:9").await);

        // config.toml read again keeps the chat apps of the database.
        let _ = create(
            State(state.clone()),
            f.operator.clone(),
            token_shown(),
            Json(lark(None)),
        )
        .await
        .expect("create");
        let _ = state.channel_router.swap(ChannelTables::default());
        let tables = state.channel_router.tables();
        assert!(tables.account("lark", "sales").is_some());
        assert!(tables.account("telegram", "bot").is_none());
    }

    /// A Lark chat app's platform secret `name`, kept without this API, as
    /// an older or a later version may have left it.
    async fn left_behind(state: &AppState, name: &str) {
        let owner = state.bootstrap_user_id.to_string();
        creds::create(
            &state.db,
            NewCredential {
                scope: CredentialScope::User,
                scope_id: &owner,
                provider: "channel-app:lark",
                name: Some(name),
                api_key_ciphertext: b"the old bot's",
                priority: 0,
                limits: json!({}),
            },
        )
        .await
        .expect("left behind");
    }

    #[tokio::test]
    async fn a_chat_app_made_again_inherits_nothing_of_the_one_removed() {
        let f = fixture().await;
        let _ = create(
            State(f.state.clone()),
            f.operator.clone(),
            token_shown(),
            Json(lark(Some(f.agent))),
        )
        .await
        .expect("create");
        let _ = set_secret(
            State(f.state.clone()),
            f.operator.clone(),
            Path(("lark".into(), "sales".into(), "app_secret".into())),
            Json(SecretValue {
                value: APP_SECRET.into(),
            }),
        )
        .await
        .expect("secret");
        // A secret of a field a later version knows goes too.
        left_behind(&f.state, "sales.verification_token").await;
        let_in(&f.state, "lark", "sales", "lark:ou_1").await;
        delete(
            State(f.state.clone()),
            f.operator.clone(),
            path("lark", "sales"),
        )
        .await
        .expect("delete");
        assert!(!allowed(&f.state, "lark", "sales", "lark:ou_1").await);
        assert!(credentials_kept(&f.state).await.is_empty());

        // What was left behind some other way (another version, a crash)
        // goes when it is made again: another bot, for another agent.
        let_in(&f.state, "lark", "sales", "lark:ou_1").await;
        left_behind(&f.state, "sales.app_secret").await;
        left_behind(&f.state, "sales.verification_token").await;
        let (_, Json(again)) = create(
            State(f.state.clone()),
            f.operator.clone(),
            token_shown(),
            Json(lark(None)),
        )
        .await
        .expect("again");
        assert_eq!(again.chat_app.secrets.get("app_secret"), Some(&"missing"));
        assert!(!allowed(&f.state, "lark", "sales", "lark:ou_1").await);
        assert_eq!(
            credentials_kept(&f.state).await,
            [("channel:lark".to_string(), Some("sales".to_string()))]
        );
    }

    #[tokio::test]
    async fn a_chat_app_s_token_is_not_a_credential_to_change() {
        use crate::api::credentials::{
            self as api_creds, CreateCredentialRequest, UpdateCredentialRequest,
        };
        let f = fixture().await;
        let _ = create(
            State(f.state.clone()),
            f.operator.clone(),
            token_shown(),
            Json(lark(None)),
        )
        .await
        .expect("create");
        let owner = f.state.bootstrap_user_id.to_string();
        let token = creds::find_by_handle(
            &f.state.db,
            CredentialScope::User,
            &owner,
            "channel:lark",
            "sales",
        )
        .await
        .expect("lookup")
        .expect("token");
        let Json(listed) = api_creds::list(State(f.state.clone()), f.operator.clone())
            .await
            .expect("list");
        assert!(
            listed.iter().all(|c| c.id != token.id.to_string()),
            "{listed:?}"
        );
        let id = || Path(token.id.to_string());
        for r in [
            api_creds::update(
                State(f.state.clone()),
                f.operator.clone(),
                id(),
                Json(UpdateCredentialRequest {
                    priority: None,
                    limits: None,
                    enabled: Some(false),
                }),
            )
            .await
            .map(|_| ()),
            api_creds::delete(State(f.state.clone()), f.operator.clone(), id())
                .await
                .map(|_| ()),
        ] {
            assert!(matches!(r, Err(ApiError::NotFound)), "{r:?}");
        }
        let anew = |name: &str| {
            api_creds::create(
                State(f.state.clone()),
                f.operator.clone(),
                Json(CreateCredentialRequest {
                    provider: "channel:lark".into(),
                    name: Some(name.into()),
                    api_key: "mine".into(),
                    priority: 0,
                    limits: json!({}),
                }),
            )
        };
        match anew("sales").await {
            Err(ApiError::Conflict(why)) => assert!(why.contains("chat app"), "{why}"),
            other => panic!("{:?}", other.map(|_| ())),
        }
        let still = creds::find_by_id(&f.state.db, token.id)
            .await
            .expect("find")
            .expect("kept");
        assert!(still.enabled);
        assert_eq!(still.api_key_ciphertext, token.api_key_ciphertext);
        // One of that provider that is no chat app's is a credential as any.
        let (_, Json(other)) = anew("other").await.expect("ordinary");
        let Json(listed) = api_creds::list(State(f.state.clone()), f.operator.clone())
            .await
            .expect("list");
        assert!(listed.iter().any(|c| c.id == other.id));
    }

    /// Tables with config.toml's telegram account `id`, let in by `token_ref`.
    fn config_with(id: &str, token_ref: &str) -> ChannelTables {
        let mut channels = channel_router::Channels::new();
        channels.insert(
            "telegram".into(),
            ChannelEntry {
                accounts: vec![ChannelAccount {
                    id: id.into(),
                    adapter_token_ref: token_ref.into(),
                    dm_policy: DmPolicy::Allowlist,
                    allow_from: Vec::new(),
                    admins: Vec::new(),
                    bot_username: None,
                    group_policy: GroupPolicy::Off,
                    allow_groups: Vec::new(),
                }],
            },
        );
        ChannelTables {
            channels,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn a_token_config_toml_shares_stays_a_credential() {
        use crate::api::credentials::{self as api_creds, UpdateCredentialRequest};
        let f = fixture().await;
        // A chat app kept, then config.toml given the account, let in by
        // the same credential.
        keep_row(&f.state, "telegram", "bot", &row_fields(None, "open")).await;
        let _ = f
            .state
            .channel_router
            .swap(config_with("bot", "secret:channel:telegram:bot"));
        let owner = f.state.bootstrap_user_id.to_string();
        let shares = || {
            is_chat_app_token(
                &f.state,
                CredentialScope::User,
                &owner,
                "channel:telegram",
                Some("bot"),
            )
        };
        assert!(!shares().await.expect("shadowed"));
        let token = creds::find_by_handle(
            &f.state.db,
            CredentialScope::User,
            &owner,
            "channel:telegram",
            "bot",
        )
        .await
        .expect("lookup")
        .expect("token");
        let Json(listed) = api_creds::list(State(f.state.clone()), f.operator.clone())
            .await
            .expect("list");
        assert!(listed.iter().any(|c| c.id == token.id.to_string()));
        let Json(changed) = api_creds::update(
            State(f.state.clone()),
            f.operator.clone(),
            Path(token.id.to_string()),
            Json(UpdateCredentialRequest {
                priority: None,
                limits: None,
                enabled: Some(false),
            }),
        )
        .await
        .expect("config.toml's to change");
        assert!(!changed.enabled);

        // One of config.toml's accounts of another id let in by it.
        let _ = f
            .state
            .channel_router
            .swap(config_with("other", "secret:channel:telegram:bot"));
        assert!(!shares().await.expect("used"));
        // Neither: the chat app's.
        let _ = f.state.channel_router.swap(ChannelTables::default());
        assert!(shares().await.expect("kept"));
    }

    #[tokio::test]
    async fn a_change_made_stands_when_it_cannot_be_applied_yet() {
        let f = fixture().await;
        let (_, Json(made)) = create(
            State(f.state.clone()),
            f.operator.clone(),
            token_shown(),
            Json(lark(None)),
        )
        .await
        .expect("create");
        // A row this version cannot read keeps the chat apps from being
        // applied.
        sqlx::query(
            "INSERT INTO channel_accounts (channel, account_id, allow_from) \
             VALUES ('telegram', 'unread', 'not a list')",
        )
        .execute(&f.state.db)
        .await
        .expect("unread");
        assert!(
            f.state
                .channel_router
                .reload_dashboard(&f.state.db)
                .await
                .is_err()
        );

        let Json(given) = regenerate_token(
            State(f.state.clone()),
            f.operator.clone(),
            path("lark", "sales"),
            token_shown(),
        )
        .await
        .expect("the new token is shown");
        assert_ne!(given.adapter_token, made.adapter_token);
        assert_eq!(given.chat_app.revision, Some(2));
        let owner = f.state.bootstrap_user_id.to_string();
        let kept_token = creds::find_by_handle(
            &f.state.db,
            CredentialScope::User,
            &owner,
            "channel:lark",
            "sales",
        )
        .await
        .expect("lookup")
        .expect("token");
        let opened = f
            .state
            .keyring
            .as_ref()
            .expect("keyring")
            .open(&kept_token.api_key_ciphertext)
            .await
            .expect("open");
        assert_eq!(opened, given.adapter_token.as_deref().unwrap().as_bytes());
        let row = repo::find(&f.state.db, "lark", "sales")
            .await
            .expect("find")
            .expect("kept");
        assert_eq!(row.token_revision, 2);

        let Json(set) = set_secret(
            State(f.state.clone()),
            f.operator.clone(),
            Path(("lark".into(), "sales".into(), "app_secret".into())),
            Json(SecretValue {
                value: APP_SECRET.into(),
            }),
        )
        .await
        .expect("secret");
        assert_eq!(set.revision, 3);
        let Json(paused) = pause(
            State(f.state.clone()),
            f.operator.clone(),
            path("lark", "sales"),
        )
        .await
        .expect("pause");
        assert!(paused.paused);
        let Json(changed) = update(
            State(f.state.clone()),
            f.operator.clone(),
            path("lark", "sales"),
            Json(ChatAppChange {
                admins: Some(vec!["lark:ou_1".into()]),
                ..Default::default()
            }),
        )
        .await
        .expect("update");
        assert_eq!(changed.admins, ["lark:ou_1"]);
        assert_eq!(changed.revision, Some(5));
    }

    #[tokio::test]
    async fn a_chat_app_with_a_policy_unknown_here_is_listed_and_can_be_removed() {
        let f = fixture().await;
        keep_row(
            &f.state,
            "telegram",
            "later",
            &row_fields(None, "allowlist"),
        )
        .await;
        // A policy a later version writes, after a migration that takes it.
        let mut conn = f.state.db.acquire().await.expect("connection");
        for sql in [
            "PRAGMA ignore_check_constraints = ON",
            "UPDATE channel_accounts SET dm_policy = 'pairing' WHERE account_id = 'later'",
            "PRAGMA ignore_check_constraints = OFF",
        ] {
            sqlx::query(sql).execute(&mut *conn).await.expect(sql);
        }
        drop(conn);
        f.state
            .channel_router
            .reload_dashboard(&f.state.db)
            .await
            .expect("reload");
        let _ = create(
            State(f.state.clone()),
            f.operator.clone(),
            token_shown(),
            Json(lark(None)),
        )
        .await
        .expect("create");
        assert!(
            f.state
                .channel_router
                .tables()
                .account("telegram", "later")
                .is_none(),
            "it is not run"
        );
        let Json(all) = list(State(f.state.clone()), f.operator.clone())
            .await
            .expect("the list is not refused");
        let later = all
            .accounts
            .iter()
            .find(|a| a.account_id == "later")
            .expect("listed");
        assert!(later.read_only && later.unknown_policy && !later.connected);
        assert_eq!(later.dm_policy, "pairing");
        assert!(
            all.accounts
                .iter()
                .any(|a| a.account_id == "sales" && !a.unknown_policy && !a.read_only)
        );
        let Json(one) = get(
            State(f.state.clone()),
            f.operator.clone(),
            path("telegram", "later"),
        )
        .await
        .expect("get");
        assert!(one.unknown_policy);
        for refused in [
            pause(
                State(f.state.clone()),
                f.operator.clone(),
                path("telegram", "later"),
            )
            .await
            .map(|_| ()),
            update(
                State(f.state.clone()),
                f.operator.clone(),
                path("telegram", "later"),
                Json(ChatAppChange {
                    dm_policy: Some(DmPolicy::Open),
                    ..Default::default()
                }),
            )
            .await
            .map(|_| ()),
            regenerate_token(
                State(f.state.clone()),
                f.operator.clone(),
                path("telegram", "later"),
                token_shown(),
            )
            .await
            .map(|_| ()),
        ] {
            assert!(
                matches!(&refused, Err(ApiError::ChatAppRefused(r)) if r.status == 409),
                "{refused:?}"
            );
        }
        delete(
            State(f.state.clone()),
            f.operator.clone(),
            path("telegram", "later"),
        )
        .await
        .expect("delete");
        assert!(
            repo::find(&f.state.db, "telegram", "later")
                .await
                .expect("find")
                .is_none()
        );
        assert_eq!(
            credentials_kept(&f.state).await,
            [("channel:lark".to_string(), Some("sales".to_string()))]
        );
    }

    #[tokio::test]
    async fn the_agent_s_page_sets_a_chat_app_s_policies_in_the_database() {
        let f = fixture().await;
        let _ = create(
            State(f.state.clone()),
            f.operator.clone(),
            token_shown(),
            Json(lark(Some(f.agent))),
        )
        .await
        .expect("create");
        let was = crate::api::channel::set_policy(
            &f.state,
            &crate::api::channel::PolicyChange {
                channel: "lark".into(),
                account_id: "sales".into(),
                dm_policy: None,
                group_policy: Some(GroupPolicy::Open),
            },
        )
        .await
        .expect("set");
        assert_eq!(was, Some((DmPolicy::Open, GroupPolicy::Off)));
        let row = repo::find(&f.state.db, "lark", "sales")
            .await
            .expect("find")
            .expect("kept");
        assert_eq!(row.fields.group_policy, "open");
        assert_eq!(
            f.state
                .channel_router
                .tables()
                .account("lark", "sales")
                .unwrap()
                .group_policy,
            GroupPolicy::Open
        );
    }

    #[tokio::test]
    async fn only_the_operator_sees_or_changes_chat_apps() {
        let f = fixture().await;
        let someone = || f.someone.clone();
        let state = || State(f.state.clone());
        let refused: Vec<Result<(), ApiError>> = vec![
            list(state(), someone()).await.map(|_| ()),
            get(state(), someone(), path("lark", "sales"))
                .await
                .map(|_| ()),
            create(state(), someone(), token_shown(), Json(lark(None)))
                .await
                .map(|_| ()),
            update(
                state(),
                someone(),
                path("lark", "sales"),
                Json(ChatAppChange::default()),
            )
            .await
            .map(|_| ()),
            pause(state(), someone(), path("lark", "sales"))
                .await
                .map(|_| ()),
            resume(state(), someone(), path("lark", "sales"))
                .await
                .map(|_| ()),
            delete(state(), someone(), path("lark", "sales"))
                .await
                .map(|_| ()),
            set_secret(
                state(),
                someone(),
                Path(("lark".into(), "sales".into(), "app_secret".into())),
                Json(SecretValue {
                    value: APP_SECRET.into(),
                }),
            )
            .await
            .map(|_| ()),
            regenerate_token(state(), someone(), path("lark", "sales"), token_shown())
                .await
                .map(|_| ()),
        ];
        for r in refused {
            assert!(matches!(r, Err(ApiError::Forbidden(_))), "{r:?}");
        }
        assert!(repo::list(&f.state.db).await.expect("list").is_empty());
    }

    #[tokio::test]
    async fn what_a_chat_app_is_given_is_checked() {
        let f = fixture().await;
        let attempt = |change: fn(&mut NewChatApp)| {
            let mut req = lark(None);
            change(&mut req);
            create(
                State(f.state.clone()),
                f.operator.clone(),
                token_shown(),
                Json(req),
            )
        };
        for (why, r) in [
            (
                "an unknown kind",
                attempt(|r| r.channel = "slack".into()).await,
            ),
            (
                "an id with a dot",
                attempt(|r| r.account_id = "a.b".into()).await,
            ),
            (
                "an id in capitals",
                attempt(|r| r.account_id = "Sales".into()).await,
            ),
            (
                "without app_id",
                attempt(|r| r.settings = Some(json!({}))).await,
            ),
            (
                "a domain it does not take",
                attempt(|r| r.settings = Some(json!({"app_id": "a", "domain": "x"}))).await,
            ),
            (
                "an agent that is not one",
                attempt(|r| r.agent_id = Some(AgentId::new().to_string())).await,
            ),
        ] {
            assert!(
                matches!(&r, Err(ApiError::ChatAppRefused(e)) if e.status == 400),
                "{why}: {r:?}"
            );
        }
        // A secret among the settings is refused by name, never echoed.
        let mut req = lark(None);
        req.settings = Some(json!({"app_id": "a", "app_secret": APP_SECRET}));
        match create(
            State(f.state.clone()),
            f.operator.clone(),
            token_shown(),
            Json(req),
        )
        .await
        {
            Err(ApiError::ChatAppRefused(refused)) => {
                let why = &refused.error;
                assert!(
                    why.contains("app_secret") && !why.contains(APP_SECRET),
                    "{why}"
                );
                assert_eq!(
                    refused.reason,
                    Reason::SecretInSettings {
                        field: "app_secret".into()
                    }
                );
            }
            other => panic!("{other:?}"),
        }
        assert!(repo::list(&f.state.db).await.expect("list").is_empty());
        // A secret field the kind does not have.
        let _ = create(
            State(f.state.clone()),
            f.operator.clone(),
            token_shown(),
            Json(lark(None)),
        )
        .await
        .expect("create");
        assert!(matches!(
            set_secret(
                State(f.state.clone()),
                f.operator.clone(),
                Path(("lark".into(), "sales".into(), "bot_token".into())),
                Json(SecretValue {
                    value: APP_SECRET.into(),
                }),
            )
            .await,
            Err(ApiError::ChatAppRefused(r)) if r.status == 400
        ));
        // A change from a revision read before another is refused.
        assert!(matches!(
            update(
                State(f.state.clone()),
                f.operator.clone(),
                path("lark", "sales"),
                Json(ChatAppChange {
                    revision: Some(0),
                    admins: Some(vec!["lark:ou_1".into()]),
                    ..Default::default()
                }),
            )
            .await,
            Err(ApiError::ChatAppRefused(r)) if r.status == 409
        ));
    }

    #[test]
    fn an_adapter_s_error_is_kept_without_a_secret_in_any_form() {
        use base64::Engine as _;
        let secret = "s3cr3t/with+odd=chars".to_string();
        let other = "0123456789abcdefOTHER".to_string();
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&secret);
        let text = format!(
            "refused {secret}; ?k=s3cr3t%2Fwith%2Bodd%3Dchars ?k=s3cr3t%2fwith%2bodd%3dchars \
             basic {b64}\nAuthorization: Bearer abc.def-ghi done; \
             https://api.telegram.org/bot123456:AAH-x_y/getMe tenant t-g1044abcdEFGH_ij \
             end {}...",
            &other[..12]
        );
        let shown = shown_error(&text, &[secret.as_str(), other.as_str()]);
        for leak in [
            secret.as_str(),
            "s3cr3t%2F",
            "s3cr3t%2f",
            b64.as_str(),
            "abc.def-ghi",
            "AAH-x_y",
            "g1044abcd",
            &other[..8],
        ] {
            assert!(!shown.contains(leak), "{leak}: {shown}");
        }
        assert!(shown.starts_with("refused [secret]; "), "{shown}");
        assert!(shown.contains("Bearer [secret] done"), "{shown}");
        assert!(shown.contains("[secret]/getMe"), "{shown}");
        assert!(shown.ends_with("end [secret]..."), "{shown}");
        assert!(!shown.contains('\n'), "{shown}");
        // A start shorter than that is taken for a word.
        assert_eq!(
            shown_error("ends with 0123456", &[other.as_str()]),
            "ends with 0123456"
        );
        assert_eq!(shown_error("", &[""]), "");
        // Within Basic credentials, and in base64 of more than it, wherever
        // in a group of three bytes it starts.
        let b64 = |text: &str| base64::engine::general_purpose::STANDARD.encode(text);
        let basic = shown_error(
            &format!(
                "401 for Authorization: Basic {}",
                b64(&format!("cli_a1:{secret}"))
            ),
            &[secret.as_str()],
        );
        assert_eq!(basic, "401 for Authorization: Basic [secret]");
        for id in ["ab:", "abc:", "a:"] {
            let encoded = b64(&format!("{id}{secret}"));
            let shown = shown_error(
                &format!("refused credentials={encoded}; retry"),
                &[secret.as_str()],
            );
            let middle = &encoded[encoded.len() / 2 - 6..encoded.len() / 2 + 6];
            assert!(!shown.contains(middle), "{id}: {shown}");
            assert!(
                shown.contains("[secret]") && shown.ends_with("; retry"),
                "{id}: {shown}"
            );
        }
        let long = "x".repeat(MAX_ERROR_CHARS + 10);
        assert_eq!(
            shown_error(&long, &[]).chars().count(),
            MAX_ERROR_CHARS + "...".len()
        );
        // What is read of it at most, where a character ends.
        let wide = "\u{e9}".repeat(channel_router::MAX_STATUS_ERROR_BYTES);
        let read = status_error(&wide);
        assert!(read.len() <= channel_router::MAX_STATUS_ERROR_BYTES);
        assert!(read.len() + 2 > channel_router::MAX_STATUS_ERROR_BYTES);
        assert_eq!(status_error("short"), "short");
    }

    /// The reason `r` was refused for, and its status.
    fn refusal<T>(r: Result<T, ApiError>) -> (u16, Reason) {
        match r {
            Err(ApiError::ChatAppRefused(refused)) => (refused.status, refused.reason),
            Err(other) => panic!("{other:?}"),
            Ok(_) => panic!("not refused"),
        }
    }

    #[tokio::test]
    async fn a_lark_app_is_made_only_with_lark_or_feishu_chosen() {
        let f = fixture().await;
        let mut req = lark(None);
        req.settings = Some(json!({"app_id": "cli_a1"}));
        let r = create(
            State(f.state.clone()),
            f.operator.clone(),
            token_shown(),
            Json(req),
        )
        .await;
        assert_eq!(
            refusal(r),
            (400, Reason::SettingMissing { field: "domain" })
        );
        assert!(repo::list(&f.state.db).await.expect("list").is_empty());
        let domain = KINDS
            .iter()
            .flat_map(|k| k.settings)
            .find(|s| s.name == "domain")
            .expect("domain");
        assert!(domain.required, "no default: the operator chooses");

        // One made before it was required runs on without it, and its other
        // settings still change; once chosen, it stays chosen.
        let mut fields = row_fields(None, "allowlist");
        fields.settings = json!({"app_id": "cli_old"});
        keep_row(&f.state, "lark", "older", &fields).await;
        let change = |settings: Value| {
            update(
                State(f.state.clone()),
                f.operator.clone(),
                path("lark", "older"),
                Json(ChatAppChange {
                    settings: Some(settings),
                    ..Default::default()
                }),
            )
        };
        let Json(kept) = change(json!({"app_id": "cli_new"}))
            .await
            .expect("without a domain still");
        assert_eq!(kept.settings, json!({"app_id": "cli_new"}));
        let Json(chosen) = change(json!({"app_id": "cli_new", "domain": "feishu"}))
            .await
            .expect("chosen");
        assert_eq!(chosen.settings["domain"], "feishu");
        assert_eq!(
            refusal(change(json!({"app_id": "cli_new"})).await),
            (400, Reason::SettingMissing { field: "domain" })
        );
        assert_eq!(
            refusal(change(json!({"app_id": "cli_new", "domain": "larksuite"})).await),
            (
                400,
                Reason::NotAChoice {
                    field: "domain".into(),
                    choices: &["lark", "feishu"],
                }
            )
        );
    }

    #[tokio::test]
    async fn a_refusal_says_why_in_parts_a_client_can_say_in_its_own_words() {
        let f = fixture().await;
        let mut req = lark(None);
        req.account_id = "Sales".into();
        let e = create(
            State(f.state.clone()),
            f.operator.clone(),
            token_shown(),
            Json(req),
        )
        .await
        .expect_err("refused");
        let response = axum::response::IntoResponse::into_response(e);
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let body: Value = serde_json::from_slice(&body).expect("json");
        assert!(
            body["error"]
                .as_str()
                .is_some_and(|e| e.starts_with("bad request: an account id is 1 to 64")),
            "{body}"
        );
        assert_eq!(body["refusal"]["status"], 400);
        assert_eq!(
            body["refusal"]["reason"],
            json!({"kind": "bad_id", "max": 64})
        );

        let _ = create(
            State(f.state.clone()),
            f.operator.clone(),
            token_shown(),
            Json(lark(None)),
        )
        .await
        .expect("create");
        let e = create(
            State(f.state.clone()),
            f.operator.clone(),
            token_shown(),
            Json(lark(None)),
        )
        .await
        .expect_err("there already");
        let response = axum::response::IntoResponse::into_response(e);
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let body: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(
            body["error"],
            "conflict: there is a chat app lark/sales already"
        );
        assert_eq!(body["refusal"]["reason"], json!({"kind": "exists"}));

        // Each check says its own reason.
        let secret = |field: &str, value: &str| {
            set_secret(
                State(f.state.clone()),
                f.operator.clone(),
                Path(("lark".into(), "sales".into(), field.into())),
                Json(SecretValue {
                    value: value.into(),
                }),
            )
        };
        assert_eq!(
            refusal(secret("bot_token", "x").await),
            (
                400,
                Reason::UnknownSecret {
                    secrets: &["app_secret"]
                }
            )
        );
        assert_eq!(
            refusal(secret("app_secret", " ").await),
            (
                400,
                Reason::BadSecret {
                    field: "app_secret",
                    max: MAX_SECRET_BYTES
                }
            )
        );
        let change = |change: ChatAppChange| {
            update(
                State(f.state.clone()),
                f.operator.clone(),
                path("lark", "sales"),
                Json(change),
            )
        };
        assert_eq!(
            refusal(
                change(ChatAppChange {
                    allow_from: Some(vec![String::new()]),
                    ..Default::default()
                })
                .await
            ),
            (
                400,
                Reason::BadListed {
                    field: "allow_from",
                    max: MAX_LISTED_CHARS
                }
            )
        );
        assert_eq!(
            refusal(
                change(ChatAppChange {
                    bot_username: Some(Some("not a name".into())),
                    ..Default::default()
                })
                .await
            ),
            (400, Reason::BadBotUsername { max: 64 })
        );
        assert_eq!(
            refusal(
                change(ChatAppChange {
                    agent_id: Some(Some("not-an-id".into())),
                    ..Default::default()
                })
                .await
            ),
            (400, Reason::BadAgent)
        );
        assert_eq!(
            refusal(
                change(ChatAppChange {
                    agent_id: Some(Some(AgentId::new().to_string())),
                    ..Default::default()
                })
                .await
            ),
            (400, Reason::NoAgent)
        );
        assert_eq!(
            refusal(
                change(ChatAppChange {
                    settings: Some(json!({"app_id": "a", "domain": "lark", "region": "eu"})),
                    ..Default::default()
                })
                .await
            ),
            (
                400,
                Reason::UnknownSetting {
                    field: "region".into()
                }
            )
        );
        assert_eq!(
            refusal(
                change(ChatAppChange {
                    revision: Some(0),
                    admins: Some(vec!["lark:ou_1".into()]),
                    ..Default::default()
                })
                .await
            ),
            (409, Reason::Changed)
        );

        // Without the key secrets are kept with, nothing is made.
        let mut state = f.state.clone();
        state.keyring = None;
        let mut req = lark(None);
        req.account_id = "other".into();
        assert_eq!(
            refusal(create(State(state), f.operator.clone(), token_shown(), Json(req)).await),
            (400, Reason::NoKey)
        );
    }

    #[tokio::test]
    async fn the_list_says_what_the_page_needs_to_add_a_chat_app() {
        let f = fixture().await;
        let Json(all) = list(State(f.state.clone()), f.operator.clone())
            .await
            .expect("list");
        assert!(all.secrets_key);
        let kinds: Vec<&str> = all.adapters.iter().map(|a| a.kind.as_str()).collect();
        assert_eq!(kinds, ["telegram", "lark", "discord"]);
        // Tests run no adapter: each kind says why, as this gateway is not root.
        for adapter in &all.adapters {
            assert!(adapter.known);
            assert_eq!(
                adapter.cannot_run.as_ref().map(|why| why.reason),
                Some(crate::channel_units::Reason::NotRoot)
            );
        }
        let agent = f.agent.to_string();
        let bound = all
            .agents
            .iter()
            .find(|a| a.id == agent)
            .expect("the agent is listed");
        assert_eq!(bound.name, "bound");
        assert!(bound.owner.is_some());

        let mut state = f.state.clone();
        state.keyring = None;
        let Json(all) = list(State(state), f.operator.clone()).await.expect("list");
        assert!(!all.secrets_key);
    }

    fn telegram() -> NewChatApp {
        NewChatApp {
            channel: "telegram".into(),
            account_id: "bot".into(),
            agent_id: None,
            dm_policy: DmPolicy::Allowlist,
            allow_from: Vec::new(),
            group_policy: GroupPolicy::Off,
            allow_groups: Vec::new(),
            admins: Vec::new(),
            bot_username: None,
            settings: None,
        }
    }

    #[tokio::test]
    async fn the_token_is_shown_only_when_asked_for_and_the_gateway_runs_no_adapter() {
        let f = fixture().await;
        let (_, Json(made)) = create(
            State(f.state.clone()),
            f.operator.clone(),
            Query(ShowToken::default()),
            Json(lark(None)),
        )
        .await
        .expect("create");
        assert_eq!(made.adapter_token, None);
        let answer = serde_json::to_value(&made).unwrap();
        assert!(answer.get("adapter_token").is_none(), "{answer}");
        // Of a gateway that cannot run it, what to do instead is said.
        let unit = made.chat_app.unit.expect("unit");
        assert_eq!(unit.unit, "lanting-channel-lark@sales.service");
        assert!(!unit.runs);
        let why = unit.cannot_run.expect("why");
        assert_eq!(why.reason, crate::channel_units::Reason::NotRoot);
        let Json(again) = regenerate_token(
            State(f.state.clone()),
            f.operator.clone(),
            path("lark", "sales"),
            Query(ShowToken::default()),
        )
        .await
        .expect("regenerate");
        assert_eq!(again.adapter_token, None);
        let Json(shown) = regenerate_token(
            State(f.state.clone()),
            f.operator.clone(),
            path("lark", "sales"),
            token_shown(),
        )
        .await
        .expect("regenerate");
        let token = shown.adapter_token.expect("shown");
        assert_eq!(
            adapter_token(&f.state, &AccountKey::new("lark", "sales")).await,
            Some(token)
        );
    }

    #[tokio::test]
    async fn the_gateway_runs_a_chat_app_s_adapter_as_its_unit_and_says_how_it_is() {
        use crate::channel_units::tests::{Systemd, adapter_binary, running, scripted};
        let mut f = fixture().await;
        let dir = tempfile::tempdir().unwrap();
        let systemd = std::sync::Arc::new(std::sync::Mutex::new(Systemd {
            installed: vec!["telegram".into()],
            binary: adapter_binary(dir.path()),
            ..Systemd::default()
        }));
        let script = scripted(std::sync::Arc::clone(&systemd));
        f.state.channel_units = std::sync::Arc::new(running(
            script,
            std::sync::Arc::new(crate::channel_units::ProcFs),
            dir.path(),
        ));
        let unit = "lanting-channel-telegram@bot.service";
        let env = dir.path().join("run/channels/telegram/bot.env");
        let key = AccountKey::new("telegram", "bot");
        let how = || systemd.lock().unwrap().units.get(unit).cloned();

        // The gateway gives the token to the instance, and shows it to no one.
        let refused = create(
            State(f.state.clone()),
            f.operator.clone(),
            token_shown(),
            Json(telegram()),
        )
        .await;
        assert!(
            matches!(&refused, Err(ApiError::ChatAppRefused(r)) if r.status == 409),
            "{:?}",
            refused.map(|_| ())
        );
        assert!(
            repo::find(&f.state.db, "telegram", "bot")
                .await
                .unwrap()
                .is_none()
        );
        let (_, Json(made)) = create(
            State(f.state.clone()),
            f.operator.clone(),
            Query(ShowToken::default()),
            Json(telegram()),
        )
        .await
        .expect("create");
        assert_eq!(made.adapter_token, None);
        crate::channel_units::reconcile(&f.state).await;
        let token = adapter_token(&f.state, &key).await.expect("token");
        let given = std::fs::read_to_string(&env).expect("written");
        assert!(
            given.contains(&format!("LANTING_ADAPTER_TOKEN=\"{token}\"\n")),
            "{given}"
        );
        assert!(given.contains("LANTING_ACCOUNT_ID=\"bot\"\n"), "{given}");
        assert_eq!(how(), Some(("active".into(), 1)));
        let shown = view(&f.state, "telegram", "bot")
            .await
            .unwrap()
            .unit
            .expect("unit");
        assert_eq!(shown.unit, unit);
        assert!(shown.runs, "{shown:?}");
        assert_eq!(shown.active_state.as_deref(), Some("active"));
        assert_eq!(shown.sub_state.as_deref(), Some("running"));
        assert_eq!(shown.logs, format!("sudo journalctl -u '{unit}' -n 50"));
        assert_eq!(shown.cannot_run, None);

        // A new adapter token: shown to no one, and the instance restarted
        // with it.
        let refused = regenerate_token(
            State(f.state.clone()),
            f.operator.clone(),
            path("telegram", "bot"),
            token_shown(),
        )
        .await;
        assert!(
            matches!(&refused, Err(ApiError::ChatAppRefused(r)) if r.status == 409),
            "{:?}",
            refused.map(|_| ())
        );
        assert_eq!(
            adapter_token(&f.state, &key).await.as_deref(),
            Some(token.as_str())
        );
        let Json(again) = regenerate_token(
            State(f.state.clone()),
            f.operator.clone(),
            path("telegram", "bot"),
            Query(ShowToken::default()),
        )
        .await
        .expect("regenerate");
        assert_eq!(again.adapter_token, None);
        crate::channel_units::reconcile(&f.state).await;
        let now = adapter_token(&f.state, &key).await.expect("token");
        assert_ne!(now, token);
        let given = std::fs::read_to_string(&env).unwrap();
        assert!(
            given.contains(&format!("LANTING_ADAPTER_TOKEN=\"{now}\"\n")),
            "{given}"
        );
        assert_eq!(how(), Some(("active".into(), 2)));

        // Paused: stopped, and what it was given removed; resumed: started.
        let _ = pause(
            State(f.state.clone()),
            f.operator.clone(),
            path("telegram", "bot"),
        )
        .await
        .expect("pause");
        crate::channel_units::reconcile(&f.state).await;
        assert!(!env.exists());
        assert_eq!(how().unwrap().0, "inactive");
        let shown = view(&f.state, "telegram", "bot")
            .await
            .unwrap()
            .unit
            .expect("unit");
        assert!(!shown.runs && shown.cannot_run.is_none(), "{shown:?}");
        let _ = resume(
            State(f.state.clone()),
            f.operator.clone(),
            path("telegram", "bot"),
        )
        .await
        .expect("resume");
        crate::channel_units::reconcile(&f.state).await;
        assert!(env.exists());
        assert_eq!(how().unwrap().0, "active");

        // config.toml's accounts are not the gateway's to run.
        let _ = f.state.channel_router.swap(channel_router::ChannelTables {
            channels: [(
                "telegram".to_string(),
                ChannelEntry {
                    accounts: vec![ChannelAccount {
                        id: "bot".into(),
                        adapter_token_ref: "secret:channel:telegram:other".into(),
                        dm_policy: DmPolicy::Allowlist,
                        allow_from: Vec::new(),
                        admins: Vec::new(),
                        bot_username: None,
                        group_policy: GroupPolicy::Off,
                        allow_groups: Vec::new(),
                    }],
                },
            )]
            .into_iter()
            .collect(),
            ..Default::default()
        });
        crate::channel_units::reconcile(&f.state).await;
        assert!(!env.exists());
        assert_eq!(how().unwrap().0, "inactive");
        let listed = view(&f.state, "telegram", "bot").await.unwrap();
        assert_eq!(listed.source, "config");
        assert!(listed.unit.is_none());
        let _ = f
            .state
            .channel_router
            .swap(channel_router::ChannelTables::default());
        crate::channel_units::reconcile(&f.state).await;
        assert_eq!(how().unwrap().0, "active");

        // Removed: stopped, its file gone.
        delete(
            State(f.state.clone()),
            f.operator.clone(),
            path("telegram", "bot"),
        )
        .await
        .expect("delete");
        crate::channel_units::reconcile(&f.state).await;
        assert!(!env.exists());
        assert_eq!(how().unwrap().0, "inactive");
    }

    /// Adapters in managed mode (issue #519), over a real WebSocket.
    mod managed {
        use super::*;
        use futures_util::{SinkExt as _, StreamExt as _};
        use lanting_proto::channel::ChannelFrame;
        use std::net::SocketAddr;
        use std::time::Duration;
        use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest as _};

        const ROTATED: &str = "lark-app-secret-rotated-fedcba9876543210";

        type Adapter = tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >;

        /// What the gateway logs, kept for the test to read.
        #[derive(Clone, Default)]
        struct Logged(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

        impl std::io::Write for Logged {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Logged {
            type Writer = Self;
            fn make_writer(&'a self) -> Self {
                self.clone()
            }
        }

        impl Logged {
            fn text(&self) -> String {
                String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
            }
        }

        /// What the gateway logs from now on, kept, for this thread, while
        /// what it returns is held. With a single scoped subscriber anywhere,
        /// tracing takes a callsite's interest from the default of the thread
        /// that reaches it first, so a test on another thread, without one,
        /// that first reached a line this test reads would keep it from this
        /// test. A second subscriber, kept with it and wanting nothing, makes
        /// tracing ask every subscriber set up instead, and works out again,
        /// as it is set up, the lines reached before.
        fn logging() -> (
            Logged,
            (tracing::subscriber::DefaultGuard, tracing::Dispatch),
        ) {
            let logged = Logged::default();
            let guard = tracing::subscriber::set_default(
                tracing_subscriber::fmt()
                    .with_env_filter(tracing_subscriber::EnvFilter::new(
                        "lanting_gateway=trace,lanting_db=trace",
                    ))
                    .with_writer(logged.clone())
                    .with_ansi(false)
                    .finish(),
            );
            let second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
            (logged, (guard, second))
        }

        /// The next frame of `adapter`, whatever it is connected over.
        async fn frame_over<S>(adapter: &mut tokio_tungstenite::WebSocketStream<S>) -> ChannelFrame
        where
            S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
        {
            loop {
                let message = tokio::time::timeout(Duration::from_secs(10), adapter.next())
                    .await
                    .expect("a frame in time")
                    .expect("open")
                    .expect("read");
                if let tungstenite::Message::Text(text) = message {
                    return serde_json::from_str(&text).expect("a frame");
                }
            }
        }

        /// The adapters' routes of `state` on a Unix socket at `path`, as the
        /// gateway serves them.
        fn served_on_socket(state: AppState, path: &std::path::Path) {
            let listener = tokio::net::UnixListener::bind(path).expect("bind");
            let service = crate::adapter_routes()
                .with_state(state)
                .into_make_service_with_connect_info::<crate::channel_units::Peer>();
            tokio::spawn(async move { axum::serve(listener, service).await });
        }

        /// A connection over the socket at `path` for the chat app `sales`.
        async fn over_socket(
            path: &std::path::Path,
            token: &str,
            query: &str,
        ) -> Result<tokio_tungstenite::WebSocketStream<tokio::net::UnixStream>, tungstenite::Error>
        {
            let stream = tokio::net::UnixStream::connect(path)
                .await
                .expect("connect");
            let mut request =
                format!("ws://localhost/api/v1/channel?channel=lark&account=sales{query}")
                    .into_client_request()
                    .expect("ws request");
            request.headers_mut().insert(
                "x-adapter-token",
                tungstenite::http::HeaderValue::from_str(token).expect("token"),
            );
            tokio_tungstenite::client_async(request, stream)
                .await
                .map(|(adapter, _)| adapter)
        }

        /// The channel WebSocket of `state`, served on this host; seen as
        /// coming from `peer` when given, as a request from the network.
        async fn served(state: AppState, peer: Option<SocketAddr>) -> SocketAddr {
            let mut router = axum::Router::new()
                .route(
                    "/api/v1/channel",
                    axum::routing::get(crate::api::channel::handler),
                )
                .with_state(state);
            if let Some(peer) = peer {
                router = router.layer(axum::middleware::map_request(
                    move |mut req: axum::extract::Request| async move {
                        req.extensions_mut()
                            .insert(axum::extract::ConnectInfo(peer));
                        req
                    },
                ));
            }
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let addr = listener.local_addr().expect("addr");
            tokio::spawn(async move {
                axum::serve(
                    listener,
                    router.into_make_service_with_connect_info::<SocketAddr>(),
                )
                .await
            });
            addr
        }

        async fn connect(
            addr: SocketAddr,
            account: (&str, &str),
            token: &str,
            query: &str,
            headers: &[(&'static str, &str)],
        ) -> Result<Adapter, tungstenite::Error> {
            let mut request = format!(
                "ws://{addr}/api/v1/channel?channel={}&account={}{query}",
                account.0, account.1
            )
            .into_client_request()
            .expect("ws request");
            request.headers_mut().insert(
                "x-adapter-token",
                tungstenite::http::HeaderValue::from_str(token).expect("token"),
            );
            for (name, value) in headers {
                request.headers_mut().insert(
                    *name,
                    tungstenite::http::HeaderValue::from_str(value).expect("header"),
                );
            }
            tokio_tungstenite::connect_async(request)
                .await
                .map(|(adapter, _)| adapter)
        }

        async fn next(adapter: &mut Adapter) -> ChannelFrame {
            loop {
                let message = tokio::time::timeout(Duration::from_secs(10), adapter.next())
                    .await
                    .expect("a frame in time")
                    .expect("open")
                    .expect("read");
                if let tungstenite::Message::Text(text) = message {
                    return serde_json::from_str(&text).expect("a frame");
                }
            }
        }

        async fn settings(adapter: &mut Adapter) -> ChannelSettings {
            match next(adapter).await {
                ChannelFrame::Settings(settings) => settings,
                other => panic!("expected settings, got {other:?}"),
            }
        }

        async fn send(adapter: &mut Adapter, frame: &ChannelFrame) {
            adapter
                .send(tungstenite::Message::Text(
                    serde_json::to_string(frame).expect("json").into(),
                ))
                .await
                .expect("send");
        }

        /// Nothing comes before the answer to a ping.
        async fn nothing_more(adapter: &mut Adapter) {
            send(adapter, &ChannelFrame::Ping).await;
            let frame = next(adapter).await;
            assert!(matches!(frame, ChannelFrame::Pong), "{frame:?}");
        }

        /// A connection to the chat app `sales`: the commands, then what
        /// else comes first.
        async fn opened(
            addr: SocketAddr,
            token: &str,
            query: &str,
            headers: &[(&'static str, &str)],
        ) -> Adapter {
            let mut adapter = connect(addr, ("lark", "sales"), token, query, headers)
                .await
                .expect("the adapter connects");
            let frame = next(&mut adapter).await;
            assert!(matches!(frame, ChannelFrame::Commands(_)), "{frame:?}");
            adapter
        }

        async fn put_secret(f: &Fixture, value: &str) -> SecretSet {
            let Json(set) = set_secret(
                State(f.state.clone()),
                f.operator.clone(),
                Path(("lark".into(), "sales".into(), "app_secret".into())),
                Json(SecretValue {
                    value: value.into(),
                }),
            )
            .await
            .expect("secret");
            set
        }

        async fn change(f: &Fixture, change: ChatAppChange) -> ChatAppView {
            let Json(view) = update(
                State(f.state.clone()),
                f.operator.clone(),
                path("lark", "sales"),
                Json(change),
            )
            .await
            .expect("update");
            view
        }

        async fn shown(f: &Fixture) -> ChatAppView {
            view(&f.state, "lark", "sales").await.expect("view")
        }

        /// The view once `done` says so, within a few seconds.
        async fn shown_when(f: &Fixture, done: impl Fn(&ChatAppView) -> bool) -> ChatAppView {
            for _ in 0..100 {
                let now = shown(f).await;
                if done(&now) {
                    return now;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            panic!("never so: {:?}", shown(f).await);
        }

        fn status(state: ChannelState, error: Option<&str>) -> ChannelFrame {
            status_at(state, error, None)
        }

        fn status_at(
            state: ChannelState,
            error: Option<&str>,
            revision: Option<u64>,
        ) -> ChannelFrame {
            ChannelFrame::Status(ChannelStatus {
                account_id: "sales".into(),
                state,
                error: error.map(str::to_string),
                revision,
            })
        }

        /// Sessions of `account` wait once their first settings are
        /// queued: told with the first, let go with the second.
        fn hold(
            account: &str,
        ) -> (
            std::sync::Arc<tokio::sync::Notify>,
            std::sync::Arc<tokio::sync::Notify>,
        ) {
            let pair = (
                std::sync::Arc::new(tokio::sync::Notify::new()),
                std::sync::Arc::new(tokio::sync::Notify::new()),
            );
            crate::api::channel::OPENINGS_HELD
                .lock()
                .unwrap()
                .insert(account.to_string(), pair.clone());
            pair
        }

        fn let_go(account: &str) {
            crate::api::channel::OPENINGS_HELD
                .lock()
                .unwrap()
                .remove(account);
        }

        async fn made(f: &Fixture, account: &str) -> String {
            let (_, Json(made)) = create(
                State(f.state.clone()),
                f.operator.clone(),
                token_shown(),
                Json(NewChatApp {
                    account_id: account.into(),
                    ..lark(Some(f.agent))
                }),
            )
            .await
            .expect("create");
            let Json(_) = set_secret(
                State(f.state.clone()),
                f.operator.clone(),
                Path(("lark".into(), account.into(), "app_secret".into())),
                Json(SecretValue {
                    value: APP_SECRET.into(),
                }),
            )
            .await
            .expect("secret");
            made.adapter_token.expect("shown")
        }

        /// A managed session of `account`, from its connection until it
        /// waits as [`hold`] holds it.
        async fn held_at_opening(
            addr: SocketAddr,
            account: &'static str,
            token: String,
            reached: &tokio::sync::Notify,
        ) -> tokio::task::JoinHandle<Result<Adapter, tungstenite::Error>> {
            let connecting = tokio::spawn(async move {
                connect(addr, ("lark", account), &token, "&managed=true", &[]).await
            });
            tokio::time::timeout(Duration::from_secs(10), reached.notified())
                .await
                .expect("the session reads its first settings");
            connecting
        }

        #[tokio::test]
        async fn a_managed_adapter_is_sent_its_settings_and_secrets_only_over_loopback_or_tls() {
            let (logged, _logging) = logging();
            let f = fixture().await;
            let (_, Json(made)) = create(
                State(f.state.clone()),
                f.operator.clone(),
                token_shown(),
                Json(lark(Some(f.agent))),
            )
            .await
            .expect("create");
            let token = made.adapter_token.clone().expect("shown");
            let set = put_secret(&f, APP_SECRET).await;
            let local = served(f.state.clone(), None).await;
            let mut said = vec![serde_json::to_string(&made.chat_app).unwrap()];

            // On loopback: the settings and the secret, right after the
            // commands.
            let mut adapter = opened(local, &token, "&managed=true", &[]).await;
            let first = settings(&mut adapter).await;
            assert_eq!(first.account_id, "sales");
            assert_eq!(first.revision, u64::try_from(set.revision).unwrap());
            assert_eq!(
                Value::Object(first.settings.clone()),
                json!({"app_id": "cli_a1", "domain": "feishu"})
            );
            assert_eq!(
                first.secrets,
                BTreeMap::from([("app_secret".to_string(), APP_SECRET.to_string())])
            );
            assert_eq!(first.withheld, None);
            nothing_more(&mut adapter).await;
            let now = shown(&f).await;
            assert!(now.connected && now.managed, "{now:?}");
            assert_eq!(now.secrets_withheld, None);

            // Sent again as the settings change, and as a secret does; not
            // for a change of who may use the bot.
            change(
                &f,
                ChatAppChange {
                    settings: Some(json!({"app_id": "cli_b2", "domain": "lark"})),
                    ..Default::default()
                },
            )
            .await;
            let second = settings(&mut adapter).await;
            assert!(second.revision > first.revision);
            assert_eq!(second.settings["app_id"], "cli_b2");
            assert_eq!(second.secrets["app_secret"], APP_SECRET);
            said.push(
                serde_json::to_string(
                    &change(
                        &f,
                        ChatAppChange {
                            dm_policy: Some(DmPolicy::Allowlist),
                            ..Default::default()
                        },
                    )
                    .await,
                )
                .unwrap(),
            );
            nothing_more(&mut adapter).await;
            said.push(serde_json::to_string(&put_secret(&f, ROTATED).await).unwrap());
            let third = settings(&mut adapter).await;
            assert!(third.revision > second.revision);
            assert_eq!(third.secrets["app_secret"], ROTATED);
            nothing_more(&mut adapter).await;

            // What the adapter says is the chat app's last error, without
            // a secret it echoes; cleared once it connects.
            send(&mut adapter, &status(ChannelState::Connecting, None)).await;
            send(
                &mut adapter,
                &status(
                    ChannelState::AuthFailed,
                    Some(&format!("Lark refused app_secret {ROTATED}\n(code 10014)")),
                ),
            )
            .await;
            let failed = shown_when(&f, |v| v.last_error.is_some()).await;
            assert_eq!(
                failed.last_error.as_deref(),
                Some("auth_failed: Lark refused app_secret [secret] (code 10014)")
            );
            assert!(failed.last_error_at.is_some());
            assert_eq!(failed.adapter_state, Some("auth_failed"));
            said.push(serde_json::to_string(&failed).unwrap());
            send(&mut adapter, &status(ChannelState::Connected, None)).await;
            let connected = shown_when(&f, |v| v.last_error.is_none()).await;
            assert_eq!(connected.adapter_state, Some("connected"));
            assert_eq!(connected.last_error_at, None);
            adapter.close(None).await.expect("close");

            // An adapter that does not ask gets what it always did.
            let mut older = opened(local, &token, "", &[]).await;
            nothing_more(&mut older).await;
            let now = shown_when(&f, |v| !v.managed).await;
            assert!(now.connected && now.adapter_state.is_none(), "{now:?}");
            older.close(None).await.expect("close");

            // From the network: the settings, without the secrets, and why.
            let network = served(f.state.clone(), Some("192.0.2.7:40000".parse().unwrap())).await;
            let mut far = opened(network, &token, "&managed=true", &[]).await;
            let withheld = settings(&mut far).await;
            assert!(withheld.secrets.is_empty());
            assert_eq!(withheld.settings["app_id"], "cli_b2");
            let why = withheld.withheld.clone().expect("why");
            assert!(why.contains("192.0.2.7"), "{why}");
            let now = shown_when(&f, |v| v.managed).await;
            assert_eq!(now.secrets_withheld.as_deref(), Some(why.as_str()));
            assert_eq!(
                now.last_error,
                Some(format!("secrets withheld: {why}")),
                "{now:?}"
            );
            said.push(serde_json::to_string(&now).unwrap());
            // A secret set changes nothing it is sent; a setting does.
            put_secret(&f, APP_SECRET).await;
            nothing_more(&mut far).await;
            change(
                &f,
                ChatAppChange {
                    settings: Some(json!({"app_id": "cli_c3", "domain": "lark"})),
                    ..Default::default()
                },
            )
            .await;
            let later = settings(&mut far).await;
            assert!(later.secrets.is_empty() && later.withheld.is_some());
            assert_eq!(later.settings["app_id"], "cli_c3");
            far.close(None).await.expect("close");

            // Through a proxy on this host: only one that says it took the
            // connection over TLS.
            let mut proxied = opened(
                local,
                &token,
                "&managed=true",
                &[("x-forwarded-for", "203.0.113.5")],
            )
            .await;
            let plain = settings(&mut proxied).await;
            assert!(plain.secrets.is_empty() && plain.withheld.is_some());
            proxied.close(None).await.expect("close");
            let mut tls = opened(
                local,
                &token,
                "&managed=true",
                &[
                    ("x-forwarded-for", "203.0.113.5"),
                    ("x-forwarded-proto", "https"),
                ],
            )
            .await;
            let over_tls = settings(&mut tls).await;
            assert_eq!(over_tls.secrets["app_secret"], APP_SECRET);
            assert_eq!(over_tls.withheld, None);
            tls.close(None).await.expect("close");

            let Json(all) = list(State(f.state.clone()), f.operator.clone())
                .await
                .expect("list");
            said.push(serde_json::to_string(&all).unwrap());
            said.extend(audit_details(&f.state).await);
            said.push(logged.text());
            assert!(
                logged
                    .text()
                    .contains("sent a managed channel adapter its settings without the secrets"),
                "the gateway's log is read"
            );
            for text in &said {
                for secret in [APP_SECRET, ROTATED, token.as_str()] {
                    assert!(!text.contains(secret), "a secret came out: {text}");
                }
            }
        }

        #[tokio::test]
        async fn settings_changed_as_the_first_were_read_follow_them_and_never_go_before() {
            let f = fixture().await;
            let token = made(&f, "early").await;
            let (reached, go) = hold("early");
            let local = served(f.state.clone(), None).await;
            let connecting = held_at_opening(local, "early", token, &reached).await;
            // Changed after the first settings were read, before the session
            // is managed: no session is sent them yet.
            let Json(_) = update(
                State(f.state.clone()),
                f.operator.clone(),
                path("lark", "early"),
                Json(ChatAppChange {
                    settings: Some(json!({"app_id": "cli_b2", "domain": "lark"})),
                    ..Default::default()
                }),
            )
            .await
            .expect("update");
            go.notify_one();
            let_go("early");
            let mut adapter = connecting.await.unwrap().expect("the adapter connects");
            let frame = next(&mut adapter).await;
            assert!(matches!(frame, ChannelFrame::Commands(_)), "{frame:?}");
            let first = settings(&mut adapter).await;
            assert_eq!(first.settings["app_id"], "cli_a1");
            let newer = settings(&mut adapter).await;
            assert!(newer.revision > first.revision);
            assert_eq!(newer.settings["app_id"], "cli_b2");
            assert_eq!(newer.secrets["app_secret"], APP_SECRET);
            nothing_more(&mut adapter).await;
            // The first ones are never sent after them.
            let key = AccountKey::new("lark", "early");
            let (tx, _) = f
                .state
                .channel_router
                .managed_session(&key)
                .await
                .expect("managed");
            assert!(!f.state.channel_router.send_settings(&key, &tx, first).await);
            push_settings(&f.state, "lark", "early").await;
            nothing_more(&mut adapter).await;
        }

        #[tokio::test]
        async fn a_token_made_again_as_the_first_settings_are_read_lets_nothing_out() {
            let f = fixture().await;
            let token = made(&f, "renewed").await;
            let (reached, go) = hold("renewed");
            let local = served(f.state.clone(), None).await;
            let connecting = held_at_opening(local, "renewed", token, &reached).await;
            let Json(_) = regenerate_token(
                State(f.state.clone()),
                f.operator.clone(),
                path("lark", "renewed"),
                token_shown(),
            )
            .await
            .expect("a new token");
            go.notify_one();
            let_go("renewed");
            let mut adapter = connecting.await.unwrap().expect("upgraded");
            // Refused as it registers: closed, and not one frame went, the
            // settings queued with their secret least of all.
            loop {
                match tokio::time::timeout(Duration::from_secs(10), adapter.next())
                    .await
                    .expect("closed in time")
                {
                    Some(Ok(tungstenite::Message::Text(text))) => {
                        panic!("a frame went out: {text}")
                    }
                    Some(Ok(tungstenite::Message::Close(_)) | Err(_)) | None => break,
                    Some(Ok(_)) => {}
                }
            }
            let key = AccountKey::new("lark", "renewed");
            assert!(f.state.channel_router.session(&key).await.is_none());
        }

        #[tokio::test]
        async fn what_an_adapter_says_is_kept_without_any_secret_it_was_sent_once_a_second() {
            use base64::Engine as _;
            let f = fixture().await;
            let (_, Json(made)) = create(
                State(f.state.clone()),
                f.operator.clone(),
                token_shown(),
                Json(lark(Some(f.agent))),
            )
            .await
            .expect("create");
            put_secret(&f, APP_SECRET).await;
            let local = served(f.state.clone(), None).await;
            let mut adapter = opened(
                local,
                made.adapter_token.as_deref().unwrap(),
                "&managed=true",
                &[],
            )
            .await;
            let first = settings(&mut adapter).await;
            put_secret(&f, ROTATED).await;
            let second = settings(&mut adapter).await;
            assert_eq!(second.secrets["app_secret"], ROTATED);

            // The secret it was sent before, and the one now, encoded.
            let encoded = base64::engine::general_purpose::STANDARD.encode(ROTATED);
            send(
                &mut adapter,
                &status_at(
                    ChannelState::AuthFailed,
                    Some(&format!(
                        "old {APP_SECRET} new {encoded} cut {}",
                        &ROTATED[..12]
                    )),
                    Some(second.revision),
                ),
            )
            .await;
            let failed = shown_when(&f, |v| v.last_error.is_some()).await;
            assert_eq!(
                failed.last_error.as_deref(),
                Some("auth_failed: old [secret] new [secret] cut [secret]")
            );
            // Of the settings before: nothing.
            send(
                &mut adapter,
                &status_at(ChannelState::Failed, Some("stale"), Some(first.revision)),
            )
            .await;
            nothing_more(&mut adapter).await;
            let now = shown(&f).await;
            assert_eq!(now.adapter_state, Some("auth_failed"));
            assert_eq!(now.last_error, failed.last_error);

            // Within a second of a write, the next waits for it to pass, and
            // is written though the adapter is gone by then.
            let key = AccountKey::new("lark", "sales");
            let held = f.state.channel_router.hold_writes(&key).await;
            send(
                &mut adapter,
                &status_at(ChannelState::Connected, None, Some(second.revision)),
            )
            .await;
            nothing_more(&mut adapter).await;
            let now = shown(&f).await;
            assert_eq!(now.adapter_state, Some("connected"));
            assert_eq!(now.last_error, failed.last_error, "not written yet");
            adapter.close(None).await.expect("close");
            let gone = shown_when(&f, |v| v.adapter_state.is_none()).await;
            assert_eq!(gone.last_error, failed.last_error, "not written yet");
            drop(held);
            let cleared = shown_when(&f, |v| v.last_error.is_none()).await;
            assert_eq!(cleared.last_error_at, None);
        }

        #[tokio::test]
        async fn config_toml_s_account_is_not_managed() {
            let f = fixture().await;
            let owner = f.state.bootstrap_user_id.to_string();
            let token = "config-toml-adapter-token";
            let sealed = f
                .state
                .keyring
                .as_ref()
                .unwrap()
                .seal(token.as_bytes())
                .await
                .expect("seal");
            creds::create(
                &f.state.db,
                NewCredential {
                    scope: CredentialScope::User,
                    scope_id: &owner,
                    provider: "channel:lark",
                    name: Some("sales"),
                    api_key_ciphertext: &sealed,
                    priority: 0,
                    limits: json!({}),
                },
            )
            .await
            .expect("credential");
            let mut channels = channel_router::Channels::new();
            channels.insert(
                "lark".into(),
                ChannelEntry {
                    accounts: vec![ChannelAccount {
                        id: "sales".into(),
                        adapter_token_ref: "secret:channel:lark:sales".into(),
                        dm_policy: DmPolicy::Open,
                        allow_from: Vec::new(),
                        admins: Vec::new(),
                        bot_username: None,
                        group_policy: GroupPolicy::Off,
                        allow_groups: Vec::new(),
                    }],
                },
            );
            let _ = f.state.channel_router.swap(ChannelTables {
                channels,
                ..Default::default()
            });
            let local = served(f.state.clone(), None).await;
            match connect(local, ("lark", "sales"), token, "&managed=true", &[]).await {
                Err(tungstenite::Error::Http(refused)) => {
                    assert_eq!(refused.status(), tungstenite::http::StatusCode::CONFLICT);
                }
                other => panic!("expected a refusal, got {:?}", other.map(|_| ())),
            }
            let mut adapter = opened(local, token, "", &[]).await;
            nothing_more(&mut adapter).await;
        }

        #[tokio::test]
        async fn where_the_gateway_runs_the_adapter_only_its_instance_gets_in() {
            use crate::channel_units::tests::{
                Systemd, Told, adapter_binary, me, running, scripted,
            };
            use std::sync::{Arc, Mutex};
            let (logged, _logging) = logging();
            let mut f = fixture().await;
            let dir = tempfile::tempdir().unwrap();
            let unit = "lanting-channel-lark@sales.service";
            let cgroup = format!("/system.slice/system-lanting\\x2dchannel\\x2dlark.slice/{unit}");
            let systemd = Arc::new(Mutex::new(Systemd {
                installed: vec!["lark".into()],
                binary: adapter_binary(dir.path()),
                ..Systemd::default()
            }));
            systemd
                .lock()
                .unwrap()
                .cgroup
                .insert(unit.into(), cgroup.clone());
            let me_pid = i32::try_from(std::process::id()).unwrap();
            // This process, as /proc would say of a process of `cgroup`.
            let in_cgroup = |cgroup: &str| {
                let mut told = Told::default();
                told.0.insert(me_pid, (format!("0::{cgroup}\n"), me()));
                Arc::new(told)
            };
            f.state.channel_units = Arc::new(running(
                scripted(Arc::clone(&systemd)),
                in_cgroup(&cgroup),
                dir.path(),
            ));
            let (_, Json(made)) = create(
                State(f.state.clone()),
                f.operator.clone(),
                Query(ShowToken::default()),
                Json(lark(Some(f.agent))),
            )
            .await
            .expect("create");
            assert_eq!(made.adapter_token, None);
            put_secret(&f, APP_SECRET).await;
            // As a token shown or used before the gateway ran the adapter.
            let token = adapter_token(&f.state, &AccountKey::new("lark", "sales"))
                .await
                .expect("token");

            // Over TCP, from loopback as a forwarder would connect, managed
            // or not: refused.
            let local = served(f.state.clone(), None).await;
            for query in ["", "&managed=true"] {
                match connect(local, ("lark", "sales"), &token, query, &[]).await {
                    Err(tungstenite::Error::Http(refused)) => {
                        assert_eq!(refused.status(), tungstenite::http::StatusCode::FORBIDDEN);
                    }
                    other => panic!("expected a refusal, got {:?}", other.map(|_| ())),
                }
            }
            // So are the files.
            let mut headers = axum::http::HeaderMap::new();
            headers.insert("x-adapter-token", token.parse().unwrap());
            let file = crate::api::channel::file(
                State(f.state.clone()),
                Query(crate::api::channel::ChannelQuery {
                    channel: "lark".into(),
                    account: "sales".into(),
                    since: None,
                    writing: false,
                    managed: false,
                }),
                Path((AgentId::new().to_string(), "x".into())),
                None,
                headers,
            )
            .await;
            assert!(
                matches!(file, Err(ApiError::Forbidden(_))),
                "{:?}",
                file.map(|_| ())
            );

            // Over the socket, as a process of the unit: in, with the secret.
            let socket = dir.path().join("adapters.sock");
            served_on_socket(f.state.clone(), &socket);
            let mut adapter = over_socket(&socket, &token, "&managed=true")
                .await
                .expect("the instance gets in");
            let frame = frame_over(&mut adapter).await;
            assert!(matches!(frame, ChannelFrame::Commands(_)), "{frame:?}");
            match frame_over(&mut adapter).await {
                ChannelFrame::Settings(sent) => {
                    assert_eq!(sent.secrets["app_secret"], APP_SECRET);
                    assert_eq!(sent.withheld, None);
                }
                other => panic!("expected settings, got {other:?}"),
            }
            adapter.close(None).await.expect("close");

            // From a process of any other cgroup: refused, managed or not.
            let mut elsewhere = f.state.clone();
            elsewhere.channel_units = Arc::new(running(
                scripted(Arc::clone(&systemd)),
                in_cgroup("/user.slice/user-1000.slice/session-1.scope"),
                dir.path(),
            ));
            let other_socket = dir.path().join("elsewhere.sock");
            served_on_socket(elsewhere, &other_socket);
            for query in ["", "&managed=true"] {
                match over_socket(&other_socket, &token, query).await {
                    Err(tungstenite::Error::Http(refused)) => {
                        assert_eq!(refused.status(), tungstenite::http::StatusCode::FORBIDDEN);
                    }
                    other => panic!("expected a refusal, got {:?}", other.map(|_| ())),
                }
            }

            // systemd does not answer: the instance, as systemd said last,
            // still gets in; one systemd would have to be asked of is turned
            // away for now (503), not refused, and that is logged once.
            systemd.lock().unwrap().unanswered.insert(unit.into());
            let mut adapter = over_socket(&socket, &token, "")
                .await
                .expect("the instance still gets in");
            adapter.close(None).await.expect("close");
            for _ in 0..2 {
                match over_socket(&other_socket, &token, "").await {
                    Err(tungstenite::Error::Http(away)) => {
                        assert_eq!(
                            away.status(),
                            tungstenite::http::StatusCode::SERVICE_UNAVAILABLE
                        );
                    }
                    other => panic!("expected to be turned away, got {:?}", other.map(|_| ())),
                }
            }
            let log = logged.text();
            assert!(
                log.contains("refused a connection for a chat app whose adapter the gateway runs"),
                "the refusals are logged: {log}"
            );
            assert_eq!(
                log.matches("systemd did not say how a chat app's adapter is")
                    .count(),
                1,
                "{log}"
            );
            assert!(!log.contains(APP_SECRET));
        }

        #[tokio::test]
        async fn a_token_the_instance_had_lets_nothing_in_once_the_gateway_stops_it_unsafe() {
            use crate::channel_units::tests::{
                Systemd, Told, adapter_binary, me, running, scripted,
            };
            use std::os::unix::fs::PermissionsExt as _;
            use std::sync::{Arc, Mutex};
            let mut f = fixture().await;
            let dir = tempfile::tempdir().unwrap();
            let unit = "lanting-channel-lark@sales.service";
            let cgroup = format!("/system.slice/system-lanting\\x2dchannel\\x2dlark.slice/{unit}");
            let binary = adapter_binary(dir.path());
            let systemd = Arc::new(Mutex::new(Systemd {
                installed: vec!["lark".into()],
                binary: binary.clone(),
                ..Systemd::default()
            }));
            systemd
                .lock()
                .unwrap()
                .cgroup
                .insert(unit.into(), cgroup.clone());
            let mut told = Told::default();
            told.0.insert(
                i32::try_from(std::process::id()).unwrap(),
                (format!("0::{cgroup}\n"), me()),
            );
            f.state.channel_units = Arc::new(running(
                scripted(Arc::clone(&systemd)),
                Arc::new(told),
                dir.path(),
            ));
            let _ = create(
                State(f.state.clone()),
                f.operator.clone(),
                Query(ShowToken::default()),
                Json(lark(Some(f.agent))),
            )
            .await
            .expect("create");
            put_secret(&f, APP_SECRET).await;
            let key = AccountKey::new("lark", "sales");

            // Taken on: the token the instance is given, and so had.
            crate::channel_units::reconcile(&f.state).await;
            assert_eq!(systemd.lock().unwrap().units[unit].0, "active");
            let had = adapter_token(&f.state, &key).await.expect("token");

            // Its binary anyone's to change now: stopped, with a new token.
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o777)).unwrap();
            crate::channel_units::reconcile(&f.state).await;
            assert_eq!(systemd.lock().unwrap().units[unit].0, "inactive");
            let now = adapter_token(&f.state, &key).await.expect("token");
            assert_ne!(now, had);

            let local = served(f.state.clone(), None).await;
            let refused = |got: Result<Adapter, tungstenite::Error>| match got {
                Err(tungstenite::Error::Http(refused)) => refused.status(),
                other => panic!("expected a refusal, got {:?}", other.map(|_| ())),
            };
            for query in ["", "&managed=true"] {
                // What ran as it, with the token it had, over TCP: not let in.
                assert_eq!(
                    refused(connect(local, ("lark", "sales"), &had, query, &[]).await),
                    tungstenite::http::StatusCode::UNAUTHORIZED
                );
                // Nor anything else, with the token now, until it is mended.
                assert_eq!(
                    refused(connect(local, ("lark", "sales"), &now, query, &[]).await),
                    tungstenite::http::StatusCode::FORBIDDEN
                );
            }
            let socket = dir.path().join("adapters.sock");
            served_on_socket(f.state.clone(), &socket);
            match over_socket(&socket, &now, "&managed=true").await {
                Err(tungstenite::Error::Http(refused)) => {
                    assert_eq!(refused.status(), tungstenite::http::StatusCode::FORBIDDEN);
                }
                other => panic!("expected a refusal, got {:?}", other.map(|_| ())),
            }

            // Its template removed as well: the gateway runs it no more, and
            // the token the instance had still lets nothing in.
            systemd.lock().unwrap().installed.clear();
            crate::channel_units::reconcile(&f.state).await;
            assert!(!f.state.channel_units.runs(&key));
            for query in ["", "&managed=true"] {
                assert_eq!(
                    refused(connect(local, ("lark", "sales"), &had, query, &[]).await),
                    tungstenite::http::StatusCode::UNAUTHORIZED
                );
            }
        }
    }
}
