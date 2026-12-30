//! Identity resolution for incoming HTTP requests.
//!
//! This module resolves the *authorisation subject* of each request, from one
//! of three sources:
//!
//! 1. **The dashboard's login** ([`crate::login`]), when it is on: whoever
//!    signed in on the browser that calls the dashboard's port.
//! 2. **Identity header** (`trust_header.header`, default `X-User-ID`)
//!    — when `gateway.trust_header.enabled` is true (configured for
//!    deployments behind a reverse proxy that handles login). The header
//!    value is looked up in the `users` table, as an internal user id
//!    (when `match_user_id`, canonical form only) and then as an
//!    `external_id`; unknown subjects get `403` and are never
//!    provisioned on the fly.
//! 3. **Single-user loopback fallback** — when both are off, and for `listen`
//!    while the login is on,
//!    the gateway is bound to loopback only and every request is
//!    attributed to the bootstrap user (`users::ensure_default`). This
//!    is the dev / single-operator default; if the gateway is bound
//!    non-loopback without `trust_header.enabled = true`, startup
//!    refuses (see [`crate::main`] guard).
//!
//! The resolver is exposed as an axum [`FromRequestParts`] extractor
//! so each handler declares `user: AuthedUser` and gets a typed,
//! already-validated subject. Replaces the v0.5 `state.current_user`
//! single-user assumption.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::str::FromStr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{ConnectInfo, FromRef as _, FromRequestParts, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName};
use lanting_core::UserId;
use lanting_db::repo::users::{self, User};
use tracing::{debug, warn};

use crate::AppState;
use crate::api::ApiError;
use crate::config::TrustHeaderConfig;

pub const DEFAULT_HEADER: &str = "x-user-id";

/// Set by the dashboard proxy to the identity header name it filtered
/// requests for. A different name means it let other identity headers
/// through, so its request must not be trusted.
pub const FILTERED_FOR_HEADER: &str = "x-lanting-identity-header";

// Names a proxy or HTTP itself gives another meaning; carrying identity in
// one of them would break requests or let the client's value through.
const RESERVED_HEADERS: &[&str] = &[
    "authorization",
    "connection",
    "content-length",
    "cookie",
    "host",
    "keep-alive",
    "origin",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    FILTERED_FOR_HEADER,
];

#[derive(Debug, Clone)]
pub struct IdentityHeader {
    pub name: HeaderName,
    pub match_user_id: bool,
}

impl IdentityHeader {
    pub fn from_config(cfg: &TrustHeaderConfig) -> Result<Self, String> {
        let name = HeaderName::from_str(cfg.header.trim()).map_err(|_| {
            format!(
                "trust_header.header {:?} is not a valid header name",
                cfg.header
            )
        })?;
        if RESERVED_HEADERS.contains(&name.as_str()) {
            return Err(format!(
                "trust_header.header {:?} has its own meaning in HTTP; pick a dedicated header",
                cfg.header
            ));
        }
        // Internal ids are matched only on the default header unless the
        // operator opts in: SSO usernames may be chosen by the users.
        let match_user_id = cfg.match_user_id.unwrap_or(name.as_str() == DEFAULT_HEADER);
        Ok(Self {
            name,
            match_user_id,
        })
    }
}

/// `GET /auth/info`: the identity header name, so the dashboard proxy can
/// forward exactly that header, and the gateway version, so the dashboard
/// can show a mismatch. Not a secret, served without identity; but a browser
/// that is to sign in first is told that alone, and why signing in will not
/// last when it sends two session cookies.
pub async fn info(
    State(app): State<AppState>,
    caller: Option<axum::Extension<crate::login::Caller>>,
    headers: axum::http::HeaderMap,
) -> Json<serde_json::Value> {
    if let Some(axum::Extension(crate::login::Caller::Nobody)) = caller {
        if crate::login::two_sessions(&headers) {
            return Json(serde_json::json!({ "login": true, "two_sessions": true }));
        }
        return Json(serde_json::json!({ "login": true }));
    }
    Json(serde_json::json!({
        // The dashboard asks for a login of its own.
        "login": caller.is_some(),
        "identity_header": app.identity.name.as_str(),
        "trust_header": app.trusted_proxies.is_some(),
        "version": env!("CARGO_PKG_VERSION"),
        // A newer release, when the gateway looked and found one (#236).
        "newer_release": app.upgrade.checks.newer(),
    }))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IpCidr {
    network: IpAddr,
    prefix: u8,
}

impl IpCidr {
    pub fn covers_loopback(self) -> bool {
        self.contains(IpAddr::V4(Ipv4Addr::LOCALHOST))
            || self.contains(IpAddr::V6(Ipv6Addr::LOCALHOST))
    }

    pub fn overlaps(self, other: IpCidr) -> bool {
        let wider = if self.prefix <= other.prefix {
            self
        } else {
            other
        };
        let narrower = if self.prefix <= other.prefix {
            other
        } else {
            self
        };
        wider.contains(narrower.network)
    }

    pub fn contains(self, ip: IpAddr) -> bool {
        match (self.network, ip.to_canonical()) {
            (IpAddr::V4(net), IpAddr::V4(ip)) => prefix_matches(
                u128::from(u32::from(net)),
                u128::from(u32::from(ip)),
                self.prefix,
                32,
            ),
            (IpAddr::V6(net), IpAddr::V6(ip)) => {
                prefix_matches(u128::from(net), u128::from(ip), self.prefix, 128)
            }
            _ => false,
        }
    }
}

fn prefix_matches(net: u128, ip: u128, prefix: u8, width: u8) -> bool {
    if prefix == 0 {
        return true;
    }
    let shift = u32::from(width - prefix);
    (net >> shift) == (ip >> shift)
}

impl FromStr for IpCidr {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (addr, prefix) = match s.split_once('/') {
            Some((addr, prefix)) => (addr, Some(prefix)),
            None => (s, None),
        };
        let network = IpAddr::from_str(addr.trim())
            .map_err(|e| format!("invalid proxy address {s:?}: {e}"))?;
        let width: u8 = if network.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix {
            Some(p) => p
                .trim()
                .parse::<u8>()
                .ok()
                .filter(|p| *p <= width)
                .ok_or_else(|| format!("invalid prefix length in {s:?}"))?,
            None => width,
        };
        match (network, network.to_canonical()) {
            (IpAddr::V6(_), IpAddr::V4(v4)) if prefix >= 96 => Ok(Self {
                network: IpAddr::V4(v4),
                prefix: prefix - 96,
            }),
            (IpAddr::V6(_), IpAddr::V4(_)) => Err(format!(
                "IPv4-mapped entry {s:?} needs a prefix of at least 96"
            )),
            _ => Ok(Self { network, prefix }),
        }
    }
}

pub fn trusted_proxies(allowed: &[String]) -> Result<Vec<IpCidr>, String> {
    if allowed.is_empty() {
        return Ok(vec![
            IpCidr {
                network: IpAddr::V4(Ipv4Addr::new(127, 0, 0, 0)),
                prefix: 8,
            },
            IpCidr {
                network: IpAddr::V6(Ipv6Addr::LOCALHOST),
                prefix: 128,
            },
        ]);
    }
    allowed.iter().map(|s| IpCidr::from_str(s)).collect()
}

