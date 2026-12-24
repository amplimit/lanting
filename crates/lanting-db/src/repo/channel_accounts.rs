//! Chat apps the operator connects on the dashboard (issue #519): channel
//! accounts kept by the gateway, beside those of config.toml. A row holds
//! what config.toml gives an account and the platform's settings that are
//! not secret; its adapter token and the platform's secrets are credentials.

use chrono::{DateTime, Utc};
use lanting_core::AgentId;
use sqlx::SqlitePool;

use crate::repo::parse_db_uuid;
use crate::{DbError, Result};

/// What the operator sets of an account. The policies are as config.toml
/// writes them (`allowlist`, `open`, `off`); the gateway checks them.
#[derive(Debug, Clone, PartialEq)]
pub struct AccountFields {
    pub agent_id: Option<AgentId>,
    pub dm_policy: String,
    pub allow_from: Vec<String>,
    pub group_policy: String,
    pub allow_groups: Vec<String>,
    pub admins: Vec<String>,
    pub bot_username: Option<String>,
    /// The platform's fields that are not secret, as a JSON object.
    pub settings: serde_json::Value,
    pub paused: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChannelAccount {
    pub channel: String,
    pub account_id: String,
    pub fields: AccountFields,
    /// Grows with every change.
    pub revision: i64,
    /// Grows with every adapter token the gateway gives the account.
    pub token_revision: i64,
    pub last_error: Option<String>,
    pub last_error_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, sqlx::FromRow)]
struct Row {
    channel: String,
    account_id: String,
    agent_id: Option<String>,
    dm_policy: String,
    allow_from: String,
    group_policy: String,
    allow_groups: String,
    admins: String,
    bot_username: Option<String>,
    settings: String,
    paused: i64,
    revision: i64,
    token_revision: i64,
    last_error: Option<String>,
    last_error_at: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

const COLUMNS: &str = "channel, account_id, agent_id, dm_policy, allow_from, group_policy, \
                       allow_groups, admins, bot_username, settings, paused, revision, \
                       token_revision, last_error, last_error_at, created_at, updated_at";

fn list_of(value: &str, column: &'static str) -> Result<Vec<String>> {
    serde_json::from_str(value).map_err(|e| DbError::InvalidValue {
        column,
        message: e.to_string(),
    })
}

fn json(value: &impl serde::Serialize, column: &'static str) -> Result<String> {
    serde_json::to_string(value).map_err(|e| DbError::InvalidValue {
        column,
        message: e.to_string(),
    })
}

impl TryFrom<Row> for ChannelAccount {
    type Error = DbError;
    fn try_from(r: Row) -> Result<Self> {
        let settings = serde_json::from_str(&r.settings).map_err(|e| DbError::InvalidValue {
            column: "channel_accounts.settings",
            message: e.to_string(),
        })?;
        Ok(Self {
            fields: AccountFields {
                agent_id: r
                    .agent_id
                    .as_deref()
                    .map(|id| {
                        parse_db_uuid(id, "channel_accounts.agent_id").map(AgentId::from_uuid)
                    })
                    .transpose()?,
                dm_policy: r.dm_policy,
                allow_from: list_of(&r.allow_from, "channel_accounts.allow_from")?,
                group_policy: r.group_policy,
                allow_groups: list_of(&r.allow_groups, "channel_accounts.allow_groups")?,
                admins: list_of(&r.admins, "channel_accounts.admins")?,
                bot_username: r.bot_username,
                settings,
                paused: r.paused != 0,
            },
            channel: r.channel,
            account_id: r.account_id,
            revision: r.revision,
            token_revision: r.token_revision,
            last_error: r.last_error,
            last_error_at: r.last_error_at,
            created_at: r.created_at,
            updated_at: r.updated_at,
        })
    }
}

/// Every account, by channel and id.
pub async fn list(pool: &SqlitePool) -> Result<Vec<ChannelAccount>> {
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM channel_accounts ORDER BY channel, account_id"
    )))
    .fetch_all(pool)
    .await?;
    rows.into_iter().map(ChannelAccount::try_from).collect()
}

