//! Per-account router for the `/api/v1/channel` WS endpoint.
//!
//! Each open external-channel WebSocket holds one entry keyed by
//! `(channel, account_id)`. When the gateway needs to deliver an
//! agent's outbound to a specific user via that adapter, it pushes a
//! `ChannelFrame::Outbound` onto the per-account mpsc; the WS
//! handler's outbound task drains the mpsc and writes to the socket.
//!
//! Conceptually parallel to [`crate::webchat::WebChatRouter`] but
//! keyed differently:
//! - `WebChatRouter`: HashMap<SessionId UUID, …> — one entry per open
//!   browser tab; webchat is loopback and the dashboard establishes
//!   one session per (user, agent) pair.
//! - `ChannelRouter`: HashMap<(channel, account_id), …> — one entry
//!   per adapter daemon, channel, account triple. An adapter handles
//!   ALL users of one bot identity, so the routing key is the bot
//!   identity (account), not a per-user session.
//!
//! Replay buffer: per-account in-memory ring of the most
//! recent outbound frames within a sliding 5-minute window. Adapters
//! reconnect with `Resume{since_seq}`; the gateway replays buffered
//! frames whose seq > since_seq. The seq counter is monotonic per
//! account across reconnects so `since_seq` actually identifies a
//! point in the stream, and starts from the time an account is first seen
//! (in microseconds), so it is past every seq a gateway that ran before
//! gave: an adapter that kept its last seq across a gateway restart does
//! not take new frames for ones it had. Replies are kept for an account
//! before any adapter connected too (after a gateway restart, until the
//! adapter is back). Overflow (more than [`REPLAY_MAX_FRAMES`] in the
//! window) drops the oldest entry with a warn log; agents do not block on
//! adapter availability. All of it is kept only for an account configured
//! now, under the `adapter_token_ref` it has now (issue #519).

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use lanting_proto::channel::{
    ChannelFrame, ChannelMessageContent, ChannelOutbound, ChannelSettings, ChannelState,
    ChannelWriting,
};
use secrecy::{ExposeSecret as _, SecretString};
use thiserror::Error;
use tokio::sync::{Mutex, mpsc};
use tracing::{info, warn};

use crate::config::{ChannelAccount, ChannelBindingConfig, ChannelEntry, DmPolicy, GatewayConfig};

/// Sliding window for the per-account replay buffer.
const REPLAY_WINDOW: Duration = Duration::from_secs(300);

/// Hard cap on buffered frames per account, regardless of window.
/// Bounds memory under a sustained high-rate outbound from one agent
/// while the adapter is unable to keep up; oldest is dropped with a
/// warn log on overflow. 1024 frames is roughly two messages per
/// second for the full 5-minute window — well above conversational
/// rates and below any plausible memory concern.
const REPLAY_MAX_FRAMES: usize = 1024;

/// Composite key identifying one (channel, account) routing slot.
/// Two distinct adapters serving the same channel under different
/// account_ids hold separate entries; reconnects of the same adapter
/// with the same account_id replace the old entry (the `register`
/// contract).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AccountKey {
    pub channel: String,
    pub account_id: String,
}

impl AccountKey {
    #[must_use]
    pub fn new(channel: impl Into<String>, account_id: impl Into<String>) -> Self {
        Self {
            channel: channel.into(),
            account_id: account_id.into(),
        }
    }
}

/// The adapters' sessions and what is kept for each account, and the
/// channel accounts and `[[bindings]]` the gateway runs with. State is kept
/// only for an account the tables configure, under the adapter token they
/// give it: a reload that drops the account or gives it another one lets go
/// of it, and closes its session (issue #519).
#[derive(Debug, Clone)]
pub struct ChannelRouter {
    inner: Arc<Mutex<HashMap<AccountKey, AccountState>>>,
    tables: Arc<ArcSwap<ChannelTables>>,
    /// What the tables are joined from, one source changed at a time, each
    /// change against the tables it replaces.
    sources: Arc<std::sync::Mutex<Sources>>,
    /// Held by whoever changes the chat apps the gateway keeps, from
    /// writing them to applying them, so a change read before another is
    /// never applied after it.
    dashboard_changes: Arc<Mutex<()>>,
    /// Told whenever the tables change: the gateway then runs the adapters
    /// of the chat apps it keeps as they say ([`crate::channel_units`]).
    changed: Arc<tokio::sync::Notify>,
    /// For tests: held, writes waiting in [`Self::wait_to_write`] wait for
    /// it too ([`Self::hold_writes`]).
    #[cfg(test)]
    writes_held: Arc<Mutex<()>>,
}

/// The two sources of the tables: config.toml's accounts and bindings, and
/// the chat apps kept in the database (issue #519). Each is kept as it was
/// last read, so reading one again never drops the other's.
#[derive(Debug, Default)]
struct Sources {
    config: ChannelTables,
    dashboard: Vec<DashboardAccount>,
}

/// What lets an account's adapter in: the credential its `adapter_token_ref`
/// names, and, for a chat app kept by the gateway, which of the tokens the
/// gateway gave it under that name (0 for config.toml's accounts). A token
/// given anew under the same name ends the session the old one let in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdapterToken<'a> {
    pub reference: &'a str,
    pub revision: u64,
}

impl<'a> From<&'a str> for AdapterToken<'a> {
    fn from(reference: &'a str) -> Self {
        Self {
            reference,
            revision: 0,
        }
    }
}

#[derive(Debug)]
struct AccountState {
    /// The `adapter_token_ref` the account had when this was made: what is
    /// kept is for the bot that token lets in, and its session was let in
    /// by it.
    token_ref: String,
    /// And the revision of that token ([`AdapterToken::revision`]).
    token_revision: u64,
    /// `Some` while an adapter daemon holds the WS; `None` between
    /// disconnect and reconnect. Replay-buffer state survives the gap.
    tx: Option<mpsc::Sender<ChannelFrame>>,
    /// Gateway-side monotonic seq for outbound frames to this account
    /// (adapters track the last seq they acked and use it
    /// in `Resume` after reconnect). Never resets — that's the whole
    /// point of `Resume{since_seq}`.
    next_seq: u64,
    /// Sliding 5-minute window of recently-delivered outbound frames
    /// for replay on reconnect. Oldest-first; aged + capacity-trimmed
    /// on every mutation.
    replay: VecDeque<ReplayEntry>,
    /// The sender a `Resume` replay is going through. While it is `tx`,
    /// deliveries are only buffered and the replay sends them when it
    /// catches up, so a long replay cannot fill the queue and look like a
    /// stall. A replay by a superseded connection never matches.
    replaying: Option<mpsc::Sender<ChannelFrame>>,
    /// Per group id, whether the bot sees every message there, as its
    /// adapter last said with a message from it.
    sees_all: HashMap<String, bool>,
    /// Per group id, which messages to the bot reach it there, as its
    /// adapter last said (issue #352).
    reaches: HashMap<String, Vec<lanting_proto::channel::ChannelReach>>,
    /// The adapter holding `tx` shows replies as they are written (issue
    /// #325): it asked for [`ChannelFrame::Writing`] on the upgrade.
    writing: bool,
    /// Groups kept in the DB as used while the account was open, so each
    /// is written once, not on every message.
    open_groups: std::collections::HashSet<String>,
    /// The adapter holding `tx` runs in managed mode (issue #519): it is
    /// sent the chat app's settings.
    managed: Option<Managed>,
    /// What the adapter holding `tx` last said of its side of the platform
    /// (issue #519), its error as it said it (cut at
    /// [`MAX_STATUS_ERROR_BYTES`]).
    status: Option<(ChannelState, Option<String>)>,
    /// The last of those that sets or clears the chat app's last error,
    /// not written yet ([`ChannelRouter::status_to_write`]): kept when the
    /// session ends, so it is written still.
    unwritten: Option<Unwritten>,
    /// A write of `unwritten` is waiting for [`STATUS_WRITE_EVERY`] to
    /// pass: kept across sessions, as the wait is.
    write_waiting: bool,
    /// When the account's last error was last written from a status: kept
    /// across sessions.
    status_written: Option<tokio::time::Instant>,
}

/// What a session said that sets or clears the chat app's last error, not
/// written yet, with every secret the session had been sent.
#[derive(Debug)]
struct Unwritten {
    status: (ChannelState, Option<String>),
    said: SentSecrets,
}

/// Every secret a session was sent, shared with what it said, not copied.
pub type SentSecrets = Arc<Vec<SecretString>>;

/// A session in managed mode (issue #519).
#[derive(Debug, Clone)]
struct Managed {
    /// Why its secrets are left out, when they are: its connection is
    /// neither loopback nor TLS.
    withheld: Option<String>,
    /// The latest revision of the settings read for it, sent or not: none
    /// read before goes after it.
    read: u64,
    /// The revision of the settings last sent, and what they said
    /// ([`settings_digest`]).
    sent: (u64, Vec<u8>),
    /// Every secret it was sent, to keep out of what it says: secrets
    /// changed since are still the ones it may echo.
    said: SentSecrets,
}

impl Managed {
    fn sent_secrets(&mut self, secrets: impl IntoIterator<Item = String>) {
        let mut new: Vec<SecretString> = Vec::new();
        for secret in secrets {
            let known = |s: &SecretString| s.expose_secret() == secret.as_str();
            if !secret.is_empty() && !self.said.iter().any(known) && !new.iter().any(known) {
                new.push(SecretString::from(secret));
            }
        }
        if new.is_empty() {
            return;
        }
        // What a status not written yet holds of them stays as it is.
        let mut said = Arc::try_unwrap(std::mem::take(&mut self.said)).unwrap_or_else(|shared| {
            shared
                .iter()
                .map(|s| SecretString::from(s.expose_secret().to_owned()))
                .collect()
        });
        said.extend(new);
        let over = said.len().saturating_sub(SECRETS_KEPT);
        self.said = Arc::new(said.into_iter().skip(over).collect());
    }
}

/// Secrets sent to a session that the router keeps at most, the oldest let
/// go past that.
const SECRETS_KEPT: usize = 64;

/// Bytes of an adapter's error read at most; the rest is dropped before it
/// is compared or kept.
pub const MAX_STATUS_ERROR_BYTES: usize = 4096;

/// How often, at most, a chat app's last error is written from what its
/// adapter says.
pub const STATUS_WRITE_EVERY: Duration = Duration::from_secs(1);

/// What [`ChannelRouter::note_status`] made of a status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusNoted {
    /// Nothing: the session no longer holds the account, the status is of
    /// settings older than those last sent, or it says what it said last.
    Unchanged,
    /// Shown; the chat app's last error stays.
    Shown,
    /// Shown; write the last error now ([`ChannelRouter::status_to_write`]).
    Write,
    /// Shown; write the last error once this has passed.
    WriteAfter(Duration),
}

/// What a session of an account is now (issue #519), for the chat apps'
/// page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionView {
    pub managed: bool,
    pub withheld: Option<String>,
    pub state: Option<ChannelState>,
}

/// What `settings` say, to tell settings that changed from those sent
/// again at a later revision: a digest, so the secrets are not kept.
#[must_use]
pub fn settings_digest(settings: &ChannelSettings) -> Vec<u8> {
    use sha2::Digest as _;
    let said = serde_json::to_vec(&(&settings.settings, &settings.secrets, &settings.withheld))
        .unwrap_or_default();
    sha2::Sha256::digest(said).to_vec()
}

#[derive(Debug, Clone)]
struct ReplayEntry {
    seq: u64,
    frame: ChannelFrame,
    inserted_at: Instant,
}

/// Groups whose `sees_all` an account keeps at most.
const GROUPS_KNOWN: usize = 1000;

/// Keep `value` for `group` in `known`, or forget it when `None`; at most
/// `GROUPS_KNOWN` groups, one let go for a new one past that.
fn keep_known<T>(known: &mut HashMap<String, T>, group: &str, value: Option<T>) {
    let Some(value) = value else {
        known.remove(group);
        return;
    };
    if known.len() >= GROUPS_KNOWN && !known.contains_key(group) {
        if let Some(any) = known.keys().next().cloned() {
            known.remove(&any);
        }
    }
    known.insert(group.to_string(), value);
}

/// The first seq of an account: microseconds since the epoch, past the
/// seqs of a gateway that ran before (unless it gave more than one frame
/// a microsecond, or the clock went back).
fn first_seq() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(1, |d| u64::try_from(d.as_micros()).unwrap_or(u64::MAX / 2))
        .max(1)
}

impl AccountState {
    fn new(token: AdapterToken<'_>) -> Self {
        Self {
            token_ref: token.reference.to_string(),
            token_revision: token.revision,
            tx: None,
            next_seq: first_seq(),
            replay: VecDeque::new(),
            replaying: None,
            sees_all: HashMap::new(),
            reaches: HashMap::new(),
            writing: false,
            open_groups: std::collections::HashSet::new(),
            managed: None,
            status: None,
            unwritten: None,
            write_waiting: false,
            status_written: None,
        }
    }

