//! Daily background pass that ages out expired memory rows.
//!
//! From the user's seat: facts the agent learned about you 90 days ago
//! that you haven't reinforced shouldn't keep dominating the agent's
//! "recent events" view. The aging pass marks those rows `archived_at`
//! so they drop out of context build, but never DELETEs (the dashboard
//! still shows them as audit trail). Identity and preference rows have
//! no TTL and are immune.
//!
//! Cadence: every 24 hours (with an early first run 5 minutes after
//! startup so a freshly-reopened workspace gets housekept right away
//! rather than waiting a full day).
//!
//! At start-up, before the first pass, the keys saved before 0.4.1 that
//! have a part `.` or `..` between slashes, which are refused now, are
//! given one without it ([`mend_keys`]).

use std::time::Duration;

use sqlx::SqlitePool;
use tokio::time::{MissedTickBehavior, sleep};
use tracing::{debug, info, warn};

use lanting_db::agent::memory;

/// Tick cadence for the aging pass.
pub const TICK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
/// Initial delay so the first pass runs shortly after startup, not 24h
/// later. Keeps freshly-reopened workspaces tidy.
pub const FIRST_TICK_DELAY: Duration = Duration::from_secs(5 * 60);

/// Run forever. Spawn this as a tokio task in the runtime's startup
/// alongside the agent socket / writer / reader loops.
pub async fn run(pool: SqlitePool) {
    info!(
        first_run_in_s = FIRST_TICK_DELAY.as_secs(),
        cadence_s = TICK_INTERVAL.as_secs(),
        "memory aging pass scheduled"
    );
    sleep(FIRST_TICK_DELAY).await;
    tick_once(&pool).await;

    let mut interval = tokio::time::interval(TICK_INTERVAL);
    interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
    interval.tick().await; // skip the immediate fire (already ticked above).
    loop {
        interval.tick().await;
        tick_once(&pool).await;
    }
}

/// Rename each active entry whose key [`lanting_proto::check_memory_key`]
/// refuses for a part `.` or `..` between slashes (saved before 0.4.1):
/// the dashboard can read and forget it, but not edit it, an agent cannot
/// update it and Dreaming skips it. Its history goes along. One that
/// cannot be renamed, as its key without those parts is taken or is no
/// key either, is logged with what to do instead. Renamed once, a key is
/// not refused any more, so a second start changes nothing.
pub async fn mend_keys(pool: &SqlitePool) {
    let keys = match memory::active_keys(pool).await {
        Ok(keys) => keys,
        Err(e) => {
            warn!(error = %e, "memory keys: could not list them");
            return;
        }
    };
    for key in keys {
        if lanting_proto::check_memory_key(&key).is_ok() {
            continue;
        }
        let to = mended(&key);
        let renamed = match &to {
            Some(to) => memory::rename_key(pool, &key, to).await,
            None => Ok(false),
        };
        match (renamed, to) {
            (Ok(true), Some(to)) => info!(
                from = %key,
                to = %to,
                "memory key renamed: it had a part . or .. between slashes"
            ),
            (Ok(_), to) => warn!(
                key = %key,
                taken = ?to,
                "a memory key that is refused now: the dashboard cannot edit it, the agent \
                 cannot update it and Dreaming skips it; read it on the dashboard, save it again \
                 under another key, then forget this one"
            ),
            (Err(e), _) => warn!(key = %key, error = %e, "memory key: could not rename it"),
        }
    }
}

/// `key` without its parts between slashes that are `.` or `..`, when that
/// is a key the agent may save.
fn mended(key: &str) -> Option<String> {
    let parts: Vec<&str> = key
        .split('/')
        .filter(|p| !matches!(*p, "." | ".."))
        .collect();
    let to = parts.join("/");
    lanting_proto::check_memory_key(&to).is_ok().then_some(to)
}