pub async fn find(
    pool: &SqlitePool,
    channel: &str,
    account_id: &str,
) -> Result<Option<ChannelAccount>> {
    let row: Option<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM channel_accounts WHERE channel = ?1 AND account_id = ?2"
    )))
    .bind(channel)
    .bind(account_id)
    .fetch_optional(pool)
    .await?;
    row.map(ChannelAccount::try_from).transpose()
}

/// What goes with an account besides its row.
#[derive(Debug, Clone, Copy)]
pub struct Leftovers<'a> {
    /// The user whose credentials (scope `user`) the account's are.
    pub owner: &'a str,
    /// Its credentials, by provider and name: its adapter token.
    pub credentials: &'a [(String, String)],
    /// The provider its platform's secrets are kept under: each one named
    /// `<account_id>.<field>` goes, whatever the field, as one a later
    /// version knows.
    pub secrets: Option<&'a str>,
    /// Who was let in on the account, by invite or as a group, and the
    /// refusals, group parents and sender aliases noted on it. Left alone
    /// while config.toml has the account too, which they are then for.
    pub access: bool,
}

/// The tables that note who was let in on an account, and what was seen
/// on it, by `(channel, account_id)`. `channel_allowlist` before the
/// invites it names.
const ACCESS_TABLES: &[&str] = &[
    "channel_allowlist",
    "channel_invites",
    "channel_groups",
    "channel_group_parents",
    "channel_refusals",
    "channel_sender_aliases",
];

/// Remove `leftovers` of `account_id` of `channel`: the ciphertexts of the
/// credentials removed.
async fn clear(
    tx: &mut sqlx::SqliteConnection,
    channel: &str,
    account_id: &str,
    leftovers: Leftovers<'_>,
) -> Result<Vec<Vec<u8>>> {
    if leftovers.access {
        for table in ACCESS_TABLES {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "DELETE FROM {table} WHERE channel = ?1 AND account_id = ?2"
            )))
            .bind(channel)
            .bind(account_id)
            .execute(&mut *tx)
            .await?;
        }
    }
    let mut removed = Vec::new();
    for (provider, name) in leftovers.credentials {
        let gone: Option<Vec<u8>> = sqlx::query_scalar(
            "DELETE FROM credentials \
             WHERE scope = ?1 AND scope_id = ?2 AND provider = ?3 AND name = ?4 \
             RETURNING api_key",
        )
        .bind(crate::repo::credentials::CredentialScope::User.as_str())
        .bind(leftovers.owner)
        .bind(provider)
        .bind(name)
        .fetch_optional(&mut *tx)
        .await?;
        removed.extend(gone);
    }
    if let Some(provider) = leftovers.secrets {
        let gone: Vec<Vec<u8>> = sqlx::query_scalar(
            "DELETE FROM credentials \
             WHERE scope = ?1 AND scope_id = ?2 AND provider = ?3 \
             AND substr(name, 1, length(?4) + 1) = ?4 || '.' \
             RETURNING api_key",
        )
        .bind(crate::repo::credentials::CredentialScope::User.as_str())
        .bind(leftovers.owner)
        .bind(provider)
        .bind(account_id)
        .fetch_all(&mut *tx)
        .await?;
        removed.extend(gone);
    }
    Ok(removed)
}