    /// The session holding the account ends, or another takes it: what it
    /// was and said goes with it, but for what it said of the last error
    /// that is not written yet, which still is when its wait is over.
    fn session_ends(&mut self) {
        self.managed = None;
        self.status = None;
    }

    fn token(&self) -> AdapterToken<'_> {
        AdapterToken {
            reference: &self.token_ref,
            revision: self.token_revision,
        }
    }
}

/// `key`'s state, made for an account `tables` configure, afresh when what
/// was kept is for another adapter token; `None` for an account they do not
/// configure, for which nothing is kept.
fn state_for<'a>(
    map: &'a mut HashMap<AccountKey, AccountState>,
    tables: &ChannelTables,
    key: &AccountKey,
) -> Option<&'a mut AccountState> {
    let token = tables.token(key)?;
    let state = map
        .entry(key.clone())
        .or_insert_with(|| AccountState::new(token));
    if state.token() != token {
        *state = AccountState::new(token);
    }
    Some(state)
}

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum DeliverError {
    /// No adapter daemon is currently connected for this (channel,
    /// account) pair. The reply is kept in the replay buffer for its
    /// `Resume`; the caller (agent_socket
    /// outbound dispatch) should log. Agents do NOT block on adapter
    /// availability.
    #[error("no adapter connected for {0:?}")]
    NoSession(AccountKey),
    /// The mpsc sender was dropped between lookup and send — the WS
    /// closed concurrently. Treated like NoSession by the caller.
    #[error("adapter writer closed")]
    WriterClosed,
    /// The adapter's outbound queue is full: it is not reading. Its
    /// sender is dropped, which closes its WS; the frame stays in the
    /// replay buffer so the reconnecting adapter's `Resume` gets it.
    #[error("adapter for {0:?} is not reading its queue; disconnected it")]
    Stalled(AccountKey),
    /// The account is not configured (any more): nothing is kept for it.
    #[error("{0:?} is not a configured channel account")]
    NotConfigured(AccountKey),
}

impl ChannelRouter {
    /// A router running with `tables` as config.toml's, and no chat apps
    /// kept by the gateway yet.
    #[must_use]
    pub fn new(tables: ChannelTables) -> Self {
        let joined = join(&tables, &[]);
        Self {
            inner: Arc::default(),
            tables: Arc::new(ArcSwap::from_pointee(joined)),
            sources: Arc::new(std::sync::Mutex::new(Sources {
                config: tables,
                dashboard: Vec::new(),
            })),
            dashboard_changes: Arc::default(),
            changed: Arc::default(),
            #[cfg(test)]
            writes_held: Arc::default(),
        }
    }

    /// A router for `(channel, account_id)` accounts, each with the
    /// `adapter_token_ref` `secret:channel:<channel>:<account_id>`.
    #[cfg(test)]
    #[must_use]
    pub fn with_accounts(accounts: &[(&str, &str)]) -> Self {
        let mut tables = ChannelTables::default();
        for (channel, id) in accounts {
            tables
                .channels
                .entry((*channel).to_string())
                .or_default()
                .accounts
                .push(configured(id, &format!("secret:channel:{channel}:{id}")));
        }
        Self::new(tables)
    }

    /// The channel accounts and bindings the gateway runs with now. One
    /// operation reads them once and goes by what it read.
    #[must_use]
    pub fn tables(&self) -> Arc<ChannelTables> {
        self.tables.load_full()
    }

    /// Run with `config` as config.toml's accounts and bindings from now on,
    /// joined with the chat apps the gateway keeps: the tables now run with,
    /// or `None` when they are those already run with. What was kept for
    /// accounts they no longer let in goes at the next
    /// [`Self::close_ended`].
    #[must_use]
    pub fn swap(&self, config: ChannelTables) -> Option<Arc<ChannelTables>> {
        self.change(|sources| sources.config = config)
    }

    /// [`Self::swap`], with `accounts` as the chat apps the gateway keeps
    /// and config.toml's as they were.
    #[must_use]
    pub fn swap_dashboard(&self, accounts: Vec<DashboardAccount>) -> Option<Arc<ChannelTables>> {
        self.change(|sources| sources.dashboard = accounts)
    }

    fn change(&self, update: impl FnOnce(&mut Sources)) -> Option<Arc<ChannelTables>> {
        let mut sources = self
            .sources
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        update(&mut sources);
        let tables = join(&sources.config, &sources.dashboard);
        if **self.tables.load() == tables {
            return None;
        }
        let next = Arc::new(tables);
        self.tables.store(Arc::clone(&next));
        self.changed.notify_one();
        Some(next)
    }