pub fn reject_agent_pool_overlap(proxies: &[IpCidr], agent_pool_cidr: &str) -> Result<(), String> {
    let pool = IpCidr::from_str(agent_pool_cidr)?;
    match proxies.iter().find(|p| p.overlaps(pool)) {
        Some(p) => Err(format!(
            "trust_header.allowed_proxies entry {p:?} overlaps network.agent_pool_cidr \
             {agent_pool_cidr}; agents in that pool could send a forged identity header"
        )),
        None => Ok(()),
    }
}

/// Whether the gateway takes what `peer` says of a request it passes on, its
/// path (`X-Forwarded-Prefix`) and its client (`X-Forwarded-For`): one of
/// `proxies` (`trust_header.allowed_proxies`) with `trust_header`, else this
/// host.
pub fn trusted_peer(proxies: Option<&[IpCidr]>, peer: IpAddr) -> bool {
    match proxies {
        Some(proxies) => proxies.iter().any(|net| net.contains(peer)),
        None => peer.to_canonical().is_loopback(),
    }
}

/// One address of `X-Forwarded-For` or `X-Real-IP`, with a port or in
/// brackets as some proxies write it; nothing but an address.
fn forwarded_address(hop: &str) -> Option<IpAddr> {
    let hop = hop.trim();
    let ip = IpAddr::from_str(hop)
        .ok()
        .or_else(|| SocketAddr::from_str(hop).ok().map(|addr| addr.ip()))
        .or_else(|| {
            hop.strip_prefix('[')
                .and_then(|h| h.strip_suffix(']'))
                .and_then(|h| Ipv6Addr::from_str(h).ok())
                .map(IpAddr::V6)
        })?;
    Some(ip.to_canonical())
}

/// The address of the client that sent a request, as far as the gateway can
/// vouch for it (issue #503). From a peer it does not trust ([`trusted_peer`]),
/// the peer's own. From a trusted one, `X-Forwarded-For` is read from the
/// right, as each proxy adds the address it was called from: the first
/// address that is not a trusted proxy's is the client's. Where that header
/// holds no such address, or one that is not an address before it, the
/// leftmost trusted one read is taken; without the header, `X-Real-IP`.
pub fn client_address(
    proxies: Option<&[IpCidr]>,
    peer: Option<IpAddr>,
    headers: &HeaderMap,
) -> Option<IpAddr> {
    let peer = peer?.to_canonical();
    if !trusted_peer(proxies, peer) {
        return Some(peer);
    }
    // `None` for a value that is not text, where reading from the right stops.
    let mut hops: Vec<Option<&str>> = Vec::new();
    for value in headers.get_all("x-forwarded-for") {
        match value.to_str() {
            Ok(value) => hops.extend(value.split(',').map(Some)),
            Err(_) => hops.push(None),
        }
    }
    if hops.is_empty() {
        let mut real = headers.get_all("x-real-ip").iter();
        return match (real.next(), real.next()) {
            (Some(value), None) => Some(
                value
                    .to_str()
                    .ok()
                    .and_then(forwarded_address)
                    .unwrap_or(peer),
            ),
            _ => Some(peer),
        };
    }
    let mut vouched = peer;
    for hop in hops.into_iter().rev() {
        let Some(ip) = hop.and_then(forwarded_address) else {
            break;
        };
        if !trusted_peer(proxies, ip) {
            return Some(ip);
        }
        vouched = ip;
    }
    Some(vouched)
}

/// How a request reached the gateway, where no one between could read it
/// ([`private_transport`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// Straight from this host.
    Loopback,
    /// Through a trusted proxy that took it over TLS.
    Tls,
}

/// The headers a proxy adds to a request it passes on.
const FORWARDING: &[&str] = &[
    "forwarded",
    "x-forwarded-for",
    "x-forwarded-host",
    "x-forwarded-proto",
    "x-real-ip",
];

/// Whether the gateway may send secrets in answer to a request (issue
/// #519): it came from this host's loopback, passed on by no proxy; or a
/// proxy it trusts ([`trusted_peer`]) passed it on and says, in
/// `X-Forwarded-Proto`, that every hop before took it over TLS (`https`).
/// The gateway serves plain HTTP itself, so a request from anywhere else
/// went over the network unencrypted. Why not, as the operator should read
/// it, otherwise.
///
/// # Errors
///
/// The request may have been read on its way.
pub fn private_transport(
    proxies: Option<&[IpCidr]>,
    peer: Option<IpAddr>,
    headers: &HeaderMap,
) -> Result<Transport, String> {
    let Some(peer) = peer.map(|p| p.to_canonical()) else {
        return Err("the gateway cannot tell where the connection came from".into());
    };
    let forwarded = FORWARDING.iter().any(|name| headers.contains_key(*name));
    if !forwarded {
        return if peer.is_loopback() {
            Ok(Transport::Loopback)
        } else {
            Err(format!(
                "the connection came from {peer} over plain HTTP, neither loopback nor TLS"
            ))
        };
    }
    if !trusted_peer(proxies, peer) {
        return Err(format!(
            "the connection was passed on by {peer}, which is not a proxy the gateway trusts \
             (trust_header.allowed_proxies), so what it says of TLS is not taken"
        ));
    }
    let mut schemes = Vec::new();
    for value in headers.get_all("x-forwarded-proto") {
        let Ok(value) = value.to_str() else {
            return Err("the proxy's X-Forwarded-Proto is not text".into());
        };
        schemes.extend(value.split(',').map(str::trim));
    }
    if schemes.is_empty() {
        return Err(
            "the proxy that passed the connection on did not say it took it over TLS \
             (no X-Forwarded-Proto: https)"
                .into(),
        );
    }
    match schemes
        .iter()
        .find(|s| !s.eq_ignore_ascii_case("https") && !s.eq_ignore_ascii_case("wss"))
    {
        None => Ok(Transport::Tls),
        Some(plain) => Err(format!(
            "the proxy that passed the connection on took it without TLS (X-Forwarded-Proto: \
             {plain})"
        )),
    }
}

/// The client address of a request ([`client_address`]); `None` where the
/// connection has none, as in tests.
#[derive(Debug, Clone, Copy, Default)]
pub struct ClientAddress(pub Option<IpAddr>);

impl ClientAddress {
    pub fn of(parts: &Parts, app: &AppState) -> Self {
        let peer = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ConnectInfo(addr)| addr.ip());
        Self(client_address(
            app.trusted_proxies.as_deref().map(Vec::as_slice),
            peer,
            &parts.headers,
        ))
    }

    /// As the audit log has it: the address in its usual form, or null.
    pub fn json(self) -> serde_json::Value {
        self.0
            .map_or(serde_json::Value::Null, |ip| ip.to_string().into())
    }
}

