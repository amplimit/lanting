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

/// Keep account `account_id` of `channel`; a conflict when there is one.
pub async fn create(
    pool: &SqlitePool,
    channel: &str,
    account_id: &str,
    fields: &AccountFields,
) -> Result<ChannelAccount> {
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
    .execute(pool)
    .await?;
    if done.rows_affected() == 0 {
        return Err(DbError::Conflict("channel_accounts (channel, account_id)"));
    }
    find(pool, channel, account_id)
        .await?
        .ok_or(DbError::NotFound)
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

/// Note a change made elsewhere (one of its secrets set), and with `token`
/// a new adapter token, which ends the session the old one let in.
pub async fn bump(
    pool: &SqlitePool,
    channel: &str,
    account_id: &str,
    token: bool,
) -> Result<ChannelAccount> {
    let done = sqlx::query(
        "UPDATE channel_accounts SET revision = revision + 1, \
         token_revision = token_revision + ?3, \
         updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') \
         WHERE channel = ?1 AND account_id = ?2",
    )
    .bind(channel)
    .bind(account_id)
    .bind(i64::from(token))
    .execute(pool)
    .await?;
    changed(pool, channel, account_id, done.rows_affected()).await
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

pub async fn delete(pool: &SqlitePool, channel: &str, account_id: &str) -> Result<()> {
    let done = sqlx::query("DELETE FROM channel_accounts WHERE channel = ?1 AND account_id = ?2")
        .bind(channel)
        .bind(account_id)
        .execute(pool)
        .await?;
    if done.rows_affected() == 0 {
        return Err(DbError::NotFound);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;
    use crate::connect_in_memory;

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

    #[tokio::test]
    async fn an_account_round_trips_and_changes_by_revision() {
        let pool = connect_in_memory().await.expect("db");
        let agent = agent(&pool).await;
        let made = create(&pool, "lark", "sales", &fields(Some(agent)))
            .await
            .expect("create");
        assert_eq!(made.fields, fields(Some(agent)));
        assert_eq!((made.revision, made.token_revision), (1, 1));
        assert!(matches!(
            create(&pool, "lark", "sales", &fields(None)).await,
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

        let rotated = bump(&pool, "lark", "sales", true).await.expect("bump");
        assert_eq!((rotated.revision, rotated.token_revision), (3, 2));
        let set = bump(&pool, "lark", "sales", false).await.expect("bump");
        assert_eq!((set.revision, set.token_revision), (4, 2));

        assert_eq!(list(&pool).await.expect("list").len(), 1);
        delete(&pool, "lark", "sales").await.expect("delete");
        assert!(matches!(
            delete(&pool, "lark", "sales").await,
            Err(DbError::NotFound)
        ));
        assert!(list(&pool).await.expect("list").is_empty());
    }

    #[tokio::test]
    async fn an_agent_removed_unbinds_its_accounts() {
        let pool = connect_in_memory().await.expect("db");
        let agent = agent(&pool).await;
        create(&pool, "telegram", "bot", &fields(Some(agent)))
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