    /// Told once for each change of the tables, or once for several made
    /// while no one waited.
    #[must_use]
    pub fn changes(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.changed)
    }

    /// config.toml's accounts and bindings, as the gateway runs with them,
    /// without the chat apps it keeps.
    #[must_use]
    pub fn config(&self) -> ChannelTables {
        self.sources
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .config
            .clone()
    }

    /// Held from writing a change to the chat apps the gateway keeps to
    /// applying it ([`Self::reload_dashboard`]).
    pub async fn changing(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.dashboard_changes.lock().await
    }

    /// Let go of what is kept for accounts the tables run with no longer
    /// configure, or give another adapter token, closing their sessions, so
    /// each adapter connects again and is let in by the accounts now
    /// configured, or refused. A session let in by the tables now is left
    /// alone. The accounts let go of.
    pub async fn close_ended(&self) -> Vec<AccountKey> {
        let mut map = self.inner.lock().await;
        let tables = self.tables.load();
        let mut ended = Vec::new();
        map.retain(|key, state| {
            let kept = tables.token(key) == Some(state.token());
            if !kept {
                if state.tx.is_some() {
                    info!(
                        channel = %key.channel,
                        account = %key.account_id,
                        "closed the session of a channel account that was dropped or given another \
                         adapter token"
                    );
                }
                ended.push(key.clone());
            }
            kept
        });
        ended
    }

    /// [`Self::swap`] to what `cfg` gives, then [`Self::close_ended`] and
    /// [`check`]. Whether it changed anything: tables already run with are
    /// neither applied nor checked again.
    pub async fn reload(&self, cfg: &GatewayConfig, db: &sqlx::SqlitePool) -> bool {
        let Some(tables) = self.swap(of_config(cfg)) else {
            return false;
        };
        self.applied(&tables, db).await;
        true
    }

    /// Read the chat apps the gateway keeps from `db` again and run with
    /// them ([`Self::swap_dashboard`]), then [`Self::close_ended`] and
    /// [`check`], as [`Self::reload`] does for config.toml. Whether it
    /// changed anything.
    ///
    /// # Errors
    ///
    /// The database could not be read; nothing changes.
    pub async fn reload_dashboard(
        &self,
        db: &sqlx::SqlitePool,
    ) -> Result<bool, lanting_db::DbError> {
        let accounts = dashboard_accounts(db).await?;
        let Some(tables) = self.swap_dashboard(accounts) else {
            return Ok(false);
        };
        self.applied(&tables, db).await;
        Ok(true)
    }

    async fn applied(&self, tables: &ChannelTables, db: &sqlx::SqlitePool) {
        let ended = self.close_ended().await;
        info!(
            bindings = tables.bindings.len(),
            closed = ?ended,
            "applied the channel accounts and bindings"
        );
        check(tables, db).await;
    }

    /// The tables `tx` is the session of `key`'s adapter by, let in by the
    /// `adapter_token_ref` the account has in them: what handles the frame
    /// it sent goes by them. `None` when it no longer is.
    pub async fn holds(
        &self,
        key: &AccountKey,
        tx: &mpsc::Sender<ChannelFrame>,
    ) -> Option<Arc<ChannelTables>> {
        let map = self.inner.lock().await;
        let tables = self.tables.load_full();
        map.get(key)
            .is_some_and(|state| held(state, &tables, key, tx))
            .then_some(tables)
    }

    /// Whether group `group` of `key` was kept as used while the account was
    /// open.
    pub async fn kept_open(&self, key: &AccountKey, group: &str) -> bool {
        self.inner
            .lock()
            .await
            .get(key)
            .is_some_and(|s| s.open_groups.contains(group))
    }

    /// Note that group `group` of `key` was kept as used while the account
    /// was open, or, with `kept` false, that it no longer is. At most
    /// `GROUPS_KNOWN` groups are noted per account.
    pub async fn note_open(&self, key: &AccountKey, group: &str, kept: bool) {
        let mut map = self.inner.lock().await;
        if !kept {
            if let Some(state) = map.get_mut(key) {
                state.open_groups.remove(group);
            }
            return;
        }
        let tables = self.tables.load();
        let Some(state) = state_for(&mut map, &tables, key) else {
            return;
        };
        if state.open_groups.len() >= GROUPS_KNOWN && !state.open_groups.contains(group) {
            if let Some(any) = state.open_groups.iter().next().cloned() {
                state.open_groups.remove(&any);
            }
        }
        state.open_groups.insert(group.to_string());
    }

    /// How many accounts have an adapter connected now.
    pub async fn connected(&self) -> usize {
        self.inner
            .lock()
            .await
            .values()
            .filter(|s| s.tx.as_ref().is_some_and(|tx| !tx.is_closed()))
            .count()
    }

    /// Note whether `key`'s bot sees every message in `group`, and which
    /// messages to it reach it there (issue #352), as its adapter says with
    /// a message from it: `None`, that it does not know (any more). At most
    /// `GROUPS_KNOWN` groups are kept per account.
    pub async fn note_sees_all(
        &self,
        key: AccountKey,
        group: &str,
        sees_all: Option<bool>,
        reaches: Option<Vec<lanting_proto::channel::ChannelReach>>,
    ) {
        let mut map = self.inner.lock().await;
        let tables = self.tables.load();
        let Some(state) = state_for(&mut map, &tables, &key) else {
            return;
        };
        keep_known(&mut state.sees_all, group, sees_all);
        // A kind it does not know names nothing to say.
        let reaches = reaches
            .map(|r| {
                r.into_iter()
                    .filter(|r| *r != lanting_proto::channel::ChannelReach::Unknown)
                    .collect::<Vec<_>>()
            })
            .filter(|r| !r.is_empty());
        keep_known(&mut state.reaches, group, reaches);
    }

    /// Which messages to `key`'s bot reach it in `group`, as its adapter
    /// last said (issue #352); `None` before it said.
    pub async fn reaches(
        &self,
        key: &AccountKey,
        group: &str,
    ) -> Option<Vec<lanting_proto::channel::ChannelReach>> {
        self.inner
            .lock()
            .await
            .get(key)
            .and_then(|s| s.reaches.get(group).cloned())
    }

    /// Whether `key`'s bot sees every message in `group`, as its adapter
    /// last said; `None` before it said (or since the gateway started).
    pub async fn sees_all(&self, key: &AccountKey, group: &str) -> Option<bool> {
        self.inner
            .lock()
            .await
            .get(key)
            .and_then(|s| s.sees_all.get(group).copied())
    }

    /// What `key`'s adapter last said of each of its groups.
    pub async fn groups_seeing(&self, key: &AccountKey) -> HashMap<String, bool> {
        self.inner
            .lock()
            .await
            .get(key)
            .map(|s| s.sees_all.clone())
            .unwrap_or_default()
    }

    /// Register a connected adapter's outbound mpsc. If an
    /// `AccountState` already exists for `key` (reconnect), the new
    /// `tx` replaces the old one and the seq counter + replay buffer
    /// are preserved — `Resume{since_seq}` from the adapter can then
    /// pull missed frames via [`Self::replay_since`].
    #[cfg(test)]
    pub async fn register(&self, key: AccountKey, tx: mpsc::Sender<ChannelFrame>) -> bool {
        let tables = self.tables();
        let token = tables.token(&key).unwrap_or(AdapterToken::from(""));
        self.register_as(key, tx, token, false, false).await
    }

    /// What is kept for `key`'s resume, whoever holds it.
    #[cfg(test)]
    pub async fn kept(&self, key: &AccountKey) -> Vec<ChannelFrame> {
        self.inner
            .lock()
            .await
            .get_mut(key)
            .map(|state| frames_after(state, 0))
            .unwrap_or_default()
    }

    /// [`Self::register`] for an adapter that resumes as it connects: until
    /// its replay ([`Self::replay_since`], [`Self::replay_more`]) catches
    /// up, new deliveries are only buffered, so none reaches it before the
    /// ones it missed.
    #[cfg(test)]
    pub async fn register_resuming(&self, key: AccountKey, tx: mpsc::Sender<ChannelFrame>) {
        let tables = self.tables();
        let token = tables.token(&key).unwrap_or(AdapterToken::from(""));
        self.register_as(key, tx, token, true, false).await;
    }

    /// Register a connected adapter's outbound mpsc, let in by `token`,
    /// keeping the seq counter and replay buffer of a reconnecting one.
    /// When `resuming`, new deliveries are only buffered until its replay
    /// catches up; when `writing`, the adapter shows replies as they are
    /// written (issue #325). Refused, and `false`, when the account is not
    /// configured with `token` now: a reload dropped it, or gave it
    /// another, while the adapter was let in.
    pub async fn register_as<'a>(
        &self,
        key: AccountKey,
        tx: mpsc::Sender<ChannelFrame>,
        token: impl Into<AdapterToken<'a>>,
        resuming: bool,
        writing: bool,
    ) -> bool {
        let token = token.into();
        let mut map = self.inner.lock().await;
        let tables = self.tables.load();
        if tables.token(&key) != Some(token) {
            return false;
        }
        let Some(state) = state_for(&mut map, &tables, &key) else {
            return false;
        };
        state.replaying = resuming.then(|| tx.clone());
        state.tx = Some(tx);
        state.writing = writing;
        state.session_ends();
        true
    }

    /// Note that the session `tx` of `key`, registered already, runs in
    /// managed mode (issue #519), sent `sent` as it opened; its secrets left
    /// out for `withheld`, when they were: then why is the chat app's last
    /// error, and what a session before said of it is not written over it.
    /// Whether it still holds the account.
    pub async fn manage(
        &self,
        key: &AccountKey,
        tx: &mpsc::Sender<ChannelFrame>,
        withheld: Option<String>,
        sent: &ChannelSettings,
    ) -> bool {
        let mut map = self.inner.lock().await;
        let tables = self.tables.load();
        let Some(state) = map.get_mut(key).filter(|s| held(s, &tables, key, tx)) else {
            return false;
        };
        if withheld.is_some() {
            state.unwritten = None;
        }
        let mut managed = Managed {
            withheld,
            read: sent.revision,
            sent: (sent.revision, settings_digest(sent)),
            said: SentSecrets::default(),
        };
        managed.sent_secrets(sent.secrets.values().cloned());
        state.managed = Some(managed);
        true
    }

    /// The session of `key` in managed mode, and why its secrets are left
    /// out, when they are; `None` when no such session holds the account.
    pub async fn managed_session(
        &self,
        key: &AccountKey,
    ) -> Option<(mpsc::Sender<ChannelFrame>, Option<String>)> {
        let map = self.inner.lock().await;
        let tables = self.tables.load();
        let state = map.get(key)?;
        let tx = state.tx.as_ref()?;
        if !held(state, &tables, key, tx) {
            return None;
        }
        let managed = state.managed.as_ref()?;
        Some((tx.clone(), managed.withheld.clone()))
    }

    /// Send `settings` to `tx`, the session of `key` in managed mode, when
    /// it still holds the account and they are of a later revision than
    /// those it was sent and say something else: whether they went. Settings
    /// read before others already sent are never sent after them. A session
    /// whose queue is full is let go, as one that is not reading, and gets
    /// the settings as it connects again.
    pub async fn send_settings(
        &self,
        key: &AccountKey,
        tx: &mpsc::Sender<ChannelFrame>,
        settings: ChannelSettings,
    ) -> bool {
        let mut map = self.inner.lock().await;
        let tables = self.tables.load();
        let Some(state) = map.get_mut(key).filter(|s| held(s, &tables, key, tx)) else {
            return false;
        };
        let Some(managed) = state.managed.as_mut() else {
            return false;
        };
        if settings.revision <= managed.read {
            return false;
        }
        managed.read = settings.revision;
        let digest = settings_digest(&settings);
        if digest == managed.sent.1 {
            return false;
        }
        let revision = settings.revision;
        let secrets: Vec<String> = settings.secrets.values().cloned().collect();
        match tx.try_send(ChannelFrame::Settings(settings)) {
            Ok(()) => {
                managed.sent = (revision, digest);
                managed.sent_secrets(secrets);
                true
            }
            Err(mpsc::error::TrySendError::Closed(_)) => false,
            Err(mpsc::error::TrySendError::Full(_)) => {
                warn!(
                    channel = %key.channel,
                    account = %key.account_id,
                    revision,
                    "channel adapter is not reading; disconnecting it so it gets the settings as it \
                     connects again"
                );
                state.tx = None;
                state.replaying = None;
                state.session_ends();
                false
            }
        }
    }

    /// Note what the session `tx` of `key` says of its side of the platform
    /// (issue #519), `error` as it said it, of the settings at `revision`
    /// when it says: what to do of it. Nothing for a session that no longer
    /// holds the account, for settings older than those it was last sent,
    /// or for what it said last. The last error is written at most once
    /// every [`STATUS_WRITE_EVERY`]: a status that sets or clears it within
    /// that waits for it to pass, and only the last such is written.
    pub async fn note_status(
        &self,
        key: &AccountKey,
        tx: &mpsc::Sender<ChannelFrame>,
        state_now: ChannelState,
        error: Option<String>,
        revision: Option<u64>,
    ) -> StatusNoted {
        let mut map = self.inner.lock().await;
        let tables = self.tables.load();
        let Some(state) = map.get_mut(key).filter(|s| held(s, &tables, key, tx)) else {
            return StatusNoted::Unchanged;
        };
        if let (Some(managed), Some(revision)) = (&state.managed, revision)
            && revision < managed.sent.0
        {
            return StatusNoted::Unchanged;
        }
        let now = Some((state_now, error));
        if state.status == now {
            return StatusNoted::Unchanged;
        }
        state.status.clone_from(&now);
        if !matches!(
            state_now,
            ChannelState::Connected | ChannelState::AuthFailed | ChannelState::Failed
        ) {
            return StatusNoted::Shown;
        }
        let said = state
            .managed
            .as_ref()
            .map(|m| Arc::clone(&m.said))
            .unwrap_or_default();
        state.unwritten = now.map(|status| Unwritten { status, said });
        let since = state.status_written.map(|at| at.elapsed());
        match since {
            Some(since) if since < STATUS_WRITE_EVERY => {
                if state.write_waiting {
                    StatusNoted::Shown
                } else {
                    state.write_waiting = true;
                    StatusNoted::WriteAfter(STATUS_WRITE_EVERY.saturating_sub(since))
                }
            }
            _ => StatusNoted::Write,
        }
    }

    /// The status a session of `key` said last that sets or clears the chat
    /// app's last error and is not written yet, taken as written now, with
    /// every secret that session had been sent; whether the session still
    /// holds the account or not. `None` when there is none, or the account is
    /// no longer configured with the adapter token it was said under.
    pub async fn status_to_write(
        &self,
        key: &AccountKey,
    ) -> Option<((ChannelState, Option<String>), SentSecrets)> {
        let mut map = self.inner.lock().await;
        let tables = self.tables.load();
        let state = map
            .get_mut(key)
            .filter(|s| tables.token(key) == Some(s.token()))?;
        state.write_waiting = false;
        let unwritten = state.unwritten.take()?;
        state.status_written = Some(tokio::time::Instant::now());
        Some((unwritten.status, unwritten.said))
    }

    /// Wait `wait`, for a write of the last error that waits for
    /// [`STATUS_WRITE_EVERY`] to pass.
    pub async fn wait_to_write(&self, wait: Duration) {
        tokio::time::sleep(wait).await;
        #[cfg(test)]
        drop(self.writes_held.lock().await);
    }

    /// For tests: until the guard goes, `key`'s last error is taken as
    /// written just now, so that a status that sets or clears it waits, and
    /// what waits is not written.
    #[cfg(test)]
    pub async fn hold_writes(&self, key: &AccountKey) -> tokio::sync::OwnedMutexGuard<()> {
        let held = Arc::clone(&self.writes_held).lock_owned().await;
        if let Some(state) = self.inner.lock().await.get_mut(key) {
            state.status_written = Some(tokio::time::Instant::now() + Duration::from_secs(3600));
        }
        held
    }

    /// What the session holding `key` is now; `None` when none does.
    pub async fn session(&self, key: &AccountKey) -> Option<SessionView> {
        let map = self.inner.lock().await;
        let state = map.get(key)?;
        if !state.tx.as_ref().is_some_and(|tx| !tx.is_closed()) {
            return None;
        }
        Some(SessionView {
            managed: state.managed.is_some(),
            withheld: state.managed.as_ref().and_then(|m| m.withheld.clone()),
            state: state.status.as_ref().map(|(s, _)| *s),
        })
    }

    /// Where a `Resume` from `since_seq` through `tx` starts: there, unless
    /// it is a seq this gateway never gave (at or past its next one), from a
    /// gateway that ran before with its clock ahead or another instance:
    /// then from the start of what is kept. A session that no longer holds
    /// the account resumes nothing, so it is told nothing of what is kept.
    pub async fn resume_point(
        &self,
        key: &AccountKey,
        since_seq: u64,
        tx: &mpsc::Sender<ChannelFrame>,
    ) -> u64 {
        let map = self.inner.lock().await;
        let tables = self.tables.load();
        match map.get(key) {
            Some(state) if held(state, &tables, key, tx) && since_seq >= state.next_seq => 0,
            _ => since_seq,
        }
    }

    /// Mark the adapter holding `tx` as disconnected but keep the
    /// `AccountState` — the replay buffer and seq counter survive until
    /// the next reconnect (or until the gateway restarts). A newer
    /// connection that already replaced `tx` is left alone. Idempotent.
    pub async fn unregister(&self, key: &AccountKey, tx: &mpsc::Sender<ChannelFrame>) {
        if let Some(state) = self.inner.lock().await.get_mut(key)
            && state.tx.as_ref().is_some_and(|t| t.same_channel(tx))
        {
            state.tx = None;
            state.replaying = None;
            state.session_ends();
        }
    }

    /// Deliver an agent reply through the adapter currently holding
    /// `(channel, account)`. Allocates the next gateway-side seq,
    /// constructs a `ChannelFrame::Outbound`, sends to the adapter's
    /// mpsc, and stores a copy in the replay buffer for possible
    /// resumption. Returns the assigned seq.
    pub async fn deliver(
        &self,
        channel: &str,
        account_id: &str,
        sender_id: &str,
        in_reply_to: Option<String>,
        content: ChannelMessageContent,
    ) -> Result<u64, DeliverError> {
        let tables = self.tables();
        self.deliver_with(
            &tables,
            channel,
            account_id,
            sender_id,
            in_reply_to,
            content,
            Vec::new(),
            None,
            false,
            None,
        )
        .await
    }

    /// [`Self::deliver`], with rows of buttons under the message, or a poll
    /// in its place; a part of a reply, and of the reply being written it
    /// is (issue #325). Sent as decided under `tables`: refused with
    /// `NotConfigured` when they no longer give the account the token it
    /// has now, so the reply of one bot never goes to the next.
    #[allow(clippy::too_many_arguments)]
    pub async fn deliver_with(
        &self,
        tables: &ChannelTables,
        channel: &str,
        account_id: &str,
        sender_id: &str,
        in_reply_to: Option<String>,
        content: ChannelMessageContent,
        buttons: Vec<Vec<lanting_core::Button>>,
        poll: Option<lanting_core::Poll>,
        partial: bool,
        reply: Option<String>,
    ) -> Result<u64, DeliverError> {
        let key = AccountKey::new(channel, account_id);
        let (tx, frame, seq) = {
            let mut map = self.inner.lock().await;
            let now = self.tables.load();
            if tables.token(&key) != now.token(&key) {
                return Err(DeliverError::NotConfigured(key));
            }
            // Kept before any adapter connected too: after a gateway
            // restart, until the adapter is back to resume; never for an
            // account not configured.
            let Some(state) = state_for(&mut map, &now, &key) else {
                return Err(DeliverError::NotConfigured(key));
            };
            let seq = state.next_seq;
            state.next_seq = state.next_seq.saturating_add(1);
            let frame = ChannelFrame::Outbound(ChannelOutbound {
                seq,
                account_id: account_id.to_string(),
                to: sender_id.to_string(),
                in_reply_to,
                content,
                buttons,
                poll,
                partial,
                reply,
            });
            // Buffered even while the adapter is away, so its `Resume`
            // after reconnecting gets it.
            push_replay(&key, &mut state.replay, seq, frame.clone());
            match &state.tx {
                None => return Err(DeliverError::NoSession(key.clone())),
                // The running replay sends it once it catches up.
                Some(tx) if state.replaying.as_ref().is_some_and(|r| r.same_channel(tx)) => {
                    return Ok(seq);
                }
                Some(tx) => (tx.clone(), frame, seq),
            }
        };
        // Never wait on the adapter: it serves every agent bound to its
        // account, and the caller is an agent's reader loop.
        match tx.try_send(frame) {
            Ok(()) => Ok(seq),
            Err(mpsc::error::TrySendError::Closed(_)) => Err(DeliverError::WriterClosed),
            Err(mpsc::error::TrySendError::Full(_)) => {
                warn!(
                    channel = %key.channel,
                    account = %key.account_id,
                    seq,
                    "channel adapter is not reading; disconnecting it so it resumes"
                );
                self.unregister(&key, &tx).await;
                Err(DeliverError::Stalled(key))
            }
        }
    }

    /// Whether an adapter is connected for `key` now.
    pub async fn is_live(&self, key: &AccountKey) -> bool {
        self.inner
            .lock()
            .await
            .get(key)
            .is_some_and(|s| s.tx.as_ref().is_some_and(|tx| !tx.is_closed()))
    }

    /// Whether the adapter holding `key` now shows replies as they are
    /// written (issue #325).
    pub async fn takes_writing(&self, key: &AccountKey) -> bool {
        self.inner
            .lock()
            .await
            .get(key)
            .is_some_and(|s| s.writing && s.tx.as_ref().is_some_and(|tx| !tx.is_closed()))
    }

    /// Send `writing` to the adapter of `(channel, writing.account_id)`,
    /// when it takes them (issue #325) and `still` says its reply is still
    /// being written; whether it went. `still` is asked as it is queued, so
    /// none goes after the reply's end, which is delivered after the reply
    /// stops being written. Never numbered nor kept for a resume, and never
    /// sent where it could fill the queue replies go through, nor ahead of
    /// a replay.
    pub async fn writing(
        &self,
        channel: &str,
        writing: ChannelWriting,
        still: impl FnOnce() -> bool,
    ) -> bool {
        let key = AccountKey::new(channel, &writing.account_id);
        let map = self.inner.lock().await;
        let Some(state) = map.get(&key) else {
            return false;
        };
        let tx = match &state.tx {
            Some(tx) if state.writing && state.replaying.is_none() => tx,
            _ => return false,
        };
        if tx.capacity() * 2 <= tx.max_capacity() || !still() {
            return false;
        }
        tx.try_send(ChannelFrame::Writing(writing)).is_ok()
    }

    /// Collect buffered outbound frames with `seq > since_seq` for
    /// replay through the currently-registered adapter.
    /// Returns frames in original seq order. Frames older than
    /// [`REPLAY_WINDOW`] have already been evicted on every prior
    /// mutation, so the returned slice is the live replay set.
    ///
    /// If no `AccountState` exists for `key`, returns an empty Vec:
    /// nothing was ever delivered for it.
    ///
    /// Only for `tx` while it holds the account ([`Self::holds`]): then a
    /// replay through it starts, and until [`Self::replay_more`] reports it
    /// caught up, new deliveries are only buffered. Another session, one a
    /// newer connection or a token change ended, gets nothing.
    pub async fn replay_since(
        &self,
        key: &AccountKey,
        since_seq: u64,
        tx: &mpsc::Sender<ChannelFrame>,
    ) -> Vec<ChannelFrame> {
        let mut map = self.inner.lock().await;
        let tables = self.tables.load();
        let Some(state) = map.get_mut(key).filter(|s| held(s, &tables, key, tx)) else {
            return Vec::new();
        };
        state.replaying = Some(tx.clone());
        frames_after(state, since_seq)
    }

    /// Frames buffered after `after_seq` while the replay through `tx`
    /// was being sent. Empty means it caught up: it ends, and deliveries
    /// go straight to the adapter again. Nothing once `tx` no longer holds
    /// the account: what is kept for the bot the account lets in now never
    /// goes through a session of another.
    pub async fn replay_more(
        &self,
        key: &AccountKey,
        after_seq: u64,
        tx: &mpsc::Sender<ChannelFrame>,
    ) -> Vec<ChannelFrame> {
        let mut map = self.inner.lock().await;
        let tables = self.tables.load();
        let Some(state) = map.get_mut(key).filter(|s| held(s, &tables, key, tx)) else {
            return Vec::new();
        };
        let frames = frames_after(state, after_seq);
        if frames.is_empty() && state.replaying.as_ref().is_some_and(|r| r.same_channel(tx)) {
            state.replaying = None;
        }
        frames
    }
}