impl<S> FromRequestParts<S> for ClientAddress
where
    AppState: axum::extract::FromRef<S>,
    S: Send + Sync,
{
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let app: AppState = AppState::from_ref(state);
        Ok(Self::of(parts, &app))
    }
}

/// How long someone signed in through single sign-on makes no request
/// before their next is a sign-in again.
const SIGN_IN_GAP: Duration = Duration::from_secs(12 * 60 * 60);

/// How many addresses of one person [`SignIns`] keeps; past it, the one
/// seen longest ago is forgotten.
const SIGN_IN_ADDRESSES: usize = 8;

/// From where each person who signs in through single sign-on made requests,
/// and when last: `trust_header` has no session, so a request from an address
/// they made none from within [`SIGN_IN_GAP`] is taken for a sign-in. Several
/// addresses a person goes back and forth between (both IPv4 and IPv6, a NAT
/// with several exits, a relay) are each one sign-in. In memory: a restart
/// counts each person's next request again.
#[derive(Debug, Clone, Default)]
pub struct SignIns(Arc<Mutex<HashMap<UserId, Vec<(Option<IpAddr>, Instant)>>>>);

impl SignIns {
    /// Notes a request of `user` from `from` at `now`; whether it signs them in.
    pub fn note(&self, user: UserId, from: Option<IpAddr>, now: Instant) -> bool {
        let mut seen = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let addresses = seen.entry(user).or_default();
        addresses.retain(|&(_, at)| now.saturating_duration_since(at) < SIGN_IN_GAP);
        if let Some(known) = addresses.iter_mut().find(|(ip, _)| *ip == from) {
            known.1 = now;
            return false;
        }
        if addresses.len() >= SIGN_IN_ADDRESSES
            && let Some(oldest) = addresses
                .iter()
                .enumerate()
                .min_by_key(|(_, (_, at))| *at)
                .map(|(i, _)| i)
        {
            addresses.swap_remove(oldest);
        }
        addresses.push((from, now));
        true
    }
}

/// Resolved subject of an incoming request. Handlers take this as an
/// extractor parameter to know "who is calling".
#[derive(Debug, Clone)]
pub struct AuthedUser {
    pub id: UserId,
    pub display_name: String,
    /// May change what is the whole gateway's. With `trust_header` nobody:
    /// that is done in config.toml, on the host.
    pub operator: bool,
}

impl AuthedUser {
    pub fn of(u: User, operator: bool) -> Self {
        Self {
            id: u.id,
            display_name: u.display_name,
            operator,
        }
    }

    /// Refuses whoever may not change `what`, which is the whole gateway's.
    ///
    /// # Errors
    ///
    /// [`ApiError::Forbidden`].
    pub fn must_operate(&self, what: &str) -> Result<(), ApiError> {
        if self.operator {
            return Ok(());
        }
        Err(ApiError::Forbidden(format!(
            "{what}: only the gateway's operator changes this (with trust_header, in config.toml)"
        )))
    }
}

impl<S> FromRequestParts<S> for AuthedUser
where
    AppState: axum::extract::FromRef<S>,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let app: AppState = AppState::from_ref(state);
        resolve(parts, &app).await
    }
}

/// Plain function form so the WebSocket upgrade handler (which doesn't
/// use `FromRequestParts` because it owns its own parameter shape) can
/// share the same logic.
pub async fn resolve(parts: &Parts, app: &AppState) -> Result<AuthedUser, ApiError> {
    // The dashboard's port, while it asks for a login. A route open to
    // anyone gets nobody's identity either.
    match parts.extensions.get::<crate::login::Caller>() {
        Some(crate::login::Caller::SignedIn(user, _)) => return Ok(user.clone()),
        Some(crate::login::Caller::Nobody) => return Err(ApiError::Unauthorized),
        None => {}
    }

    // Pass 1: trusted header.
    if let Some(proxies) = app.trusted_proxies.as_deref() {
        let peer = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ConnectInfo(addr)| addr.ip());
        if !peer.is_some_and(|ip| proxies.iter().any(|net| net.contains(ip))) {
            debug!(
                ?peer,
                "rejecting request: peer is not in trust_header.allowed_proxies"
            );
            return Err(ApiError::Forbidden(
                "requests must arrive through the configured reverse proxy".into(),
            ));
        }
        let header = &app.identity.name;
        // Absent for proxies other than the dashboard, which set the
        // identity header themselves.
        let filtered_for_other = parts.headers.get_all(FILTERED_FOR_HEADER).iter().any(|v| {
            !v.as_bytes()
                .trim_ascii()
                .eq_ignore_ascii_case(header.as_str().as_bytes())
        });
        if filtered_for_other {
            return Err(ApiError::Forbidden(format!(
                "the dashboard proxy filtered this request for another identity header than \
                 {header}; it reloads the gateway's header name shortly"
            )));
        }
        let mut values = parts.headers.get_all(header).iter();
        let first = values.next();
        // A proxy that appends instead of replacing would leave the
        // client's own value in the request; refuse rather than guess.
        if values.next().is_some() {
            return Err(ApiError::Forbidden(format!(
                "{header} header sent more than once; the upstream proxy must replace it"
            )));
        }
        let raw = match first.map(|v| v.to_str().map(str::trim)) {
            Some(Ok(raw)) if !raw.is_empty() => Some(raw),
            Some(Err(_)) => {
                return Err(ApiError::Forbidden(format!(
                    "invalid {header} header value: only visible ASCII is accepted"
                )));
            }
            _ => None,
        };
        if let Some(raw) = raw {
            // Unknown and malformed values get the same Forbidden so a
            // probing client can't tell them apart.
            let user = lookup(app, raw).await?.ok_or_else(|| {
                ApiError::Forbidden(format!(
                    "no user provisioned for this {header} value; operator must run \
                     `lanting user add --external-id <value> --display-name \"...\"` \
                     before it is accepted"
                ))
            })?;
            if user.disabled {
                return Err(ApiError::Forbidden("this account is disabled".into()));
            }
            let from = ClientAddress::of(parts, app);
            if app.sign_ins.note(user.id, from.0, Instant::now()) {
                let db = app.db.clone();
                let details = serde_json::json!({
                    "by": "trust_header",
                    "browser": crate::api::login::browser(&parts.headers),
                    "ip": from.json(),
                });
                tokio::spawn(async move {
                    crate::audit::record_user_action(&db, user.id, "login.signed_in", details)
                        .await;
                });
            }
            return Ok(AuthedUser::of(user, false));
        }
        // trust_header on but no header present: refuse rather than
        // silently fall back to bootstrap. A misconfigured proxy
        // forgetting to set the header would otherwise grant every
        // anonymous caller the operator's identity.
        return Err(ApiError::Forbidden(format!(
            "{header} header missing; trust_header is enabled and the upstream \
             proxy must forward identity"
        )));
    }

    // Pass 2: single-user loopback fallback.
    //
    // We don't verify the connection is actually loopback here — the
    // startup guard in main.rs refuses to bind non-loopback without
    // trust_header on. So if we reach this branch, we know the only
    // way a request got here is over loopback (or the operator
    // disabled the guard, which we can't second-guess at runtime).
    //
    // Heads-up: a stray identity header in single-user mode is
    // ignored on purpose (the proxy isn't trusted), but we log it
    // because it usually means the operator forgot to enable
    // trust_header on a deployment that needs it.
    if parts.headers.contains_key(&app.identity.name) {
        warn!(
            header = %app.identity.name,
            "identity header present but trust_header is disabled — ignoring. \
             Set [trust_header] enabled = true if you're behind a proxy."
        );
    }
    let user = users::find_by_id(&app.db, app.bootstrap_user_id)
        .await?
        .ok_or_else(|| {
            ApiError::Internal(
                "single-user bootstrap row missing; database may be corrupted".into(),
            )
        })?;
    Ok(AuthedUser::of(user, true))
}