/// Keep account `account_id` of `channel`, with `token`, its adapter
/// token's credential, in one transaction; a conflict when there is one.
/// What an account of that name left behind goes first, so the new one
/// inherits none of it: the account kept, and the ciphertexts of the
/// credentials removed.
pub async fn create(
    pool: &SqlitePool,
    channel: &str,
    account_id: &str,
    fields: &AccountFields,
    leftovers: Leftovers<'_>,
    token: &crate::repo::credentials::NewCredential<'_>,
) -> Result<(ChannelAccount, Vec<Vec<u8>>)> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let done = sqlx::query(
        "INSERT INTO channel_accounts (channel, account_id, agent_id, dm_policy, allow_from, \
         group_policy, allow_groups, admins, bot_username, settings, paused) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11) \
         ON CONFLICT (channel, account_id) DO NOTHING",
    )
    .bind(channel)
    .bind(account_id)
    .bind(fields.agent_id.map(|id| id.to_string()))
    .bind(&fields.dm_policy)
    .bind(json(&fields.allow_from, "channel_accounts.allow_from")?)
    .bind(&fields.group_policy)
    .bind(json(&fields.allow_groups, "channel_accounts.allow_groups")?)
    .bind(json(&fields.admins, "channel_accounts.admins")?)
    .bind(fields.bot_username.as_deref())
    .bind(json(&fields.settings, "channel_accounts.settings")?)
    .bind(i64::from(fields.paused))
    .execute(&mut *tx)
    .await?;
    if done.rows_affected() == 0 {
        return Err(DbError::Conflict("channel_accounts (channel, account_id)"));
    }
    let removed = clear(&mut tx, channel, account_id, leftovers).await?;
    crate::repo::credentials::insert(&mut *tx, token).await?;
    tx.commit().await?;
    let made = find(pool, channel, account_id)
        .await?
        .ok_or(DbError::NotFound)?;
    Ok((made, removed))
}

/// Set what the operator sets of the account, as it is at `revision`: a
/// conflict when it changed since, not found when it is not kept.
pub async fn update(
    pool: &SqlitePool,
    channel: &str,
    account_id: &str,
    revision: i64,
    fields: &AccountFields,
) -> Result<ChannelAccount> {
    let done = sqlx::query(
        "UPDATE channel_accounts SET agent_id = ?4, dm_policy = ?5, allow_from = ?6, \
         group_policy = ?7, allow_groups = ?8, admins = ?9, bot_username = ?10, \
         settings = ?11, paused = ?12, revision = revision + 1, \
         updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') \
         WHERE channel = ?1 AND account_id = ?2 AND revision = ?3",
    )
    .bind(channel)
    .bind(account_id)
    .bind(revision)
    .bind(fields.agent_id.map(|id| id.to_string()))
    .bind(&fields.dm_policy)
    .bind(json(&fields.allow_from, "channel_accounts.allow_from")?)
    .bind(&fields.group_policy)
    .bind(json(&fields.allow_groups, "channel_accounts.allow_groups")?)
    .bind(json(&fields.admins, "channel_accounts.admins")?)
    .bind(fields.bot_username.as_deref())
    .bind(json(&fields.settings, "channel_accounts.settings")?)
    .bind(i64::from(fields.paused))
    .execute(pool)
    .await?;
    changed(pool, channel, account_id, done.rows_affected()).await
}

/// Keep `credential` in place of the one of its handle, enabled, and note
/// the change on account `account_id` of `channel`, with `token` as a new
/// adapter token, which ends the session the old one let in: in one
/// transaction. The account now, and the ciphertext replaced. Not found
/// when the account is not kept, and then the credential is not touched.
pub async fn set_credential(
    pool: &SqlitePool,
    channel: &str,
    account_id: &str,
    token: bool,
    credential: &crate::repo::credentials::NewCredential<'_>,
) -> Result<(ChannelAccount, Option<Vec<u8>>)> {
    let Some(name) = credential.name else {
        return Err(DbError::InvalidValue {
            column: "credentials.name",
            message: "a chat app's credential has a name".into(),
        });
    };
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let done = sqlx::query(
        "UPDATE channel_accounts SET revision = revision + 1, \
         token_revision = token_revision + ?3, \
         updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') \
         WHERE channel = ?1 AND account_id = ?2",
    )
    .bind(channel)
    .bind(account_id)
    .bind(i64::from(token))
    .execute(&mut *tx)
    .await?;
    if done.rows_affected() == 0 {
        return Err(DbError::NotFound);
    }
    let was: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT api_key FROM credentials \
         WHERE scope = ?1 AND scope_id = ?2 AND provider = ?3 AND name = ?4",
    )
    .bind(credential.scope.as_str())
    .bind(credential.scope_id)
    .bind(credential.provider)
    .bind(name)
    .fetch_optional(&mut *tx)
    .await?;
    if was.is_some() {
        sqlx::query(
            "UPDATE credentials SET api_key = ?5, enabled = 1 \
             WHERE scope = ?1 AND scope_id = ?2 AND provider = ?3 AND name = ?4",
        )
        .bind(credential.scope.as_str())
        .bind(credential.scope_id)
        .bind(credential.provider)
        .bind(name)
        .bind(credential.api_key_ciphertext)
        .execute(&mut *tx)
        .await?;
    } else {
        crate::repo::credentials::insert(&mut *tx, credential).await?;
    }
    tx.commit().await?;
    let now = find(pool, channel, account_id)
        .await?
        .ok_or(DbError::NotFound)?;
    Ok((now, was))
}