/// Whether `tx` is the session `state` holds, under the token `tables` give
/// the account.
fn held(
    state: &AccountState,
    tables: &ChannelTables,
    key: &AccountKey,
    tx: &mpsc::Sender<ChannelFrame>,
) -> bool {
    state.tx.as_ref().is_some_and(|t| t.same_channel(tx))
        && tables.token(key) == Some(state.token())
}

fn frames_after(state: &mut AccountState, seq: u64) -> Vec<ChannelFrame> {
    evict_aged(&mut state.replay);
    state
        .replay
        .iter()
        .filter(|e| e.seq > seq)
        .map(|e| e.frame.clone())
        .collect()
}

/// Append a frame to the replay buffer for an account. Trims aged
/// entries first, then enforces the hard frame cap by dropping oldest
/// with a warn log (operators see when sustained load is outpacing
/// adapter throughput).
fn push_replay(
    key: &AccountKey,
    replay: &mut VecDeque<ReplayEntry>,
    seq: u64,
    frame: ChannelFrame,
) {
    evict_aged(replay);
    while replay.len() >= REPLAY_MAX_FRAMES {
        if let Some(dropped) = replay.pop_front() {
            warn!(
                channel = %key.channel,
                account = %key.account_id,
                dropped_seq = dropped.seq,
                window_secs = REPLAY_WINDOW.as_secs(),
                cap = REPLAY_MAX_FRAMES,
                "channel replay buffer overflow — dropping oldest frame"
            );
        } else {
            break;
        }
    }
    replay.push_back(ReplayEntry {
        seq,
        frame,
        inserted_at: Instant::now(),
    });
}

fn evict_aged(replay: &mut VecDeque<ReplayEntry>) {
    let now = Instant::now();
    while let Some(front) = replay.front() {
        if now.duration_since(front.inserted_at) > REPLAY_WINDOW {
            replay.pop_front();
        } else {
            break;
        }
    }
}

/// The channel accounts.
pub type Channels = std::collections::BTreeMap<String, ChannelEntry>;

/// The channel accounts and `[[bindings]]` the gateway runs with. Swapped
/// whole, the two together, when they change, and read once by each
/// connection, message and reply, which goes by the version it read: the
/// next go by the new ones without a restart (issue #519).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChannelTables {
    pub channels: Channels,
    pub bindings: Vec<ChannelBindingConfig>,
    /// The accounts among `channels` that are chat apps kept by the gateway
    /// (issue #519), with the revision of their adapter token. Made by
    /// [`join`]; empty in config.toml's own.
    pub from_dashboard: HashMap<AccountKey, u64>,
}

impl ChannelTables {
    /// The configured account `account_id` of `channel`.
    #[must_use]
    pub fn account(&self, channel: &str, account_id: &str) -> Option<&ChannelAccount> {
        self.channels
            .get(channel)
            .and_then(|entry| entry.accounts.iter().find(|a| a.id == account_id))
    }

    /// The `adapter_token_ref` of `key`'s account, when it is configured.
    #[cfg(test)]
    #[must_use]
    pub fn token_ref(&self, key: &AccountKey) -> Option<&str> {
        self.token(key).map(|t| t.reference)
    }

    /// What lets `key`'s adapter in, when the account is configured.
    #[must_use]
    pub fn token(&self, key: &AccountKey) -> Option<AdapterToken<'_>> {
        let account = self.account(&key.channel, &key.account_id)?;
        Some(AdapterToken {
            reference: &account.adapter_token_ref,
            revision: self.from_dashboard.get(key).copied().unwrap_or(0),
        })
    }
}

/// A chat app kept by the gateway (issue #519), as the tables take it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DashboardAccount {
    pub channel: String,
    pub account: ChannelAccount,
    /// The agent it is bound to.
    pub agent_id: Option<String>,
    pub token_revision: u64,
    /// Not run while paused: its adapter is refused and its messages are
    /// not routed.
    pub paused: bool,
}

/// The `adapter_token_ref` of the chat app `account_id` of `channel`: the
/// credential its adapter token is kept as, which the gateway makes.
#[must_use]
pub fn dashboard_token_ref(channel: &str, account_id: &str) -> String {
    format!("secret:channel:{channel}:{account_id}")
}

/// The chat app of `row`, or `None` for one with a policy the gateway does
/// not know, which a later gateway may have written.
#[must_use]
pub fn dashboard_account(
    row: &lanting_db::repo::channel_accounts::ChannelAccount,
) -> Option<DashboardAccount> {
    fn policy<T: serde::de::DeserializeOwned>(value: &str) -> serde_json::Result<T> {
        serde_json::from_value(serde_json::Value::String(value.into()))
    }
    let (Ok(dm_policy), Ok(group_policy)) = (
        policy(&row.fields.dm_policy),
        policy(&row.fields.group_policy),
    ) else {
        warn!(
            channel = %row.channel,
            account = %row.account_id,
            "a chat app kept by the gateway has a policy this gateway does not know; it is not run"
        );
        return None;
    };
    Some(DashboardAccount {
        channel: row.channel.clone(),
        account: ChannelAccount {
            id: row.account_id.clone(),
            adapter_token_ref: dashboard_token_ref(&row.channel, &row.account_id),
            dm_policy,
            allow_from: row.fields.allow_from.clone(),
            admins: row.fields.admins.clone(),
            bot_username: row.fields.bot_username.clone(),
            group_policy,
            allow_groups: row.fields.allow_groups.clone(),
        },
        agent_id: row.fields.agent_id.map(|id| id.to_string()),
        token_revision: u64::try_from(row.token_revision).unwrap_or(0),
        paused: row.fields.paused,
    })
}

/// The chat apps kept in `db`.
///
/// # Errors
///
/// The database could not be read.
pub async fn dashboard_accounts(
    db: &sqlx::SqlitePool,
) -> Result<Vec<DashboardAccount>, lanting_db::DbError> {
    Ok(lanting_db::repo::channel_accounts::list(db)
        .await?
        .iter()
        .filter_map(dashboard_account)
        .collect())
}

/// An `allowlist` account `id` let in by `token_ref`, no one listed.
#[cfg(test)]
fn configured(id: &str, token_ref: &str) -> ChannelAccount {
    ChannelAccount {
        id: id.into(),
        adapter_token_ref: token_ref.into(),
        dm_policy: DmPolicy::Allowlist,
        allow_from: Vec::new(),
        admins: Vec::new(),
        bot_username: None,
        group_policy: crate::config::GroupPolicy::Off,
        allow_groups: Vec::new(),
    }
}

/// The accounts and bindings of config.toml.
#[must_use]
pub fn of_config(cfg: &GatewayConfig) -> ChannelTables {
    ChannelTables {
        channels: cfg.channels.clone(),
        bindings: cfg.bindings.clone(),
        from_dashboard: HashMap::new(),
    }
}

/// The accounts and bindings to run with, made in this one place: those of
/// config.toml (`config`), and the chat apps the gateway keeps that are not
/// paused. An account config.toml has is config.toml's, whatever the
/// gateway keeps under its name; a chat app's agent is bound to it unless a
/// `[[bindings]]` entry binds the account already.
#[must_use]
pub fn join(config: &ChannelTables, dashboard: &[DashboardAccount]) -> ChannelTables {
    let mut tables = ChannelTables {
        channels: config.channels.clone(),
        bindings: config.bindings.clone(),
        from_dashboard: HashMap::new(),
    };
    for app in dashboard {
        if app.paused || config.account(&app.channel, &app.account.id).is_some() {
            continue;
        }
        tables
            .channels
            .entry(app.channel.clone())
            .or_default()
            .accounts
            .push(app.account.clone());
        tables.from_dashboard.insert(
            AccountKey::new(&app.channel, &app.account.id),
            app.token_revision,
        );
        if let Some(agent_id) = &app.agent_id
            && agent_for_account(&config.bindings, &app.channel, &app.account.id).is_none()
        {
            tables.bindings.push(ChannelBindingConfig {
                agent_id: agent_id.clone(),
                channel: app.channel.clone(),
                account_id: app.account.id.clone(),
            });
        }
    }
    tables
}