async fn lookup(app: &AppState, raw: &str) -> Result<Option<User>, ApiError> {
    // Only the canonical lowercase hyphenated form matches an internal id;
    // the parser also accepts braces, `urn:uuid:`, uppercase and bare hex.
    if app.identity.match_user_id
        && let Ok(id) = UserId::from_str(raw)
        && id.to_string() == raw
        && let Some(user) = users::find_by_id(&app.db, id).await?
    {
        return Ok(Some(user));
    }
    Ok(users::find_by_external_id(&app.db, raw).await?)
}

#[cfg(test)]
pub(crate) mod tests {
    #![allow(
        clippy::expect_used,
        clippy::unwrap_used,
        clippy::ignored_unit_patterns
    )]

    use super::*;
    use axum::http::Request;
    use lanting_db::connect_in_memory;
    use lanting_db::repo::users::{NewUser, create as create_user, create_with_id};
    use std::sync::Arc;

    const HEADER_NAME: &str = "x-user-id";

    /// Build an AppState with a real in-memory DB + a bootstrap user.
    /// Returns the state and the bootstrap user's ID.
    pub(crate) async fn state_with(trust: bool) -> (AppState, UserId) {
        use crate::agent_registry::AgentRegistry;
        use crate::webchat::WebChatRouter;
        use arc_swap::ArcSwap;
        use std::path::PathBuf;

        let pool = connect_in_memory().await.expect("db");
        let bootstrap = create_user(
            &pool,
            NewUser {
                display_name: "lanting",
            },
        )
        .await
        .expect("bootstrap")
        .id;

        // Stub out the rest of AppState's plumbing — these tests never
        // touch them, but Rust's struct-init makes us produce values.
        let dummy_path = PathBuf::from("/tmp/lanting-test-stub");
        let registry = AgentRegistry::new();
        let webchat_router = WebChatRouter::new();
        let cron_scheduler = crate::cron::CronScheduler::new(
            pool.clone(),
            registry.clone(),
            webchat_router.clone(),
            dummy_path.clone(),
        );
        let secrets = crate::secrets::SecretStore::new(pool.clone(), None);
        let people = crate::people::People::new(
            pool.clone(),
            registry.clone(),
            std::env::temp_dir().join("lanting-test-workspaces"),
        );
        let app = AppState {
            people,
            upgrade: Arc::new(crate::upgrade::Upgrade::idle()),
            channel_units: Arc::new(crate::channel_units::Units::idle()),
            db: pool,
            bootstrap_user_id: bootstrap,
            passwords: crate::login::Passwords::default(),
            trusted_proxies: trust.then(|| Arc::new(trusted_proxies(&[]).expect("loopback"))),
            sign_ins: SignIns::default(),
            identity: IdentityHeader::from_config(&TrustHeaderConfig::default()).expect("default"),
            local_access: Arc::default(),
            http: reqwest::Client::new(),
            registry,
            cron_scheduler,
            spawner: Arc::new(lanting_spawner::subprocess::SubprocessSpawner::new()),
            workspace_root: dummy_path.clone(),
            runtime_binary: dummy_path.clone(),
            init_binary: None,
            agent_socket_path: dummy_path,
            mounts: crate::packs::Mounts::new(
                Vec::new(),
                Vec::new(),
                crate::packs::Packs::new(
                    std::path::PathBuf::from("/nowhere/packs"),
                    0,
                    std::path::PathBuf::from("/"),
                ),
            ),
            shared_skills: Arc::new(std::path::PathBuf::from("/nowhere/shared-skills")),
            seccomp_allow_extra: Vec::new(),
            agent_dns: Vec::new(),
            channel_router: crate::channel_router::ChannelRouter::new(
                crate::channel_router::ChannelTables::default(),
            ),
            dm_reject_limiter: crate::api::channel::DmRejectLimiter::new(),
            invite_attempt_limiter: crate::api::channel::InviteAttemptLimiter::new(),
            webchat_router,
            allowed_origins: Arc::new(ArcSwap::from_pointee(Vec::new())),
            dashboard_urls: Arc::new(ArcSwap::from_pointee(Vec::new())),
            admin_rpc: crate::admin_rpc::AdminRpc::new(),
            start_locks: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            keyring: None,
            secrets,
            supervisor: crate::supervisor::Supervisor::new(
                crate::supervisor::RestartPolicy::default(),
                lanting_proto::LIVENESS_PING_INTERVAL,
            ),
            llm: Arc::new(crate::config::LlmConfig::default()),
            workspace_browse: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            tasks_enabled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            agents_memory: Arc::new(crate::agents_memory::Cap::none()),
            dreaming: Arc::new(arc_swap::ArcSwap::from_pointee(
                crate::dreaming::Defaults::default(),
            )),
            channel_texts: Arc::new(arc_swap::ArcSwap::from_pointee(Default::default())),
            transcription: Arc::new(arc_swap::ArcSwap::from_pointee(None)),
            video: Arc::new(arc_swap::ArcSwap::from_pointee(None)),
            images: Arc::new(arc_swap::ArcSwap::from_pointee(None)),
            models: Arc::new(arc_swap::ArcSwap::from_pointee(
                crate::model_catalog::ModelCatalog::default(),
            )),
            config_path: std::env::temp_dir()
                .join(format!("lanting-test-config-{}.toml", uuid::Uuid::now_v7())),
            models_write: Arc::new(tokio::sync::Mutex::new(())),
            search: Arc::new(crate::web_search::WebSearch::new(
                crate::config::SearchConfig::default(),
                &crate::config::LlmConfig::default(),
            )),
        };
        (app, bootstrap)
    }

    fn from_peer(mut parts: Parts, peer: &str) -> Parts {
        let addr: SocketAddr = peer.parse().expect("peer addr");
        parts.extensions.insert(ConnectInfo(addr));
        parts
    }

    fn parts_with_header(name: &str, value: &str) -> Parts {
        let req = Request::builder()
            .header(name, value)
            .body(())
            .expect("req");
        let (parts, _) = req.into_parts();
        from_peer(parts, "127.0.0.1:50000")
    }

    fn parts_no_header() -> Parts {
        let req = Request::builder().body(()).expect("req");
        let (parts, _) = req.into_parts();
        from_peer(parts, "127.0.0.1:50000")
    }

    #[tokio::test]
    async fn loopback_mode_returns_bootstrap_user() {
        let (app, bs) = state_with(false).await;
        let parts = parts_no_header();
        let resolved = resolve(&parts, &app).await.expect("ok");
        assert_eq!(resolved.id, bs);
    }

    #[tokio::test]
    async fn loopback_mode_ignores_x_user_id_with_warning() {
        // A stray header in loopback mode is ignored (the proxy isn't
        // trusted). The bootstrap user wins.
        let (app, bs) = state_with(false).await;
        let other = UserId::new();
        let parts = parts_with_header(HEADER_NAME, &other.to_string());
        let resolved = resolve(&parts, &app).await.expect("ok");
        assert_eq!(
            resolved.id, bs,
            "header must not override bootstrap in loopback mode"
        );
    }

    #[tokio::test]
    async fn trust_mode_requires_header() {
        let (app, _bs) = state_with(true).await;
        let parts = parts_no_header();
        let err = resolve(&parts, &app).await.expect_err("should fail");
        assert!(matches!(err, ApiError::Forbidden(_)), "{err:?}");
    }

    #[tokio::test]
    async fn trust_mode_rejects_unknown_user() {
        let (app, _bs) = state_with(true).await;
        let stranger = UserId::new();
        let parts = parts_with_header(HEADER_NAME, &stranger.to_string());
        let err = resolve(&parts, &app).await.expect_err("should fail");
        assert!(matches!(err, ApiError::Forbidden(_)), "{err:?}");
    }

    #[tokio::test]
    async fn trust_mode_resolves_known_user() {
        let (app, bs) = state_with(true).await;
        let parts = parts_with_header(HEADER_NAME, &bs.to_string());
        let resolved = resolve(&parts, &app).await.expect("ok");
        assert_eq!(resolved.id, bs);
    }

    #[tokio::test]
    async fn trust_mode_rejects_unknown_external_id() {
        let (app, _bs) = state_with(true).await;
        let parts = parts_with_header(HEADER_NAME, "not-a-uuid");
        let err = resolve(&parts, &app).await.expect_err("should fail");
        assert!(matches!(err, ApiError::Forbidden(_)), "{err:?}");
    }

    async fn add_external(app: &AppState, external_id: &str) -> UserId {
        create_with_id(&app.db, UserId::new(), "ext", Some(external_id))
            .await
            .expect("user")
            .id
    }

    fn with_header(app: &mut AppState, name: &str, match_user_id: Option<bool>) {
        app.identity = IdentityHeader::from_config(&TrustHeaderConfig {
            header: name.into(),
            match_user_id,
            ..TrustHeaderConfig::default()
        })
        .expect("header");
    }

    #[tokio::test]
    async fn trust_mode_resolves_external_id() {
        let (app, _bs) = state_with(true).await;
        let alice = add_external(&app, "alice@example.com").await;
        let parts = parts_with_header(HEADER_NAME, " alice@example.com ");
        assert_eq!(resolve(&parts, &app).await.expect("ok").id, alice);
        let other_case = parts_with_header(HEADER_NAME, "Alice@example.com");
        let err = resolve(&other_case, &app)
            .await
            .expect_err("case-sensitive");
        assert!(matches!(err, ApiError::Forbidden(_)), "{err:?}");
    }

    #[tokio::test]
    async fn non_canonical_user_id_is_refused() {
        let (app, bs) = state_with(true).await;
        let canonical = bs.to_string();
        let simple = canonical.replace('-', "");
        for raw in [
            canonical.to_uppercase(),
            format!("{{{canonical}}}"),
            format!("urn:uuid:{canonical}"),
            simple,
        ] {
            let parts = parts_with_header(HEADER_NAME, &raw);
            let err = resolve(&parts, &app).await.expect_err(&raw);
            assert!(matches!(err, ApiError::Forbidden(_)), "{raw}: {err:?}");
        }
    }

    #[tokio::test]
    async fn non_ascii_header_value_is_invalid_not_missing() {
        let (app, _bs) = state_with(true).await;
        let mut parts = parts_no_header();
        parts.headers.insert(
            HEADER_NAME,
            axum::http::HeaderValue::from_bytes("j\u{f6}rg".as_bytes()).expect("value"),
        );
        let err = resolve(&parts, &app).await.expect_err("non-ascii");
        assert!(
            matches!(&err, ApiError::Forbidden(m) if m.contains("invalid")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn custom_header_does_not_match_user_ids_by_default() {
        let (mut app, bs) = state_with(true).await;
        app.identity = IdentityHeader::from_config(&TrustHeaderConfig {
            header: "X-Forwarded-User".into(),
            ..TrustHeaderConfig::default()
        })
        .expect("header");
        assert!(!app.identity.match_user_id);
        let parts = parts_with_header("X-Forwarded-User", &bs.to_string());
        let err = resolve(&parts, &app).await.expect_err("internal id");
        assert!(matches!(err, ApiError::Forbidden(_)), "{err:?}");
        with_header(&mut app, "X-Forwarded-User", Some(true));
        let parts = parts_with_header("X-Forwarded-User", &bs.to_string());
        assert_eq!(resolve(&parts, &app).await.expect("opted in").id, bs);
    }

    #[tokio::test]
    async fn someone_who_left_is_not_let_in_by_the_proxy_s_word() {
        let (mut app, _bs) = state_with(true).await;
        with_header(&mut app, "X-Forwarded-User", None);
        let alice = add_external(&app, "alice").await;
        let parts = parts_with_header("X-Forwarded-User", "alice");
        assert!(!resolve(&parts, &app).await.expect("in").operator);
        lanting_db::repo::logins::set_disabled(&app.db, alice, true, true)
            .await
            .expect("disable");
        let err = resolve(&parts, &app).await.expect_err("left");
        assert!(matches!(err, ApiError::Forbidden(_)), "{err:?}");
    }

    #[tokio::test]
    async fn info_reports_the_identity_header() {
        let (mut app, _bs) = state_with(true).await;
        with_header(&mut app, "Remote-User", None);
        let Json(body) = info(State(app), None, axum::http::HeaderMap::new()).await;
        assert_eq!(body["identity_header"], "remote-user");
        assert_eq!(body["trust_header"], true);
        assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
    }

    #[tokio::test]
    async fn custom_header_name_is_used() {
        let (mut app, _bs) = state_with(true).await;
        with_header(&mut app, "X-Forwarded-User", None);
        let alice = add_external(&app, "alice").await;
        let parts = parts_with_header("X-Forwarded-User", "alice");
        assert_eq!(resolve(&parts, &app).await.expect("ok").id, alice);
        // The default header is not consulted once another one is set.
        let default_only = parts_with_header(HEADER_NAME, "alice");
        let err = resolve(&default_only, &app)
            .await
            .expect_err("wrong header");
        assert!(matches!(err, ApiError::Forbidden(_)), "{err:?}");
    }

    #[tokio::test]
    async fn custom_header_from_untrusted_peer_is_ignored() {
        let (mut app, _bs) = state_with(true).await;
        with_header(&mut app, "Remote-User", None);
        add_external(&app, "alice").await;
        let parts = from_peer(
            parts_with_header("Remote-User", "alice"),
            "203.0.113.7:40000",
        );
        let err = resolve(&parts, &app).await.expect_err("untrusted peer");
        assert!(matches!(err, ApiError::Forbidden(_)), "{err:?}");
    }

    #[tokio::test]
    async fn match_user_id_false_only_matches_external_ids() {
        let (mut app, bs) = state_with(true).await;
        with_header(&mut app, "X-Forwarded-User", Some(false));
        let parts = parts_with_header("X-Forwarded-User", &bs.to_string());
        let err = resolve(&parts, &app)
            .await
            .expect_err("internal id refused");
        assert!(matches!(err, ApiError::Forbidden(_)), "{err:?}");
        lanting_db::repo::users::set_external_id(&app.db, bs, Some("ops"))
            .await
            .expect("link");
        let parts = parts_with_header("X-Forwarded-User", "ops");
        assert_eq!(resolve(&parts, &app).await.expect("ok").id, bs);
    }

    #[tokio::test]
    async fn repeated_identity_header_is_refused() {
        let (app, bs) = state_with(true).await;
        let req = Request::builder()
            .header(HEADER_NAME, "intruder")
            .header(HEADER_NAME, bs.to_string())
            .body(())
            .expect("req");
        let (parts, _) = req.into_parts();
        let parts = from_peer(parts, "127.0.0.1:50000");
        let err = resolve(&parts, &app).await.expect_err("two values");
        assert!(matches!(err, ApiError::Forbidden(_)), "{err:?}");
    }

    #[tokio::test]
    async fn dashboard_filtering_for_another_header_is_refused() {
        let (mut app, _bs) = state_with(true).await;
        with_header(&mut app, "X-Authentik-Username", None);
        let alice = add_external(&app, "alice").await;
        let request = |filtered_for: Option<&str>| {
            let mut builder = Request::builder().header("X-Authentik-Username", "alice");
            if let Some(name) = filtered_for {
                builder = builder.header(FILTERED_FOR_HEADER, name);
            }
            let (parts, _) = builder.body(()).expect("req").into_parts();
            from_peer(parts, "127.0.0.1:50000")
        };
        // A dashboard still filtering for the name from before a rename.
        let err = resolve(&request(Some("x-forwarded-user")), &app)
            .await
            .expect_err("stale dashboard");
        assert!(matches!(err, ApiError::Forbidden(_)), "{err:?}");
        let ok = resolve(&request(Some("X-Authentik-Username")), &app).await;
        assert_eq!(ok.expect("current name").id, alice);
        let ok = resolve(&request(None), &app).await;
        assert_eq!(ok.expect("other proxies").id, alice);
    }

    #[test]
    fn invalid_header_name_is_rejected() {
        for name in [
            "X User",
            "Host",
            "cookie",
            "Authorization",
            "Connection",
            "Proxy-Authorization",
            "Keep-Alive",
            "Proxy-Connection",
            "X-Lanting-Identity-Header",
        ] {
            let cfg = TrustHeaderConfig {
                header: name.into(),
                ..TrustHeaderConfig::default()
            };
            assert!(IdentityHeader::from_config(&cfg).is_err(), "{name}");
        }
        let default = IdentityHeader::from_config(&TrustHeaderConfig::default()).expect("default");
        assert!(default.match_user_id);
    }

    #[tokio::test]
    async fn trust_mode_trims_whitespace() {
        let (app, bs) = state_with(true).await;
        let value = format!("  {bs}  ");
        let parts = parts_with_header(HEADER_NAME, &value);
        let resolved = resolve(&parts, &app).await.expect("ok");
        assert_eq!(resolved.id, bs);
    }

    #[tokio::test]
    async fn trust_mode_rejects_header_from_untrusted_peer() {
        let (app, bs) = state_with(true).await;
        let parts = from_peer(
            parts_with_header(HEADER_NAME, &bs.to_string()),
            "203.0.113.7:40000",
        );
        let err = resolve(&parts, &app).await.expect_err("untrusted peer");
        assert!(matches!(err, ApiError::Forbidden(_)), "{err:?}");
    }

    #[tokio::test]
    async fn trust_mode_rejects_request_without_peer_address() {
        let (app, bs) = state_with(true).await;
        let req = Request::builder()
            .header(HEADER_NAME, bs.to_string())
            .body(())
            .expect("req");
        let (parts, _) = req.into_parts();
        let err = resolve(&parts, &app).await.expect_err("no peer");
        assert!(matches!(err, ApiError::Forbidden(_)), "{err:?}");
    }

    #[test]
    fn cidr_contains_matches_prefix() {
        let net: IpCidr = "10.0.0.0/8".parse().expect("cidr");
        assert!(net.contains("10.255.1.2".parse().expect("ip")));
        assert!(!net.contains("11.0.0.1".parse().expect("ip")));
        let host: IpCidr = "192.0.2.10".parse().expect("bare ip");
        assert!(host.contains("192.0.2.10".parse().expect("ip")));
        assert!(!host.contains("192.0.2.11".parse().expect("ip")));
        let v6: IpCidr = "fd00::/8".parse().expect("v6 cidr");
        assert!(v6.contains("fd12::1".parse().expect("ip")));
        assert!(!v6.contains("10.0.0.1".parse().expect("ip")));
    }

    #[test]
    fn cidr_matches_ipv4_mapped_ipv6_peer() {
        let net: IpCidr = "127.0.0.0/8".parse().expect("cidr");
        assert!(net.contains("::ffff:127.0.0.1".parse().expect("mapped")));
    }

    #[test]
    fn cidr_rejects_invalid_entries() {
        assert!("10.0.0.0/33".parse::<IpCidr>().is_err());
        assert!("not-an-ip".parse::<IpCidr>().is_err());
        assert!("::1/129".parse::<IpCidr>().is_err());
    }

    #[test]
    fn empty_allowlist_trusts_loopback_only() {
        let proxies = trusted_proxies(&[]).expect("default");
        let trusted = |ip: &str| proxies.iter().any(|n| n.contains(ip.parse().expect("ip")));
        assert!(trusted("127.0.0.1"));
        assert!(trusted("::1"));
        assert!(!trusted("192.168.1.10"));
    }

    #[tokio::test]
    async fn custom_allowlist_trusts_listed_remote_proxy() {
        let (mut app, bs) = state_with(true).await;
        app.trusted_proxies = Some(Arc::new(
            trusted_proxies(&["10.0.0.0/8".to_string()]).expect("cidr"),
        ));
        let parts = from_peer(
            parts_with_header(HEADER_NAME, &bs.to_string()),
            "10.1.2.3:443",
        );
        assert_eq!(resolve(&parts, &app).await.expect("trusted").id, bs);
        let loopback = parts_with_header(HEADER_NAME, &bs.to_string());
        assert!(resolve(&loopback, &app).await.is_err());
    }

    #[test]
    fn cidr_edge_prefixes() {
        let any_v4: IpCidr = "0.0.0.0/0".parse().expect("cidr");
        assert!(any_v4.contains("203.0.113.9".parse().expect("ip")));
        assert!(!any_v4.contains("::1".parse().expect("ip")));
        let host_v6: IpCidr = "2001:db8::1/128".parse().expect("cidr");
        assert!(host_v6.contains("2001:db8::1".parse().expect("ip")));
        assert!(!host_v6.contains("2001:db8::2".parse().expect("ip")));
        let host_bits: IpCidr = "10.1.2.3/8".parse().expect("cidr");
        assert!(host_bits.contains("10.200.0.1".parse().expect("ip")));
    }

    #[test]
    fn ipv4_mapped_entries_are_canonicalised() {
        let mapped: IpCidr = "::ffff:10.0.0.0/104".parse().expect("mapped cidr");
        assert!(mapped.contains("10.5.5.5".parse().expect("ip")));
        assert!(mapped.contains("::ffff:10.5.5.5".parse().expect("ip")));
        assert!("::ffff:10.0.0.0/90".parse::<IpCidr>().is_err());
    }

    #[test]
    fn covers_loopback_detects_wide_ranges() {
        let covers = |s: &str| s.parse::<IpCidr>().expect("cidr").covers_loopback();
        assert!(covers("127.0.0.0/8"));
        assert!(covers("0.0.0.0/0"));
        assert!(covers("::/0"));
        assert!(covers("0.0.0.0/1"));
        assert!(!covers("10.0.0.0/8"));
        assert!(!covers("fd00::/8"));
    }

    #[test]
    fn allowlist_overlapping_agent_pool_is_rejected() {
        let wide = trusted_proxies(&["10.0.0.0/8".to_string()]).expect("cidr");
        assert!(reject_agent_pool_overlap(&wide, "10.42.0.0/16").is_err());
        let inside = trusted_proxies(&["10.42.7.0/24".to_string()]).expect("cidr");
        assert!(reject_agent_pool_overlap(&inside, "10.42.0.0/16").is_err());
        let separate = trusted_proxies(&["192.168.0.0/16".to_string()]).expect("cidr");
        assert!(reject_agent_pool_overlap(&separate, "10.42.0.0/16").is_ok());
        let loopback = trusted_proxies(&[]).expect("default");
        assert!(reject_agent_pool_overlap(&loopback, "10.42.0.0/16").is_ok());
    }

    #[tokio::test]
    async fn served_requests_carry_the_peer_address() {
        use axum::{Router, routing::get};

        let (app, bs) = state_with(true).await;
        let router = Router::new()
            .route(
                "/",
                get(|user: AuthedUser| async move { user.id.to_string() }),
            )
            .with_state(app);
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
            .expect("serve");
        });
        let resp = reqwest::Client::new()
            .get(format!("http://{addr}/"))
            .header(HEADER_NAME, bs.to_string())
            .send()
            .await
            .expect("request");
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        assert_eq!(resp.text().await.expect("body"), bs.to_string());
    }

    fn forwarded(lines: &[(&'static str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in lines {
            headers.append(*name, value.parse().expect("value"));
        }
        headers
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().expect("address")
    }

    #[test]
    fn secrets_go_only_over_loopback_or_tls_a_trusted_proxy_took() {
        let this_host = None;
        let none = HeaderMap::new();
        for peer in ["127.0.0.1", "::1", "::ffff:127.0.0.1"] {
            assert_eq!(
                private_transport(this_host, Some(ip(peer)), &none),
                Ok(Transport::Loopback),
                "{peer}"
            );
        }
        assert!(private_transport(this_host, None, &none).is_err());
        // Straight from the network: the gateway serves plain HTTP.
        let tls = forwarded(&[("x-forwarded-proto", "https")]);
        for headers in [&none, &tls] {
            let refused = private_transport(this_host, Some(ip("192.0.2.8")), headers)
                .expect_err("plain HTTP from the network");
            assert!(refused.contains("192.0.2.8"), "{refused}");
        }
        // Through a proxy on this host: what it says of TLS.
        assert_eq!(
            private_transport(this_host, Some(ip("127.0.0.1")), &tls),
            Ok(Transport::Tls)
        );
        for lines in [
            vec![("x-forwarded-for", "203.0.113.5")],
            vec![("x-real-ip", "203.0.113.5")],
            vec![("forwarded", "for=203.0.113.5;proto=https")],
            vec![("x-forwarded-proto", "http")],
            vec![("x-forwarded-proto", "https, http")],
            vec![
                ("x-forwarded-proto", "https"),
                ("x-forwarded-proto", "http"),
            ],
            vec![
                ("x-forwarded-for", "203.0.113.5"),
                ("x-forwarded-proto", ""),
            ],
        ] {
            assert!(
                private_transport(this_host, Some(ip("127.0.0.1")), &forwarded(&lines)).is_err(),
                "{lines:?}"
            );
        }
        assert_eq!(
            private_transport(
                this_host,
                Some(ip("::1")),
                &forwarded(&[
                    ("x-forwarded-for", "203.0.113.5, 10.0.0.2"),
                    ("x-forwarded-proto", "https, HTTPS"),
                ])
            ),
            Ok(Transport::Tls)
        );
        // Forwarded is not read, X-Forwarded-Proto beside it is.
        assert_eq!(
            private_transport(
                this_host,
                Some(ip("127.0.0.1")),
                &forwarded(&[
                    ("forwarded", "for=203.0.113.5;proto=http"),
                    ("x-forwarded-proto", "https"),
                ])
            ),
            Ok(Transport::Tls)
        );
        // A scheme that is not text is not https.
        let mut binary = HeaderMap::new();
        binary.append(
            "x-forwarded-proto",
            axum::http::HeaderValue::from_bytes(b"https\xff").expect("bytes"),
        );
        let refused =
            private_transport(this_host, Some(ip("127.0.0.1")), &binary).expect_err("not text");
        assert!(refused.contains("not text"), "{refused}");

        // Behind proxies of trust_header: only theirs.
        let proxies = trusted_proxies(&["10.0.0.0/8".to_string()]).expect("cidr");
        let behind = Some(proxies.as_slice());
        assert_eq!(
            private_transport(behind, Some(ip("10.0.0.2")), &tls),
            Ok(Transport::Tls)
        );
        assert!(private_transport(behind, Some(ip("10.0.0.2")), &none).is_err());
        let untrusted = private_transport(behind, Some(ip("192.0.2.8")), &tls)
            .expect_err("not a trusted proxy");
        assert!(untrusted.contains("192.0.2.8"), "{untrusted}");
        // This host is not among them: straight from it still is loopback,
        // and what it says of TLS is not taken.
        assert_eq!(
            private_transport(behind, Some(ip("127.0.0.1")), &none),
            Ok(Transport::Loopback)
        );
        assert!(private_transport(behind, Some(ip("127.0.0.1")), &tls).is_err());
    }

    #[test]
    fn the_client_is_the_rightmost_address_of_no_trusted_proxy() {
        let this_host = None;
        let two = forwarded(&[("x-forwarded-for", "198.51.100.1, 203.0.113.5")]);
        // What a peer not trusted says of the client is not taken.
        assert_eq!(
            client_address(this_host, Some(ip("192.0.2.8")), &two),
            Some(ip("192.0.2.8"))
        );
        // A proxy on this host added the address it was called from.
        for peer in ["127.0.0.1", "::1", "::ffff:127.0.0.1"] {
            assert_eq!(
                client_address(this_host, Some(ip(peer)), &two),
                Some(ip("203.0.113.5")),
                "{peer}"
            );
        }
        assert_eq!(client_address(this_host, None, &two), None);

        let proxies = trusted_proxies(&["10.0.0.0/8".to_string()]).expect("cidr");
        let behind = Some(proxies.as_slice());
        let peer = Some(ip("10.0.0.2"));
        for (lines, client) in [
            (vec!["198.51.100.1, 203.0.113.5, 10.0.0.7"], "203.0.113.5"),
            (vec!["198.51.100.1", "203.0.113.5, 10.0.0.7"], "203.0.113.5"),
            // Only proxies: the farthest one.
            (vec!["10.0.0.9, 10.0.0.7"], "10.0.0.9"),
            // Not an address: no further than the proxies before it.
            (vec!["203.0.113.5, unknown, 10.0.0.7"], "10.0.0.7"),
            (vec!["203.0.113.5, <script>"], "10.0.0.2"),
            (vec!["[2001:db8::1]:443"], "2001:db8::1"),
            (vec!["[2001:db8::2]"], "2001:db8::2"),
            (vec!["203.0.113.5:4711"], "203.0.113.5"),
            (vec!["::ffff:203.0.113.5"], "203.0.113.5"),
            // The proxies of trust_header are trusted, not this host.
            (vec!["203.0.113.5, 127.0.0.1"], "127.0.0.1"),
        ] {
            let headers = forwarded(
                &lines
                    .iter()
                    .map(|l| ("x-forwarded-for", *l))
                    .collect::<Vec<_>>(),
            );
            assert_eq!(
                client_address(behind, peer, &headers),
                Some(ip(client)),
                "{lines:?}"
            );
        }
        assert_eq!(
            client_address(behind, Some(ip("127.0.0.1")), &two),
            Some(ip("127.0.0.1")),
            "this host is not one of the proxies"
        );
        let mut garbled = HeaderMap::new();
        garbled.append("x-forwarded-for", "203.0.113.5".parse().expect("value"));
        garbled.append(
            "x-forwarded-for",
            axum::http::HeaderValue::from_bytes(b"\xff10.0.0.7").expect("bytes"),
        );
        assert_eq!(client_address(behind, peer, &garbled), peer);
    }

    #[test]
    fn x_real_ip_is_read_without_x_forwarded_for() {
        let real = forwarded(&[("x-real-ip", " 203.0.113.5 ")]);
        assert_eq!(
            client_address(None, Some(ip("127.0.0.1")), &real),
            Some(ip("203.0.113.5"))
        );
        assert_eq!(
            client_address(None, Some(ip("192.0.2.8")), &real),
            Some(ip("192.0.2.8"))
        );
        for odd in [
            forwarded(&[("x-real-ip", "somewhere")]),
            forwarded(&[("x-real-ip", "203.0.113.5"), ("x-real-ip", "198.51.100.1")]),
        ] {
            assert_eq!(
                client_address(None, Some(ip("127.0.0.1")), &odd),
                Some(ip("127.0.0.1"))
            );
        }
        let both = forwarded(&[
            ("x-real-ip", "198.51.100.1"),
            ("x-forwarded-for", "203.0.113.5"),
        ]);
        assert_eq!(
            client_address(None, Some(ip("127.0.0.1")), &both),
            Some(ip("203.0.113.5"))
        );
    }

    #[test]
    fn a_single_sign_on_sign_in_is_a_first_request_after_a_while_or_from_elsewhere() {
        let sign_ins = SignIns::default();
        let ada = UserId::new();
        let home = Some(ip("203.0.113.5"));
        let away = Some(ip("198.51.100.1"));
        let start = Instant::now();
        let at = |secs: u64| start + Duration::from_secs(secs);
        assert!(sign_ins.note(ada, home, at(0)));
        assert!(!sign_ins.note(ada, home, at(60)));
        assert!(
            sign_ins.note(UserId::new(), home, at(60)),
            "each person apart"
        );
        assert!(sign_ins.note(ada, away, at(120)));
        assert!(!sign_ins.note(ada, away, at(120 + SIGN_IN_GAP.as_secs() - 1)));
        let later = 120 + 2 * SIGN_IN_GAP.as_secs();
        assert!(sign_ins.note(ada, away, at(later)));
    }

    #[test]
    fn going_back_and_forth_between_addresses_is_a_sign_in_from_each() {
        let sign_ins = SignIns::default();
        let ada = UserId::new();
        let start = Instant::now();
        let at = |secs: u64| start + Duration::from_secs(secs);
        let (a, b) = (Some(ip("203.0.113.5")), Some(ip("2001:db8::5")));
        let noted = [a, b, a, b, a, b]
            .into_iter()
            .enumerate()
            .filter(|&(i, from)| sign_ins.note(ada, from, at(60 * i as u64)))
            .count();
        assert_eq!(noted, 2);

        // Only so many are kept: the one seen longest ago is forgotten.
        let bob = UserId::new();
        let many: Vec<Option<IpAddr>> = (1..=SIGN_IN_ADDRESSES + 1)
            .map(|i| Some(ip(&format!("198.51.100.{i}"))))
            .collect();
        for (i, &from) in many.iter().enumerate() {
            assert!(sign_ins.note(bob, from, at(i as u64)));
        }
        assert!(!sign_ins.note(bob, many[SIGN_IN_ADDRESSES], at(100)));
        assert!(sign_ins.note(bob, many[0], at(101)), "forgotten");
    }

    #[tokio::test]
    async fn a_single_sign_on_sign_in_is_audited_with_the_address() {
        let (app, _bs) = state_with(true).await;
        let alice = add_external(&app, "alice@example.com").await;
        let mut parts = parts_with_header(HEADER_NAME, "alice@example.com");
        parts
            .headers
            .insert("x-forwarded-for", "203.0.113.5".parse().expect("value"));
        for _ in 0..3 {
            assert_eq!(resolve(&parts, &app).await.expect("ok").id, alice);
        }
        let mut recorded: Vec<String> = Vec::new();
        for _ in 0..100 {
            recorded = sqlx::query_scalar(
                "SELECT json_extract(details, '$.ip') FROM audit_log \
                 WHERE action = 'login.signed_in' AND json_extract(details, '$.by') = 'trust_header'",
            )
            .fetch_all(&app.db)
            .await
            .expect("audit");
            if !recorded.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(recorded, ["203.0.113.5"], "once, with the client's address");
    }
}