/// Keep `error` as what last kept the account's adapter from its platform,
/// with the time, or clear it with `None`. Neither a change the operator
/// made nor one to its revision. Whether it changed: the same error again
/// keeps the time it was first kept.
pub async fn set_last_error(
    pool: &SqlitePool,
    channel: &str,
    account_id: &str,
    error: Option<&str>,
) -> Result<bool> {
    let done = sqlx::query(
        "UPDATE channel_accounts SET last_error = ?3, \
         last_error_at = CASE WHEN ?3 IS NULL THEN NULL \
         ELSE strftime('%Y-%m-%dT%H:%M:%fZ', 'now') END \
         WHERE channel = ?1 AND account_id = ?2 AND last_error IS NOT ?3",
    )
    .bind(channel)
    .bind(account_id)
    .bind(error)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() > 0)
}

async fn changed(
    pool: &SqlitePool,
    channel: &str,
    account_id: &str,
    rows: u64,
) -> Result<ChannelAccount> {
    let now = find(pool, channel, account_id)
        .await?
        .ok_or(DbError::NotFound)?;
    if rows == 0 {
        return Err(DbError::Conflict(
            "channel_accounts.revision: the account changed since it was read",
        ));
    }
    Ok(now)
}

/// Remove account `account_id` of `channel` and `leftovers`, in one
/// transaction: the ciphertexts of the credentials removed. Not found when
/// it is not kept, and then nothing is removed.
pub async fn delete(
    pool: &SqlitePool,
    channel: &str,
    account_id: &str,
    leftovers: Leftovers<'_>,
) -> Result<Vec<Vec<u8>>> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let done = sqlx::query("DELETE FROM channel_accounts WHERE channel = ?1 AND account_id = ?2")
        .bind(channel)
        .bind(account_id)
        .execute(&mut *tx)
        .await?;
    if done.rows_affected() == 0 {
        return Err(DbError::NotFound);
    }
    let removed = clear(&mut tx, channel, account_id, leftovers).await?;
    tx.commit().await?;
    Ok(removed)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;
    use crate::connect_in_memory;
    use crate::repo::credentials::{CredentialScope, NewCredential};

    fn fields(agent_id: Option<AgentId>) -> AccountFields {
        AccountFields {
            agent_id,
            dm_policy: "allowlist".into(),
            allow_from: vec!["tg:1".into()],
            group_policy: "off".into(),
            allow_groups: Vec::new(),
            admins: vec!["tg:1".into()],
            bot_username: Some("acme_bot".into()),
            settings: serde_json::json!({"domain": "feishu", "app_id": "cli_1"}),
            paused: false,
        }
    }

    async fn agent(pool: &SqlitePool) -> AgentId {
        let owner = crate::repo::users::of_any_release(pool).await;
        crate::repo::agents::create(
            pool,
            crate::repo::agents::NewAgent {
                owner_id: owner,
                team_id: None,
                name: "bound",
                config: serde_json::json!({}),
            },
        )
        .await
        .expect("agent")
        .id
    }

    const OWNER: &str = "the-gateway-s-user";

    fn handles(channel: &str, id: &str) -> Vec<(String, String)> {
        vec![(format!("channel:{channel}"), id.to_string())]
    }

    const SECRETS: &str = "channel-app:telegram";

    fn leftovers(handles: &[(String, String)], access: bool) -> Leftovers<'_> {
        Leftovers {
            owner: OWNER,
            credentials: handles,
            secrets: Some(SECRETS),
            access,
        }
    }

    fn credential<'a>(provider: &'a str, name: &'a str, key: &'a [u8]) -> NewCredential<'a> {
        NewCredential {
            scope: CredentialScope::User,
            scope_id: OWNER,
            provider,
            name: Some(name),
            api_key_ciphertext: key,
            priority: 0,
            limits: serde_json::json!({}),
        }
    }

    async fn keep(
        pool: &SqlitePool,
        channel: &str,
        id: &str,
        fields: &AccountFields,
    ) -> Result<ChannelAccount> {
        let handles = handles(channel, id);
        let provider = format!("channel:{channel}");
        create(
            pool,
            channel,
            id,
            fields,
            leftovers(&handles, true),
            &credential(&provider, id, b"token"),
        )
        .await
        .map(|(made, _)| made)
    }

    async fn remove(pool: &SqlitePool, channel: &str, id: &str) -> Result<Vec<Vec<u8>>> {
        delete(pool, channel, id, leftovers(&handles(channel, id), true)).await
    }

    async fn kept_credentials(pool: &SqlitePool) -> Vec<(String, String, Vec<u8>)> {
        sqlx::query_as("SELECT provider, name, api_key FROM credentials ORDER BY provider")
            .fetch_all(pool)
            .await
            .expect("credentials")
    }

    async fn let_in(pool: &SqlitePool, channel: &str, id: &str) -> i64 {
        let mut n = 0;
        for table in ACCESS_TABLES {
            let (count,): (i64,) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
                "SELECT COUNT(*) FROM {table} WHERE channel = ?1 AND account_id = ?2"
            )))
            .bind(channel)
            .bind(id)
            .fetch_one(pool)
            .await
            .expect("count");
            n += count;
        }
        n
    }

    /// One row in each of [`ACCESS_TABLES`] for `channel` / `id`.
    async fn note_access(pool: &SqlitePool, channel: &str, id: &str) {
        crate::repo::channel_access::create_invite(pool, channel, id, chrono::Duration::hours(1))
            .await
            .expect("invite");
        for sql in [
            "INSERT INTO channel_allowlist (channel, account_id, sender_id) VALUES (?1, ?2, 's1')",
            "INSERT INTO channel_groups (channel, account_id, group_id, source) \
             VALUES (?1, ?2, 'g1', 'owner')",
            "INSERT INTO channel_group_parents (channel, account_id, child_id, parent_id, \
             parent_kind) VALUES (?1, ?2, 't1', 'g1', 'group')",
            "INSERT INTO channel_refusals (channel, account_id, sender_id, first_at, last_at) \
             VALUES (?1, ?2, 's2', '2026-12-24T00:00:00.000Z', '2026-12-24T00:00:00.000Z')",
            "INSERT INTO channel_sender_aliases (channel, account_id, alias, sender_id) \
             VALUES (?1, ?2, 'old', 's1')",
        ] {
            sqlx::query(sql)
                .bind(channel)
                .bind(id)
                .execute(pool)
                .await
                .expect(sql);
        }
        assert_eq!(let_in(pool, channel, id).await, 6);
    }

    #[tokio::test]
    async fn an_account_made_again_inherits_nothing_of_the_one_removed() {
        let pool = connect_in_memory().await.expect("db");
        keep(&pool, "telegram", "bot", &fields(None))
            .await
            .expect("create");
        note_access(&pool, "telegram", "bot").await;
        for (name, key) in [
            ("bot.bot_token", b"old-bot".as_slice()),
            // A field a later version knows.
            ("bot.webhook_secret", b"later"),
        ] {
            crate::repo::credentials::create(&pool, credential(SECRETS, name, key))
                .await
                .expect("secret");
        }
        // Another account's are left alone, its name matched by `_` or
        // not.
        note_access(&pool, "telegram", "other").await;
        for name in ["box.bot_token", "bot-eu.bot_token", "botx.bot_token"] {
            crate::repo::credentials::create(&pool, credential(SECRETS, name, b"other"))
                .await
                .expect("secret");
        }

        let removed = remove(&pool, "telegram", "bot").await.expect("delete");
        assert_eq!(removed.len(), 3, "its token and its secrets");
        assert_eq!(let_in(&pool, "telegram", "bot").await, 0);
        assert_eq!(kept_credentials(&pool).await.len(), 3);
        assert_eq!(let_in(&pool, "telegram", "other").await, 6);
        sqlx::query("DELETE FROM credentials")
            .execute(&pool)
            .await
            .expect("clear");
        keep(&pool, "telegram", "b_t", &fields(None))
            .await
            .expect("create");
        crate::repo::credentials::create(&pool, credential(SECRETS, "bxt.bot_token", b"other"))
            .await
            .expect("secret");
        remove(&pool, "telegram", "b_t").await.expect("delete");
        assert_eq!(
            kept_credentials(&pool).await,
            [(
                SECRETS.to_string(),
                "bxt.bot_token".to_string(),
                b"other".to_vec()
            )],
            "`_` in an id matches no other character"
        );
        sqlx::query("DELETE FROM credentials")
            .execute(&pool)
            .await
            .expect("clear");

        // What was left behind some other way goes when one is made again.
        note_access(&pool, "telegram", "bot").await;
        crate::repo::credentials::create(
            &pool,
            credential("channel-app:telegram", "bot.bot_token", b"old-bot"),
        )
        .await
        .expect("secret");
        let handles = handles("telegram", "bot");
        let (_, removed) = create(
            &pool,
            "telegram",
            "bot",
            &fields(None),
            leftovers(&handles, true),
            &credential("channel:telegram", "bot", b"new-token"),
        )
        .await
        .expect("create");
        assert_eq!(removed, [b"old-bot".to_vec()]);
        assert_eq!(let_in(&pool, "telegram", "bot").await, 0);
        assert_eq!(
            kept_credentials(&pool).await,
            [(
                "channel:telegram".to_string(),
                "bot".to_string(),
                b"new-token".to_vec()
            )]
        );

        // Made where it is kept already, nothing of it is touched.
        note_access(&pool, "telegram", "bot").await;
        assert!(matches!(
            keep(&pool, "telegram", "bot", &fields(None)).await,
            Err(DbError::Conflict(_))
        ));
        assert_eq!(let_in(&pool, "telegram", "bot").await, 6);
        assert_eq!(kept_credentials(&pool).await.len(), 1);

        // While config.toml has the account too, who was let in stays.
        delete(&pool, "telegram", "bot", leftovers(&handles, false))
            .await
            .expect("delete");
        assert_eq!(let_in(&pool, "telegram", "bot").await, 6);
        assert!(kept_credentials(&pool).await.is_empty());
    }

    #[tokio::test]
    async fn an_account_round_trips_and_changes_by_revision() {
        let pool = connect_in_memory().await.expect("db");
        let agent = agent(&pool).await;
        let made = keep(&pool, "lark", "sales", &fields(Some(agent)))
            .await
            .expect("create");
        assert_eq!(made.fields, fields(Some(agent)));
        assert_eq!((made.revision, made.token_revision), (1, 1));
        assert!(matches!(
            keep(&pool, "lark", "sales", &fields(None)).await,
            Err(DbError::Conflict(_))
        ));

        let mut paused = made.fields.clone();
        paused.paused = true;
        let now = update(&pool, "lark", "sales", 1, &paused)
            .await
            .expect("update");
        assert!(now.fields.paused);
        assert_eq!(now.revision, 2);
        assert!(
            matches!(
                update(&pool, "lark", "sales", 1, &made.fields).await,
                Err(DbError::Conflict(_))
            ),
            "a change from what was read before another is refused"
        );
        assert!(matches!(
            update(&pool, "lark", "gone", 1, &made.fields).await,
            Err(DbError::NotFound)
        ));

        let (rotated, was) = set_credential(
            &pool,
            "lark",
            "sales",
            true,
            &credential("channel:lark", "sales", b"new-token"),
        )
        .await
        .expect("token");
        assert_eq!((rotated.revision, rotated.token_revision), (3, 2));
        assert_eq!(was.as_deref(), Some(b"token".as_slice()));
        let (set, was) = set_credential(
            &pool,
            "lark",
            "sales",
            false,
            &credential("channel-app:lark", "sales.app_secret", b"secret"),
        )
        .await
        .expect("secret");
        assert_eq!((set.revision, set.token_revision), (4, 2));
        assert_eq!(was, None);
        assert!(matches!(
            set_credential(
                &pool,
                "lark",
                "gone",
                true,
                &credential("channel:lark", "gone", b"never"),
            )
            .await,
            Err(DbError::NotFound)
        ));
        let mut kept: Vec<(String, String, Vec<u8>)> = kept_credentials(&pool).await;
        kept.sort();
        assert_eq!(
            kept,
            [
                (
                    "channel-app:lark".to_string(),
                    "sales.app_secret".to_string(),
                    b"secret".to_vec()
                ),
                (
                    "channel:lark".to_string(),
                    "sales".to_string(),
                    b"new-token".to_vec()
                ),
            ],
            "the account not kept, its credential is not made"
        );

        assert_eq!(list(&pool).await.expect("list").len(), 1);
        remove(&pool, "lark", "sales").await.expect("delete");
        assert!(matches!(
            remove(&pool, "lark", "sales").await,
            Err(DbError::NotFound)
        ));
        assert!(list(&pool).await.expect("list").is_empty());
    }

    #[tokio::test]
    async fn the_last_error_is_kept_and_cleared_without_a_revision() {
        let pool = connect_in_memory().await.expect("db");
        let made = keep(&pool, "lark", "sales", &fields(None))
            .await
            .expect("create");
        assert_eq!((made.last_error, made.last_error_at), (None, None));
        assert!(
            set_last_error(&pool, "lark", "sales", Some("auth_failed: bad secret"))
                .await
                .expect("set")
        );
        let failed = find(&pool, "lark", "sales").await.unwrap().unwrap();
        assert_eq!(
            failed.last_error.as_deref(),
            Some("auth_failed: bad secret")
        );
        let at = failed.last_error_at.expect("when");
        assert_eq!(
            (failed.revision, failed.updated_at),
            (made.revision, made.updated_at),
            "not a change the operator made"
        );
        assert!(
            !set_last_error(&pool, "lark", "sales", Some("auth_failed: bad secret"))
                .await
                .expect("again")
        );
        assert_eq!(
            find(&pool, "lark", "sales")
                .await
                .unwrap()
                .unwrap()
                .last_error_at,
            Some(at),
            "the same error keeps its time"
        );
        assert!(
            set_last_error(&pool, "lark", "sales", None)
                .await
                .expect("clear")
        );
        let cleared = find(&pool, "lark", "sales").await.unwrap().unwrap();
        assert_eq!((cleared.last_error, cleared.last_error_at), (None, None));
        assert!(
            !set_last_error(&pool, "lark", "sales", None)
                .await
                .expect("clear again")
        );
        assert!(
            !set_last_error(&pool, "lark", "gone", Some("x"))
                .await
                .expect("not kept")
        );
    }

    #[tokio::test]
    async fn an_agent_removed_unbinds_its_accounts() {
        let pool = connect_in_memory().await.expect("db");
        let agent = agent(&pool).await;
        keep(&pool, "telegram", "bot", &fields(Some(agent)))
            .await
            .expect("create");
        crate::repo::agents::delete(&pool, agent)
            .await
            .expect("delete agent");
        let kept = find(&pool, "telegram", "bot")
            .await
            .expect("find")
            .expect("kept");
        assert_eq!(kept.fields.agent_id, None);
    }

    #[tokio::test]
    async fn the_migration_drops_the_unused_bindings_table() {
        let pool = connect_in_memory().await.expect("db");
        let tables: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'table' \
             AND name IN ('channel_bindings', 'channel_accounts')",
        )
        .fetch_all(&pool)
        .await
        .expect("tables");
        assert_eq!(tables, ["channel_accounts"]);
    }
}