/// Warn of what in `tables` the operator likely did not mean, at start-up
/// and on each reload that changes them: `[[bindings]]` naming an account
/// not configured; `allowlist` accounts no one can reach, with no
/// `allow_from` and nobody admitted by invite; and invited senders not in
/// effect, kept for an account that returns as `allowlist`.
pub async fn check(tables: &ChannelTables, db: &sqlx::SqlitePool) {
    for d in crate::config::dangling_bindings(&tables.channels, &tables.bindings) {
        warn!(
            index = d.index,
            agent_id = %d.agent_id,
            channel = %d.channel,
            account_id = %d.account_id,
            reason = ?d.reason,
            "[[bindings]] entry names a channel account that is not configured; its messages \
             are dropped"
        );
    }
    // Better a warning than a silent "bot doesn't reply" mystery.
    for (channel_name, entry) in &tables.channels {
        for acct in &entry.accounts {
            if acct.dm_policy != DmPolicy::Allowlist || !acct.allow_from.is_empty() {
                continue;
            }
            let admitted =
                lanting_db::repo::channel_access::count_allowed(db, channel_name, &acct.id)
                    .await
                    .unwrap_or(0);
            if admitted == 0 {
                warn!(
                    channel = %channel_name,
                    account = %acct.id,
                    "dm_policy is 'allowlist' with empty allow_from and no invited senders — \
                     all inbound messages will be rejected; add entries to allow_from, admit \
                     senders with `lanting invite create`, or set dm_policy = 'open'"
                );
            }
        }
    }
    match lanting_db::repo::channel_access::list_allowed(db).await {
        Ok(grants) => {
            let mut inactive: std::collections::BTreeMap<(&str, &str), (usize, &str)> =
                std::collections::BTreeMap::new();
            for g in &grants {
                if let Some(reason) = crate::config::inactive_grant_reason(
                    &tables.channels,
                    &g.channel,
                    &g.account_id,
                ) {
                    inactive
                        .entry((g.channel.as_str(), g.account_id.as_str()))
                        .or_insert((0, reason))
                        .0 += 1;
                }
            }
            for ((channel, account), (senders, reason)) in inactive {
                warn!(
                    channel,
                    account,
                    senders,
                    reason,
                    "invited senders are not in effect but are kept, and apply again if the \
                     account returns as 'allowlist'; remove them with \
                     `lanting access revoke --all --channel <channel> --account <account>`"
                );
            }
        }
        Err(e) => warn!(error = %e, "could not read the invite allowlist"),
    }
}

/// Look up the agent_id bound to an incoming `(channel, account_id)`
/// pair. Returns `None` when there's no binding — the inbound is
/// dropped with a warn log. The operator notices via the
/// `dangling_bindings` warnings at startup and on each reload, so the
/// runtime path can be silent-drop.
#[must_use]
pub fn agent_for_account<'a>(
    bindings: &'a [ChannelBindingConfig],
    channel: &str,
    account_id: &str,
) -> Option<&'a str> {
    bindings
        .iter()
        .find(|b| b.channel == channel && b.account_id == account_id)
        .map(|b| b.agent_id.as_str())
}

/// Why an agent may not send a channel message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutboundRefusal {
    NotBound,
    UnknownAccount,
    RecipientNotAllowed,
}

impl OutboundRefusal {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotBound => "agent is not bound to this channel account",
            Self::UnknownAccount => "channel account is not configured",
            Self::RecipientNotAllowed => {
                "recipient is not in the account's allow_from or invite allowlist"
            }
        }
    }
}

/// Decide whether `agent_id` may send through `(channel, account_id)` to
/// `recipient`. The agent must be the one `[[bindings]]` binds to the
/// account. Under `dm_policy = "allowlist"` the recipient must be in
/// `allow_from`; under `open` anyone on the platform can already talk to
/// the agent, so any recipient is allowed. `RecipientNotAllowed` only
/// covers the TOML list: the caller still checks the invite allowlist
/// in the DB (issue #25).
pub fn outbound_permitted(
    bindings: &[ChannelBindingConfig],
    channels: &std::collections::BTreeMap<String, ChannelEntry>,
    agent_id: lanting_core::AgentId,
    channel: &str,
    account_id: &str,
    recipient: &str,
) -> Result<(), OutboundRefusal> {
    // Parse the configured id the same way inbound routing does, so
    // uppercase or otherwise non-canonical UUIDs in config still match.
    let bound = agent_for_account(bindings, channel, account_id)
        .and_then(|id| <lanting_core::AgentId as std::str::FromStr>::from_str(id).ok());
    if bound != Some(agent_id) {
        return Err(OutboundRefusal::NotBound);
    }
    let account = channels
        .get(channel)
        .and_then(|entry| entry.accounts.iter().find(|a| a.id == account_id))
        .ok_or(OutboundRefusal::UnknownAccount)?;
    match account.dm_policy {
        DmPolicy::Open => Ok(()),
        DmPolicy::Allowlist if account.allow_from.iter().any(|id| id == recipient) => Ok(()),
        DmPolicy::Allowlist => Err(OutboundRefusal::RecipientNotAllowed),
    }
}

/// [`outbound_permitted`], or the recipient was admitted by invite code
/// (kept in the DB), or by an id it went by before (issue #262).
pub async fn send_permitted(
    db: &sqlx::SqlitePool,
    bindings: &[ChannelBindingConfig],
    channels: &std::collections::BTreeMap<String, ChannelEntry>,
    agent_id: lanting_core::AgentId,
    channel: &str,
    account_id: &str,
    recipient: &str,
) -> Result<(), OutboundRefusal> {
    match outbound_permitted(bindings, channels, agent_id, channel, account_id, recipient) {
        Err(OutboundRefusal::RecipientNotAllowed) => {
            match lanting_db::repo::channel_access::is_allowed(db, channel, account_id, recipient)
                .await
            {
                Ok(true) => Ok(()),
                Ok(false) if by_alias(db, channels, channel, account_id, recipient).await => Ok(()),
                Ok(false) => group_permitted(db, channels, channel, account_id, recipient).await,
                Err(e) => {
                    warn!(%agent_id, error = %e, "channel allowlist lookup failed");
                    Err(OutboundRefusal::RecipientNotAllowed)
                }
            }
        }
        other => other,
    }
}

/// Whether `recipient` went by an id before on the account (issue #262)
/// that `allow_from` names or a code or the owner admitted.
async fn by_alias(
    db: &sqlx::SqlitePool,
    channels: &std::collections::BTreeMap<String, ChannelEntry>,
    channel: &str,
    account_id: &str,
    recipient: &str,
) -> bool {
    use lanting_db::repo::channel_access;
    let Ok(aliases) = channel_access::aliases_of(db, channel, account_id, recipient).await else {
        return false;
    };
    let listed = channels
        .get(channel)
        .and_then(|entry| entry.accounts.iter().find(|a| a.id == account_id))
        .map(|a| a.allow_from.clone())
        .unwrap_or_default();
    for alias in &aliases {
        if listed.contains(alias)
            || channel_access::is_allowed(db, channel, account_id, alias)
                .await
                .unwrap_or(false)
        {
            return true;
        }
    }
    false
}