async fn tick_once(pool: &SqlitePool) {
    match memory::age_expired(pool).await {
        Ok(0) => debug!("memory aging: nothing to archive"),
        Ok(n) => info!(archived = n, "memory aging: archived expired rows"),
        Err(e) => warn!(error = %e, "memory aging pass failed"),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;
    use lanting_db::agent::connect_in_memory;
    use lanting_db::agent::memory::{Kind, NewEntry, Source};

    async fn save(pool: &SqlitePool, key: &str, value: &str) {
        memory::remember(
            pool,
            NewEntry {
                key,
                value,
                kind: Kind::Preference,
                source: Source::UserTold,
                ttl_days: None,
                visibility: lanting_db::agent::memory::VisibilityRule::Keep,
            },
        )
        .await
        .expect("remember");
    }

    #[tokio::test]
    async fn keys_with_dot_parts_are_renamed_once_where_they_can_be() {
        let pool = connect_in_memory().await.expect("agent db");
        // Saved before such keys were refused, and replaced once: the
        // replaced value is its history.
        save(&pool, "notes/./tea", "green").await;
        save(&pool, "notes/./tea", "black").await;
        save(&pool, "x/../y", "taken").await;
        save(&pool, "x/y", "there").await;
        save(&pool, "..", "nothing left").await;
        save(&pool, "v1.2/a..b", "fine").await;
        let keys = || async {
            let mut keys: Vec<String> = sqlx::query_scalar("SELECT key FROM memory")
                .fetch_all(&pool)
                .await
                .expect("keys");
            keys.sort();
            keys
        };
        mend_keys(&pool).await;
        let after = keys().await;
        assert_eq!(
            memory::get(&pool, "notes/tea")
                .await
                .unwrap()
                .unwrap()
                .value,
            "black"
        );
        let history = memory::list_archived_for_key(&pool, "notes/tea")
            .await
            .unwrap();
        assert_eq!(history.len(), 1, "{after:?}");
        assert_eq!(history[0].value, "green");
        assert!(
            !after.iter().any(|k| k.starts_with("notes/./")),
            "{after:?}"
        );
        assert!(
            memory::get(&pool, "x/../y").await.unwrap().is_some(),
            "x/y is taken"
        );
        assert_eq!(
            memory::get(&pool, "x/y").await.unwrap().unwrap().value,
            "there"
        );
        assert!(
            memory::get(&pool, "..").await.unwrap().is_some(),
            "no key without them"
        );
        assert!(memory::get(&pool, "v1.2/a..b").await.unwrap().is_some());
        mend_keys(&pool).await;
        assert_eq!(keys().await, after, "once");
    }

    #[test]
    fn a_key_is_mended_by_leaving_its_dot_parts_out() {
        assert_eq!(mended("a/./b").as_deref(), Some("a/b"));
        assert_eq!(mended("../../agent").as_deref(), Some("agent"));
        assert_eq!(mended("a/..").as_deref(), Some("a"));
        assert_eq!(mended("./.."), None);
        assert_eq!(mended("..."), None);
    }

    #[tokio::test]
    async fn tick_once_archives_expired() {
        let pool = connect_in_memory().await.expect("agent db");
        memory::remember(
            &pool,
            NewEntry {
                key: "e_old",
                value: "old",
                kind: Kind::Event,
                source: Source::AgentInferred,
                ttl_days: Some(1),
                visibility: lanting_db::agent::memory::VisibilityRule::Keep,
            },
        )
        .await
        .expect("remember");
        // Backdate so it's already past TTL.
        sqlx::query(
            "UPDATE memory \
             SET updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-2 days') \
             WHERE key = ?1",
        )
        .bind("e_old")
        .execute(&pool)
        .await
        .expect("backdate");

        tick_once(&pool).await;

        // memory::get filters archived_at IS NULL, so a successful
        // archive yields None here — verify by direct count instead.
        assert!(
            memory::get(&pool, "e_old").await.expect("get").is_none(),
            "row should no longer surface as active after aging"
        );
        let archived: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM memory WHERE archived_at IS NOT NULL AND key LIKE 'e_old%'",
        )
        .fetch_one(&pool)
        .await
        .expect("count");
        assert_eq!(archived, 1, "tick should have archived the expired event");
    }
}