/// Whether `recipient` is a group the account may be used in (issue
/// #263): in `allow_groups`, let in by the owner, or, while the account
/// is `open` to groups, one it was used in. An account whose groups are
/// `off` sends to none.
async fn group_permitted(
    db: &sqlx::SqlitePool,
    channels: &std::collections::BTreeMap<String, ChannelEntry>,
    channel: &str,
    account_id: &str,
    recipient: &str,
) -> Result<(), OutboundRefusal> {
    let Some(account) = channels
        .get(channel)
        .and_then(|entry| entry.accounts.iter().find(|a| a.id == account_id))
    else {
        return Err(OutboundRefusal::UnknownAccount);
    };
    let open = match account.group_policy {
        crate::config::GroupPolicy::Off => return Err(OutboundRefusal::RecipientNotAllowed),
        crate::config::GroupPolicy::Allowlist => false,
        crate::config::GroupPolicy::Open => true,
    };
    // A space (a server, issue #285) is not a place to send to.
    match lanting_db::repo::channel_access::is_space(db, channel, account_id, recipient).await {
        Ok(false) => {}
        Ok(true) => return Err(OutboundRefusal::RecipientNotAllowed),
        Err(e) => {
            warn!(error = %e, "group kind lookup failed");
            return Err(OutboundRefusal::RecipientNotAllowed);
        }
    }
    // A thread or a group in a space may be sent to while what it is part
    // of may use the bot.
    let parents = match lanting_db::repo::channel_access::parents_of(
        db, channel, account_id, recipient,
    )
    .await
    {
        Ok(parents) => parents,
        Err(e) => {
            warn!(error = %e, "group parents lookup failed");
            return Err(OutboundRefusal::RecipientNotAllowed);
        }
    };
    for id in std::iter::once(recipient).chain(parents.iter().map(String::as_str)) {
        if account.allow_groups.iter().any(|g| g == id) {
            return Ok(());
        }
        match lanting_db::repo::channel_access::group_allowed(db, channel, account_id, id, open)
            .await
        {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(e) => {
                warn!(error = %e, "group allowlist lookup failed");
                return Err(OutboundRefusal::RecipientNotAllowed);
            }
        }
    }
    Err(OutboundRefusal::RecipientNotAllowed)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]
    use super::*;

    fn lark_settings(revision: u64, secret: &str) -> ChannelSettings {
        let mut settings = serde_json::Map::new();
        settings.insert("app_id".into(), "cli_a1".into());
        ChannelSettings {
            account_id: "sales".into(),
            revision,
            settings,
            secrets: [("app_secret".to_string(), secret.to_string())].into(),
            withheld: None,
        }
    }

    #[tokio::test]
    async fn a_managed_session_is_sent_only_later_settings_that_say_something_else() {
        let router = ChannelRouter::with_accounts(&[("lark", "sales")]);
        let key = AccountKey::new("lark", "sales");
        let (tx, mut rx) = mpsc::channel(8);
        assert!(!router.send_settings(&key, &tx, lark_settings(2, "a")).await);
        assert!(router.register(key.clone(), tx.clone()).await);
        assert!(
            router.managed_session(&key).await.is_none(),
            "a session that did not ask is not managed"
        );
        assert!(!router.send_settings(&key, &tx, lark_settings(2, "a")).await);
        assert_eq!(
            router.session(&key).await,
            Some(SessionView {
                managed: false,
                withheld: None,
                state: None
            })
        );

        assert!(router.manage(&key, &tx, None, &lark_settings(1, "a")).await);
        let (held, withheld) = router.managed_session(&key).await.expect("managed");
        assert!(held.same_channel(&tx) && withheld.is_none());
        assert!(
            !router.send_settings(&key, &tx, lark_settings(2, "a")).await,
            "the same settings at a later revision are not sent again"
        );
        assert!(router.send_settings(&key, &tx, lark_settings(4, "b")).await);
        for stale in [lark_settings(3, "c"), lark_settings(4, "c")] {
            assert!(
                !router.send_settings(&key, &tx, stale).await,
                "settings read before those sent never go after them"
            );
        }
        let mut sent = Vec::new();
        while let Ok(frame) = rx.try_recv() {
            sent.push(frame);
        }
        assert!(
            matches!(sent.as_slice(), [ChannelFrame::Settings(s)]
                if s.revision == 4 && s.secrets["app_secret"] == "b"),
            "{sent:?}"
        );

        assert_eq!(
            router
                .note_status(
                    &key,
                    &tx,
                    ChannelState::AuthFailed,
                    Some("bad".into()),
                    None
                )
                .await,
            StatusNoted::Write
        );
        assert_eq!(
            router
                .note_status(
                    &key,
                    &tx,
                    ChannelState::AuthFailed,
                    Some("bad".into()),
                    None
                )
                .await,
            StatusNoted::Unchanged,
            "said again, nothing changed"
        );
        assert_eq!(
            router.session(&key).await.and_then(|s| s.state),
            Some(ChannelState::AuthFailed)
        );

        // A new connection is neither managed nor said anything yet, and
        // the old one is sent nothing and noted for nothing.
        let (newer, _newer_rx) = mpsc::channel(8);
        assert!(router.register(key.clone(), newer.clone()).await);
        assert_eq!(
            router.session(&key).await,
            Some(SessionView {
                managed: false,
                withheld: None,
                state: None
            })
        );
        assert!(!router.send_settings(&key, &tx, lark_settings(9, "d")).await);
        assert_eq!(
            router
                .note_status(&key, &tx, ChannelState::Connected, None, None)
                .await,
            StatusNoted::Unchanged
        );
        // What the old one said of the last error is written still.
        assert_eq!(
            router.status_to_write(&key).await.map(|(status, _)| status),
            Some((ChannelState::AuthFailed, Some("bad".to_string())))
        );
        assert!(
            router
                .manage(
                    &key,
                    &newer,
                    Some("plain HTTP".into()),
                    &lark_settings(5, "")
                )
                .await
        );
        assert_eq!(
            router.managed_session(&key).await.map(|(_, w)| w),
            Some(Some("plain HTTP".to_string()))
        );
        router.unregister(&key, &newer).await;
        assert_eq!(router.session(&key).await, None);
        assert!(router.managed_session(&key).await.is_none());
    }

    /// The secrets in `said`, as they are.
    fn exposed(said: &SentSecrets) -> Vec<&str> {
        said.iter()
            .map(secrecy::ExposeSecret::expose_secret)
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn a_status_of_older_settings_or_said_again_is_not_kept_and_kept_once_a_second() {
        let router = ChannelRouter::with_accounts(&[("lark", "sales")]);
        let key = AccountKey::new("lark", "sales");
        let (tx, _rx) = mpsc::channel(8);
        assert!(router.register(key.clone(), tx.clone()).await);
        assert!(router.manage(&key, &tx, None, &lark_settings(3, "a")).await);
        assert!(router.send_settings(&key, &tx, lark_settings(5, "b")).await);
        // Settings read later that say the same are not sent: 5 is still
        // the last sent.
        assert!(!router.send_settings(&key, &tx, lark_settings(6, "b")).await);
        let noted = |state, error: Option<&str>, revision| {
            router.note_status(&key, &tx, state, error.map(str::to_string), revision)
        };

        // Of settings older than those last sent: nothing.
        assert_eq!(
            noted(ChannelState::AuthFailed, Some("old"), Some(3)).await,
            StatusNoted::Unchanged
        );
        assert_eq!(router.session(&key).await.and_then(|s| s.state), None);
        assert_eq!(
            noted(ChannelState::Connecting, None, Some(5)).await,
            StatusNoted::Shown
        );
        assert!(router.status_to_write(&key).await.is_none());
        assert_eq!(
            noted(ChannelState::AuthFailed, Some("bad"), Some(5)).await,
            StatusNoted::Write
        );
        let (status, said) = router.status_to_write(&key).await.expect("to write");
        assert_eq!(status, (ChannelState::AuthFailed, Some("bad".to_string())));
        assert_eq!(
            exposed(&said),
            ["a", "b"],
            "with every secret the session was sent"
        );
        assert!(router.status_to_write(&key).await.is_none());

        // Within a second of that write: one write waits, for the last.
        assert_eq!(
            noted(ChannelState::Connected, None, None).await,
            StatusNoted::WriteAfter(STATUS_WRITE_EVERY)
        );
        assert_eq!(
            noted(ChannelState::Connecting, None, Some(5)).await,
            StatusNoted::Shown
        );
        assert_eq!(
            noted(ChannelState::Failed, Some("down"), Some(6)).await,
            StatusNoted::Shown,
            "a write already waits"
        );
        assert_eq!(
            router.session(&key).await.and_then(|s| s.state),
            Some(ChannelState::Failed)
        );
        router.wait_to_write(STATUS_WRITE_EVERY).await;
        assert_eq!(
            router.status_to_write(&key).await.map(|(status, _)| status),
            Some((ChannelState::Failed, Some("down".to_string())))
        );
        tokio::time::sleep(STATUS_WRITE_EVERY).await;
        assert_eq!(
            noted(ChannelState::Connected, None, Some(5)).await,
            StatusNoted::Write
        );
        assert!(router.status_to_write(&key).await.is_some());

        // Said within a second of that write, as the session ends: written
        // still once the second has passed, with the secrets it was sent,
        // though another session holds the account by then.
        assert_eq!(
            noted(ChannelState::AuthFailed, Some("again"), Some(5)).await,
            StatusNoted::WriteAfter(STATUS_WRITE_EVERY)
        );
        router.unregister(&key, &tx).await;
        let (newer, _newer_rx) = mpsc::channel(8);
        assert!(router.register(key.clone(), newer.clone()).await);
        router.wait_to_write(STATUS_WRITE_EVERY).await;
        let (status, said) = router.status_to_write(&key).await.expect("written still");
        assert_eq!(
            status,
            (ChannelState::AuthFailed, Some("again".to_string()))
        );
        assert_eq!(exposed(&said), ["a", "b"]);

        // Sessions that end within the second, again and again: the last
        // that one said is written once it has passed.
        assert_eq!(
            router
                .note_status(
                    &key,
                    &newer,
                    ChannelState::Failed,
                    Some("crashed".into()),
                    None
                )
                .await,
            StatusNoted::WriteAfter(STATUS_WRITE_EVERY)
        );
        router.unregister(&key, &newer).await;
        let (third, _third_rx) = mpsc::channel(8);
        assert!(router.register(key.clone(), third.clone()).await);
        assert_eq!(
            router
                .note_status(
                    &key,
                    &third,
                    ChannelState::Failed,
                    Some("crashed again".into()),
                    None
                )
                .await,
            StatusNoted::Shown,
            "a write already waits"
        );
        router.unregister(&key, &third).await;
        router.wait_to_write(STATUS_WRITE_EVERY).await;
        let (status, said) = router.status_to_write(&key).await.expect("written");
        assert_eq!(
            status,
            (ChannelState::Failed, Some("crashed again".to_string()))
        );
        assert!(said.is_empty(), "a session not managed was sent none");

        // Unless the account has another adapter token by then.
        let (fourth, _fourth_rx) = mpsc::channel(8);
        assert!(router.register(key.clone(), fourth.clone()).await);
        assert_eq!(
            router
                .note_status(&key, &fourth, ChannelState::Connected, None, None)
                .await,
            StatusNoted::WriteAfter(STATUS_WRITE_EVERY)
        );
        let mut other = ChannelTables::default();
        other
            .channels
            .entry("lark".to_string())
            .or_default()
            .accounts
            .push(configured("sales", "secret:channel:lark:sales-again"));
        assert!(router.swap(other).is_some());
        router.wait_to_write(STATUS_WRITE_EVERY).await;
        assert!(router.status_to_write(&key).await.is_none());
    }

    #[tokio::test]
    async fn a_managed_session_not_reading_is_let_go_as_settings_change() {
        let router = ChannelRouter::with_accounts(&[("lark", "sales")]);
        let key = AccountKey::new("lark", "sales");
        let (tx, _rx) = mpsc::channel(1);
        assert!(router.register(key.clone(), tx.clone()).await);
        assert!(router.manage(&key, &tx, None, &lark_settings(1, "a")).await);
        tx.try_send(ChannelFrame::Ping).expect("fills the queue");
        assert!(!router.send_settings(&key, &tx, lark_settings(2, "b")).await);
        assert!(!router.is_live(&key).await);
        assert!(router.managed_session(&key).await.is_none());
    }

    #[tokio::test]
    async fn what_reaches_a_bot_is_kept_without_kinds_it_does_not_know() {
        use lanting_proto::channel::ChannelReach;
        let router = router();
        let key = AccountKey::new("telegram", "bot");
        router
            .note_sees_all(
                key.clone(),
                "tg:-100",
                Some(false),
                Some(vec![ChannelReach::Unknown, ChannelReach::Mention]),
            )
            .await;
        assert_eq!(
            router.reaches(&key, "tg:-100").await,
            Some(vec![ChannelReach::Mention])
        );
        // Only kinds it does not know: nothing known.
        router
            .note_sees_all(
                key.clone(),
                "tg:-100",
                Some(false),
                Some(vec![ChannelReach::Unknown]),
            )
            .await;
        assert_eq!(router.reaches(&key, "tg:-100").await, None);
        assert_eq!(router.sees_all(&key, "tg:-100").await, Some(false));
    }

    fn binding(agent: &str, channel: &str, account: &str) -> ChannelBindingConfig {
        ChannelBindingConfig {
            agent_id: agent.into(),
            channel: channel.into(),
            account_id: account.into(),
        }
    }

    #[test]
    fn agent_for_account_finds_first_match() {
        let bs = vec![
            binding("a1", "telegram", "alice-tg-bot"),
            binding("a2", "slack", "team-bot"),
        ];
        assert_eq!(
            agent_for_account(&bs, "telegram", "alice-tg-bot"),
            Some("a1")
        );
        assert_eq!(agent_for_account(&bs, "slack", "team-bot"), Some("a2"));
    }

    #[test]
    fn agent_for_account_missing_pair_returns_none() {
        let bs = vec![binding("a1", "telegram", "alice-tg-bot")];
        assert!(agent_for_account(&bs, "telegram", "bob-tg-bot").is_none());
        assert!(agent_for_account(&bs, "slack", "alice-tg-bot").is_none());
    }

    #[tokio::test]
    async fn register_then_deliver_round_trips() {
        let router = router();
        let (tx, mut rx) = mpsc::channel(8);
        router
            .register(AccountKey::new("telegram", "alice-tg-bot"), tx)
            .await;

        let seq = router
            .deliver(
                "telegram",
                "alice-tg-bot",
                "tg:123",
                Some("tg:msg-7".into()),
                ChannelMessageContent::Text { text: "hi".into() },
            )
            .await
            .expect("deliver");
        assert!(seq > 1_000_000_000_000_000, "from the time: {seq}");

        let got = rx.recv().await.expect("frame received");
        match got {
            ChannelFrame::Outbound(o) => {
                assert_eq!(o.seq, seq);
                assert_eq!(o.account_id, "alice-tg-bot");
                assert_eq!(o.to, "tg:123");
                assert_eq!(o.in_reply_to.as_deref(), Some("tg:msg-7"));
            }
            other => panic!("expected Outbound, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_reply_being_written_goes_only_to_an_adapter_that_asked_and_has_room() {
        let router = router();
        let key = AccountKey::new("telegram", "bot");
        let writing = |text: &str| ChannelWriting {
            account_id: "bot".into(),
            to: "tg:1".into(),
            in_reply_to: None,
            reply: "r1".into(),
            text: text.into(),
            buttons: Vec::new(),
            waiting: false,
            alive: false,
        };
        // An adapter that did not ask, as one before issue #325.
        let (older, mut older_rx) = mpsc::channel(8);
        router.register(key.clone(), older).await;
        assert!(!router.takes_writing(&key).await);
        assert!(!router.writing("telegram", writing("a"), || true).await);
        assert!(older_rx.try_recv().is_err());

        let (tx, mut rx) = mpsc::channel(8);
        router
            .register_as(
                key.clone(),
                tx.clone(),
                "secret:channel:telegram:bot",
                false,
                true,
            )
            .await;
        assert!(router.takes_writing(&key).await);
        assert!(router.writing("telegram", writing("b"), || true).await);
        assert!(matches!(rx.try_recv(), Ok(ChannelFrame::Writing(w)) if w.text == "b"));
        // Nor once its reply ended.
        assert!(!router.writing("telegram", writing("b2"), || false).await);
        assert!(rx.try_recv().is_err());
        // Not numbered: the next reply's seq follows the last reply's.
        let first = router
            .deliver(
                "telegram",
                "bot",
                "tg:1",
                None,
                ChannelMessageContent::Text { text: "x".into() },
            )
            .await
            .expect("deliver");
        assert!(router.writing("telegram", writing("c"), || true).await);
        let second = router
            .deliver(
                "telegram",
                "bot",
                "tg:1",
                None,
                ChannelMessageContent::Text { text: "y".into() },
            )
            .await
            .expect("deliver");
        assert_eq!(second, first + 1);
        let kept = router.kept(&key).await;
        assert!(!kept.is_empty());
        assert!(
            kept.iter().all(|f| matches!(f, ChannelFrame::Outbound(_))),
            "kept for a resume"
        );
        while rx.try_recv().is_ok() {}
        // A queue half full takes replies only.
        for n in 0..4 {
            router
                .deliver(
                    "telegram",
                    "bot",
                    "tg:1",
                    None,
                    ChannelMessageContent::Text {
                        text: n.to_string(),
                    },
                )
                .await
                .expect("deliver");
        }
        assert!(!router.writing("telegram", writing("d"), || true).await);
        while rx.try_recv().is_ok() {}
        // Nor ahead of a replay.
        router
            .register_as(key.clone(), tx, "secret:channel:telegram:bot", true, true)
            .await;
        assert!(!router.writing("telegram", writing("e"), || true).await);
    }

    #[tokio::test]
    async fn an_adapter_resuming_as_it_connects_gets_nothing_ahead_of_its_replay() {
        let router = router();
        let key = AccountKey::new("telegram", "alice");
        let deliver = || {
            router.deliver(
                "telegram",
                "alice",
                "tg:1",
                None,
                ChannelMessageContent::Text { text: "x".into() },
            )
        };
        let (old, _old_rx) = mpsc::channel(8);
        router.register(key.clone(), old.clone()).await;
        router.unregister(&key, &old).await;
        let missed = deliver().await;
        assert!(matches!(missed, Err(DeliverError::NoSession(_))));

        let (tx, mut rx) = mpsc::channel(8);
        router.register_resuming(key.clone(), tx.clone()).await;
        // A reply before the replay starts waits for it.
        deliver().await.expect("buffered for the replay");
        assert!(rx.try_recv().is_err(), "nothing ahead of the replay");
        let first = router.replay_since(&key, 0, &tx).await;
        assert_eq!(first.len(), 2);
        let last = seqs(&first)[1];
        assert!(router.replay_more(&key, last, &tx).await.is_empty());
        deliver().await.expect("live again");
        assert!(rx.try_recv().is_ok());
    }

    #[tokio::test]
    async fn a_seq_this_gateway_never_gave_resumes_from_the_start() {
        let router = router();
        let key = AccountKey::new("telegram", "alice");
        let kept = router
            .deliver(
                "telegram",
                "alice",
                "tg:1",
                None,
                ChannelMessageContent::Text { text: "x".into() },
            )
            .await;
        assert!(matches!(kept, Err(DeliverError::NoSession(_))));
        let (tx, _rx) = mpsc::channel(8);
        router.register(key.clone(), tx.clone()).await;
        assert_eq!(router.resume_point(&key, u64::MAX / 2, &tx).await, 0);
        assert_eq!(router.resume_point(&key, 3, &tx).await, 3);
        let unknown = AccountKey::new("telegram", "ghost");
        assert_eq!(router.resume_point(&unknown, 9, &tx).await, 9);
    }

    #[tokio::test]
    async fn a_reply_before_any_adapter_is_kept_for_its_resume() {
        let router = router();
        let r = router
            .deliver(
                "telegram",
                "alice",
                "tg:1",
                None,
                ChannelMessageContent::Text { text: "x".into() },
            )
            .await;
        assert!(matches!(r, Err(DeliverError::NoSession(_))));
        // The adapter connects after a gateway restart and resumes from a
        // seq of the gateway that ran before, which is smaller.
        let key = AccountKey::new("telegram", "alice");
        let (tx, _rx) = mpsc::channel(8);
        router.register(key.clone(), tx.clone()).await;
        let kept = router.replay_since(&key, 5_000, &tx).await;
        assert_eq!(kept.len(), 1);
    }

    #[tokio::test]
    async fn deliver_to_a_full_adapter_queue_fails_at_once_and_disconnects_it() {
        let router = router();
        let key = AccountKey::new("telegram", "alice");
        let (tx, mut rx) = mpsc::channel(1);
        router.register(key.clone(), tx).await;
        let send = || {
            router.deliver(
                "telegram",
                "alice",
                "tg:1",
                None,
                ChannelMessageContent::Text { text: "x".into() },
            )
        };
        send().await.expect("first fits");
        let r = tokio::time::timeout(Duration::from_secs(5), send())
            .await
            .expect("deliver must not wait for the adapter");
        assert!(matches!(r, Err(DeliverError::Stalled(_))), "{r:?}");
        assert_eq!(
            router.kept(&key).await.len(),
            2,
            "the dropped frame stays replayable"
        );
        assert!(rx.recv().await.is_some(), "the queued frame");
        assert!(
            rx.recv().await.is_none(),
            "the router dropped its sender, so the adapter's WS closes"
        );
        assert!(matches!(send().await, Err(DeliverError::NoSession(_))));
        assert_eq!(
            router.kept(&key).await.len(),
            3,
            "replies while the adapter is away are buffered too"
        );
    }

    fn stranger() -> mpsc::Sender<ChannelFrame> {
        mpsc::channel(1).0
    }

    #[tokio::test]
    async fn a_superseded_connection_cannot_pause_the_new_one() {
        let router = router();
        let key = AccountKey::new("telegram", "alice");
        let (old, _old_rx) = mpsc::channel(8);
        router.register(key.clone(), old.clone()).await;
        let (new, mut new_rx) = mpsc::channel(8);
        router.register(key.clone(), new).await;

        // The old session handles a late Resume after the new one registered.
        router.replay_since(&key, 0, &old).await;
        router
            .deliver(
                "telegram",
                "alice",
                "tg:1",
                None,
                ChannelMessageContent::Text { text: "x".into() },
            )
            .await
            .expect("deliver");

        assert!(
            new_rx.try_recv().is_ok(),
            "the new adapter gets live frames"
        );
    }

    fn seqs(frames: &[ChannelFrame]) -> Vec<u64> {
        frames
            .iter()
            .filter_map(|f| match f {
                ChannelFrame::Outbound(o) => Some(o.seq),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn deliveries_during_a_replay_wait_for_it_instead_of_overflowing() {
        let router = router();
        let key = AccountKey::new("telegram", "alice");
        let deliver = || {
            router.deliver(
                "telegram",
                "alice",
                "tg:1",
                None,
                ChannelMessageContent::Text { text: "x".into() },
            )
        };
        let (old, _old_rx) = mpsc::channel(8);
        router.register(key.clone(), old.clone()).await;
        router.unregister(&key, &old).await;
        for _ in 0..5 {
            assert!(matches!(deliver().await, Err(DeliverError::NoSession(_))));
        }

        // The reconnected adapter's queue is smaller than the replay.
        let (tx, mut rx) = mpsc::channel(1);
        router.register(key.clone(), tx.clone()).await;
        let first = router.replay_since(&key, 0, &tx).await;
        let base = seqs(&first)[0] - 1;
        let at = |n: u64| base + n;
        assert_eq!(seqs(&first), (1..=5).map(at).collect::<Vec<_>>());
        for _ in 0..3 {
            deliver()
                .await
                .expect("buffered for the replay, not refused");
        }
        assert!(rx.try_recv().is_err(), "nothing bypasses the replay");

        let more = router.replay_more(&key, at(5), &tx).await;
        assert_eq!(seqs(&more), (6..=8).map(at).collect::<Vec<_>>());
        assert!(router.replay_more(&key, at(8), &tx).await.is_empty());
        deliver().await.expect("live again");
        match rx.try_recv() {
            Ok(ChannelFrame::Outbound(o)) => assert_eq!(o.seq, at(9)),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn stale_unregister_keeps_a_newer_adapter() {
        let router = router();
        let key = AccountKey::new("telegram", "alice");
        let (old, _old_rx) = mpsc::channel(8);
        router.register(key.clone(), old.clone()).await;
        let (new, mut new_rx) = mpsc::channel(8);
        router.register(key.clone(), new).await;

        router.unregister(&key, &old).await;

        router
            .deliver(
                "telegram",
                "alice",
                "tg:1",
                None,
                ChannelMessageContent::Text { text: "x".into() },
            )
            .await
            .expect("the newer adapter is still registered");
        assert!(new_rx.recv().await.is_some());
    }

    #[tokio::test]
    async fn seq_increments_per_delivery_within_account() {
        let router = router();
        let (tx, mut rx) = mpsc::channel(8);
        router
            .register(AccountKey::new("telegram", "alice"), tx)
            .await;
        for _ in 0..3 {
            router
                .deliver(
                    "telegram",
                    "alice",
                    "tg:1",
                    None,
                    ChannelMessageContent::Text { text: "x".into() },
                )
                .await
                .expect("deliver");
        }
        let mut seqs = Vec::new();
        for _ in 0..3 {
            let f = rx.recv().await.expect("frame");
            if let ChannelFrame::Outbound(o) = f {
                seqs.push(o.seq);
            }
        }
        assert_eq!(seqs, vec![seqs[0], seqs[0] + 1, seqs[0] + 2]);
    }

    #[tokio::test]
    async fn seq_persists_across_unregister_and_register() {
        // The seq counter is monotonic per account across
        // reconnects so `Resume{since_seq}` identifies a real point
        // in the stream. Restarting at 1 would defeat the whole point
        // of the replay buffer.
        let router = router();
        let key = AccountKey::new("telegram", "alice");
        let (tx1, _rx1) = mpsc::channel(8);
        router.register(key.clone(), tx1.clone()).await;
        let first = router
            .deliver(
                "telegram",
                "alice",
                "tg:1",
                None,
                ChannelMessageContent::Text { text: "x".into() },
            )
            .await
            .expect("deliver");

        router.unregister(&key, &tx1).await;
        let (tx2, mut rx2) = mpsc::channel(8);
        router.register(key.clone(), tx2).await;
        let seq = router
            .deliver(
                "telegram",
                "alice",
                "tg:1",
                None,
                ChannelMessageContent::Text { text: "y".into() },
            )
            .await
            .expect("deliver");
        assert_eq!(
            seq,
            first + 1,
            "seq continues from prior count after reconnect"
        );
        let _ = rx2.recv().await;
    }

    #[tokio::test]
    async fn deliver_returns_no_session_after_unregister() {
        // Unregister marks tx=None but keeps state alive. Until a new
        // register, deliveries fail with NoSession — agents never
        // block on adapter availability.
        let router = router();
        let key = AccountKey::new("telegram", "alice");
        let (tx, _rx) = mpsc::channel(8);
        router.register(key.clone(), tx.clone()).await;
        router.unregister(&key, &tx).await;
        let r = router
            .deliver(
                "telegram",
                "alice",
                "tg:1",
                None,
                ChannelMessageContent::Text { text: "x".into() },
            )
            .await;
        assert!(matches!(r, Err(DeliverError::NoSession(_))));
    }

    #[tokio::test]
    async fn replay_since_returns_frames_above_seq() {
        // Deliver three frames, simulate adapter ack of seq=1,
        // unregister + re-register, ask for replay since_seq=1 →
        // should get seqs 2 and 3 back in order.
        let router = router();
        let key = AccountKey::new("telegram", "alice");
        let (tx, mut rx) = mpsc::channel(8);
        router.register(key.clone(), tx.clone()).await;
        let mut delivered = Vec::new();
        for i in 0..3 {
            let seq = router
                .deliver(
                    "telegram",
                    "alice",
                    "tg:1",
                    None,
                    ChannelMessageContent::Text {
                        text: format!("m{i}"),
                    },
                )
                .await
                .expect("deliver");
            delivered.push(seq);
        }
        // Drain the in-flight frames the original tx received.
        for _ in 0..3 {
            let _ = rx.recv().await.expect("frame");
        }

        router.unregister(&key, &tx).await;
        router.register(key.clone(), tx.clone()).await;
        let replayed = router.replay_since(&key, delivered[0], &tx).await;
        let seqs: Vec<u64> = replayed
            .iter()
            .filter_map(|f| match f {
                ChannelFrame::Outbound(o) => Some(o.seq),
                _ => None,
            })
            .collect();
        assert_eq!(
            seqs,
            delivered[1..],
            "replay returns frames strictly after since_seq"
        );
    }

    #[tokio::test]
    async fn replay_since_unknown_key_returns_empty() {
        // Cold-start reconnect after gateway restart: account_state
        // doesn't exist yet, replay yields nothing instead of panicking.
        let router = router();
        let got = router
            .replay_since(&AccountKey::new("telegram", "ghost"), 42, &stranger())
            .await;
        assert!(got.is_empty());
    }

    fn channels_with(
        account: &str,
        dm_policy: DmPolicy,
        allow_from: &[&str],
    ) -> std::collections::BTreeMap<String, ChannelEntry> {
        let mut m = std::collections::BTreeMap::new();
        m.insert(
            "telegram".to_string(),
            ChannelEntry {
                accounts: vec![crate::config::ChannelAccount {
                    id: account.into(),
                    adapter_token_ref: "secret:channel:telegram:bot".into(),
                    dm_policy,
                    allow_from: allow_from.iter().map(|s| (*s).to_string()).collect(),
                    admins: Vec::new(),
                    bot_username: None,
                    group_policy: crate::config::GroupPolicy::Off,
                    allow_groups: Vec::new(),
                }],
            },
        );
        m
    }

    #[test]
    fn outbound_requires_binding_to_the_account() {
        let (a1, a2) = (lanting_core::AgentId::new(), lanting_core::AgentId::new());
        let bs = vec![binding(&a1.to_string(), "telegram", "bot")];
        let chs = channels_with("bot", DmPolicy::Open, &[]);
        assert_eq!(
            outbound_permitted(&bs, &chs, a2, "telegram", "bot", "123"),
            Err(OutboundRefusal::NotBound)
        );
        assert_eq!(
            outbound_permitted(&bs, &chs, a1, "telegram", "other-bot", "123"),
            Err(OutboundRefusal::NotBound)
        );
        assert_eq!(
            outbound_permitted(&bs, &chs, a1, "telegram", "bot", "123"),
            Ok(())
        );
    }

    #[test]
    fn outbound_matches_non_canonical_binding_ids() {
        let a1 = lanting_core::AgentId::new();
        let bs = vec![binding(&a1.to_string().to_uppercase(), "telegram", "bot")];
        let chs = channels_with("bot", DmPolicy::Open, &[]);
        assert_eq!(
            outbound_permitted(&bs, &chs, a1, "telegram", "bot", "123"),
            Ok(())
        );
    }

    #[test]
    fn outbound_under_allowlist_only_reaches_allowed_senders() {
        let a1 = lanting_core::AgentId::new();
        let bs = vec![binding(&a1.to_string(), "telegram", "bot")];
        let chs = channels_with("bot", DmPolicy::Allowlist, &["111"]);
        assert_eq!(
            outbound_permitted(&bs, &chs, a1, "telegram", "bot", "111"),
            Ok(())
        );
        assert_eq!(
            outbound_permitted(&bs, &chs, a1, "telegram", "bot", "999"),
            Err(OutboundRefusal::RecipientNotAllowed)
        );
    }

    #[test]
    fn outbound_to_unconfigured_account_is_refused() {
        let a1 = lanting_core::AgentId::new();
        let bs = vec![binding(&a1.to_string(), "telegram", "bot")];
        let chs = std::collections::BTreeMap::new();
        assert_eq!(
            outbound_permitted(&bs, &chs, a1, "telegram", "bot", "111"),
            Err(OutboundRefusal::UnknownAccount)
        );
    }

    #[tokio::test]
    async fn only_adapters_still_there_count_as_connected() {
        let router = router();
        let (live, _live_rx) = mpsc::channel(1);
        let (gone, gone_rx) = mpsc::channel(1);
        router
            .register(AccountKey::new("telegram", "a"), live)
            .await;
        router
            .register(AccountKey::new("telegram", "b"), gone)
            .await;
        drop(gone_rx);
        router
            .deliver(
                "telegram",
                "c",
                "tg:1",
                None,
                ChannelMessageContent::Text { text: "x".into() },
            )
            .await
            .ok();
        assert_eq!(router.connected().await, 1);
    }

    /// Tables of telegram accounts, each `(id, adapter_token_ref)`.
    fn tables_of(accounts: &[(&str, &str)]) -> ChannelTables {
        let mut channels = Channels::new();
        channels.insert(
            "telegram".into(),
            ChannelEntry {
                accounts: accounts
                    .iter()
                    .map(|(id, token_ref)| configured(id, token_ref))
                    .collect(),
            },
        );
        ChannelTables {
            channels,
            ..Default::default()
        }
    }

    /// A router for the telegram accounts the tests use.
    fn router() -> ChannelRouter {
        ChannelRouter::new(tables_of(&[
            ("alice", "secret:channel:telegram:alice"),
            ("alice-tg-bot", "secret:channel:telegram:alice-tg-bot"),
            ("bot", "secret:channel:telegram:bot"),
            ("a", "secret:channel:telegram:a"),
            ("b", "secret:channel:telegram:b"),
            ("c", "secret:channel:telegram:c"),
        ]))
    }

    fn text(
        router: &ChannelRouter,
        account: &str,
    ) -> impl Future<Output = Result<u64, DeliverError>> {
        router.deliver(
            "telegram",
            account,
            "tg:1",
            None,
            ChannelMessageContent::Text { text: "hi".into() },
        )
    }

    #[tokio::test]
    async fn a_dropped_account_s_session_closes_and_nothing_is_kept_for_it() {
        let router = router();
        let key = AccountKey::new("telegram", "bot");
        let (tx, mut rx) = mpsc::channel(4);
        assert!(router.register(key.clone(), tx.clone()).await);
        text(&router, "bot").await.expect("delivered");
        assert!(
            router
                .swap(tables_of(&[("alice", "secret:channel:telegram:alice")]))
                .is_some()
        );
        assert!(
            router.holds(&key, &tx).await.is_none(),
            "not let in by the tables now"
        );
        drop(tx);
        assert_eq!(router.close_ended().await, std::slice::from_ref(&key));
        assert!(matches!(rx.recv().await, Some(ChannelFrame::Outbound(_))));
        assert!(rx.recv().await.is_none(), "the session's queue ends");
        // Replies in flight and what its adapter says keep nothing for it.
        assert!(matches!(
            text(&router, "bot").await,
            Err(DeliverError::NotConfigured(_))
        ));
        router
            .note_sees_all(key.clone(), "tg:-1", Some(true), None)
            .await;
        router.note_open(&key, "tg:-1", true).await;
        assert_eq!(router.sees_all(&key, "tg:-1").await, None);
        assert!(!router.kept_open(&key, "tg:-1").await);
        assert_eq!(
            router.resume_point(&key, 9, &stranger()).await,
            9,
            "no seq kept"
        );
        // Another bot of the same name has none of the old one's replies.
        assert!(
            router
                .swap(tables_of(&[("bot", "secret:channel:telegram:other")]))
                .is_some()
        );
        let (next, _next_rx) = mpsc::channel(4);
        assert!(router.register(key.clone(), next.clone()).await);
        assert!(router.replay_since(&key, 0, &next).await.is_empty());
    }

    #[tokio::test]
    async fn a_new_token_s_session_outlives_the_close_of_the_old_one() {
        let router = router();
        let key = AccountKey::new("telegram", "bot");
        let (old, mut old_rx) = mpsc::channel(4);
        assert!(router.register(key.clone(), old.clone()).await);
        text(&router, "bot").await.expect("delivered");
        while old_rx.try_recv().is_ok() {}
        let rotated = "secret:channel:telegram:bot-2";
        assert!(router.swap(tables_of(&[("bot", rotated)])).is_some());
        // An upgrade let in by the old token that completes now is refused.
        let (late, _late_rx) = mpsc::channel(4);
        assert!(
            !router
                .register_as(
                    key.clone(),
                    late,
                    "secret:channel:telegram:bot",
                    false,
                    false
                )
                .await
        );
        // The adapter with the new token connects before the close runs.
        let (new, mut new_rx) = mpsc::channel(4);
        assert!(
            router
                .register_as(key.clone(), new.clone(), rotated, false, false)
                .await
        );
        drop(old);
        assert!(old_rx.recv().await.is_none(), "the old session ends");
        assert!(router.close_ended().await.is_empty());
        assert_eq!(
            router
                .holds(&key, &new)
                .await
                .expect("held")
                .token_ref(&key),
            Some(rotated),
            "held by the tables it was let in by"
        );
        assert!(
            router.replay_since(&key, 0, &new).await.is_empty(),
            "nothing kept for the old token goes to the new"
        );
        assert!(router.replay_more(&key, 0, &new).await.is_empty());
        text(&router, "bot")
            .await
            .expect("the new session takes replies");
        assert!(new_rx.recv().await.is_some());
    }

    #[tokio::test]
    async fn a_replay_a_new_token_ended_sends_nothing_more() {
        let router = router();
        let key = AccountKey::new("telegram", "bot");
        let (old, _old_rx) = mpsc::channel(8);
        router.register_resuming(key.clone(), old.clone()).await;
        text(&router, "bot").await.expect("kept for the replay");
        let first = router.replay_since(&key, 0, &old).await;
        assert_eq!(first.len(), 1);
        let rotated = "secret:channel:telegram:bot-2";
        assert!(router.swap(tables_of(&[("bot", rotated)])).is_some());
        // A reply for the bot the new token lets in, before its adapter is
        // connected.
        assert!(matches!(
            text(&router, "bot").await,
            Err(DeliverError::NoSession(_))
        ));
        assert!(
            router
                .replay_more(&key, seqs(&first)[0], &old)
                .await
                .is_empty(),
            "the old session's replay sends none of it"
        );
        assert!(router.replay_since(&key, 0, &old).await.is_empty());
        assert_eq!(
            router.resume_point(&key, u64::MAX / 2, &old).await,
            u64::MAX / 2
        );
        let (new, _new_rx) = mpsc::channel(8);
        assert!(
            router
                .register_as(key.clone(), new.clone(), rotated, true, false)
                .await
        );
        assert_eq!(
            router.replay_since(&key, 0, &new).await.len(),
            1,
            "it is for the new adapter"
        );
    }

    #[tokio::test]
    async fn a_reply_decided_before_a_new_token_is_not_sent() {
        let router = router();
        let key = AccountKey::new("telegram", "bot");
        let (old, mut old_rx) = mpsc::channel(4);
        assert!(router.register(key.clone(), old).await);
        let checked = router.tables();
        let rotated = "secret:channel:telegram:bot-2";
        assert!(router.swap(tables_of(&[("bot", rotated)])).is_some());
        let (new, mut new_rx) = mpsc::channel(4);
        assert!(
            router
                .register_as(key.clone(), new, rotated, false, false)
                .await
        );
        let sent = router
            .deliver_with(
                &checked,
                "telegram",
                "bot",
                "tg:1",
                None,
                ChannelMessageContent::Text { text: "hi".into() },
                Vec::new(),
                None,
                false,
                None,
            )
            .await;
        assert!(matches!(sent, Err(DeliverError::NotConfigured(_))));
        assert!(new_rx.try_recv().is_err(), "not to the new bot");
        assert!(old_rx.try_recv().is_err(), "nor to the old");
        assert!(router.kept(&key).await.is_empty(), "nor kept");
        text(&router, "bot")
            .await
            .expect("decided under the tables now, it goes");
        assert!(new_rx.try_recv().is_ok());
    }

    #[test]
    fn the_tables_run_with_are_not_swapped_again() {
        let router = router();
        assert!(router.swap((*router.tables()).clone()).is_none());
        let next = tables_of(&[("alice", "secret:channel:telegram:alice")]);
        assert!(router.swap(next.clone()).is_some());
        assert!(router.swap(next).is_none());
    }

    /// A chat app kept by the gateway: telegram account `id`, its token at
    /// `revision`.
    fn app(id: &str, revision: u64, paused: bool) -> DashboardAccount {
        DashboardAccount {
            channel: "telegram".into(),
            account: configured(id, &dashboard_token_ref("telegram", id)),
            agent_id: Some(format!("agent-of-{id}")),
            token_revision: revision,
            paused,
        }
    }

    #[tokio::test]
    async fn a_token_given_anew_under_the_same_name_ends_the_session() {
        let router = ChannelRouter::new(ChannelTables::default());
        let key = AccountKey::new("telegram", "app");
        assert!(router.swap_dashboard(vec![app("app", 1, false)]).is_some());
        let (tx, _rx) = mpsc::channel(4);
        assert!(router.register(key.clone(), tx.clone()).await);
        text(&router, "app").await.expect("delivered");
        let tables = router.tables();
        assert_eq!(
            tables.token(&key),
            Some(AdapterToken {
                reference: "secret:channel:telegram:app",
                revision: 1,
            })
        );

        assert!(router.swap_dashboard(vec![app("app", 2, false)]).is_some());
        assert_eq!(router.close_ended().await, std::slice::from_ref(&key));
        assert!(router.holds(&key, &tx).await.is_none());
        assert!(
            router.kept(&key).await.is_empty(),
            "nothing kept for the old token"
        );
        // Let in by the old token before the change, it is refused.
        let old = AdapterToken {
            reference: "secret:channel:telegram:app",
            revision: 1,
        };
        let (late, _late_rx) = mpsc::channel(4);
        assert!(
            !router
                .register_as(key.clone(), late, old, false, false)
                .await
        );
        // Paused, it is not run at all.
        assert!(router.swap_dashboard(vec![app("app", 2, true)]).is_some());
        assert!(router.tables().account("telegram", "app").is_none());
        assert!(router.tables().bindings.is_empty());
    }

    #[test]
    fn config_toml_s_account_wins_and_each_source_keeps_the_other() {
        let router = ChannelRouter::new(tables_of(&[("bot", "secret:channel:telegram:mine")]));
        assert!(
            router
                .swap_dashboard(vec![app("bot", 1, false), app("app", 1, false)])
                .is_some()
        );
        let tables = router.tables();
        let bot = AccountKey::new("telegram", "bot");
        assert_eq!(
            tables.token(&bot),
            Some(AdapterToken::from("secret:channel:telegram:mine"))
        );
        assert!(!tables.from_dashboard.contains_key(&bot));
        assert_eq!(
            agent_for_account(&tables.bindings, "telegram", "bot"),
            None,
            "the chat app under config.toml's name binds nothing"
        );
        assert_eq!(
            agent_for_account(&tables.bindings, "telegram", "app"),
            Some("agent-of-app")
        );
        assert_eq!(tables.channels["telegram"].accounts.len(), 2);

        // config.toml read again keeps the chat apps; they keep config.toml's.
        assert!(router.swap(ChannelTables::default()).is_some());
        let tables = router.tables();
        assert_eq!(
            tables.token_ref(&bot),
            Some("secret:channel:telegram:bot"),
            "without config.toml's, the chat app's runs"
        );
        assert!(tables.account("telegram", "app").is_some());
        assert!(router.swap_dashboard(Vec::new()).is_some());
        assert!(
            router
                .tables()
                .channels
                .values()
                .all(|e| e.accounts.is_empty())
        );
        assert!(router.config().channels.is_empty());

        // A `[[bindings]]` entry for a chat app's account wins over its agent.
        let mut config = ChannelTables::default();
        config.bindings.push(ChannelBindingConfig {
            agent_id: "bound-in-config".into(),
            channel: "telegram".into(),
            account_id: "app".into(),
        });
        let _ = router.swap(config);
        let _ = router.swap_dashboard(vec![app("app", 1, false)]);
        let tables = router.tables();
        assert_eq!(tables.bindings.len(), 1);
        assert_eq!(
            agent_for_account(&tables.bindings, "telegram", "app"),
            Some("bound-in-config")
        );
    }
}
