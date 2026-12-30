//! Which users of this host may use the management API without signing in.
//!
//! `listen`, and `dashboard_listen` where Lanting's own login is off, take
//! whoever reaches them for the operator, or with `trust_header` for the
//! proxy that says who is calling. Programs that are neither run on the same
//! host under users of their own: the chat apps' adapters, which handle what
//! strangers send, and wake-check scripts. So the gateway asks the kernel
//! which user opened the other end of each connection from this host
//! ([`Owner`]), and [`guard`] stands before the management API: it lets in
//! root, the gateway's own user, those who administer the host (the groups
//! `sudo` and `wheel`) and those `[local_access] users` names.
//!
//! With `trust_header` and no `users`, the proxy's user is not known: every
//! user is taken for it but those known to run what handles strangers' input
//! ([`handles_strangers`]), and the gateway says so as it starts.
//!
//! What needs no such trust stays open to every user: `/healthz`, the channel
//! protocol, which asks for an adapter's token, and the webhooks, which ask
//! for each one's secret. A connection from another host is none of this
//! module's: `trust_header.allowed_proxies` decides about it.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use axum::Json;
use axum::extract::connect_info::Connected;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse as _, Response};
use axum::serve::IncomingStream;
use serde::{Deserialize, Serialize};
use tokio::net::{TcpListener, TcpStream};
use tracing::warn;

use crate::AppState;

/// The uids systemd gives units with `DynamicUser=yes`, as the adapters the
/// gateway runs are.
const DYNAMIC_USERS: std::ops::RangeInclusive<u32> = 0xEF00..=0xFFEF;
/// How the users of Lanting's own helpers are named: the wake-checks', and
/// those the adapters' instructions create.
const HELPER_PREFIXES: &[&str] = &["lanting-", "havn-"];
/// The groups whose members may become root with sudo, as distributions set
/// it up: the gateway keeps nothing from them that they could not take.
const ADMIN_GROUPS: &[&str] = &["sudo", "wheel"];
/// In `[local_access] users`: every user of this host.
const EVERYONE: &str = "*";

/// `[local_access]`: hot-reloaded.
///
/// TOML form:
/// ```toml
/// [local_access]
/// users = ["www-data"]
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct LocalAccess {
    /// Users of this host, by name or uid, who may use the management API
    /// besides root, the gateway's own user and the host's administrators;
    /// `*` for every user.
    #[serde(deserialize_with = "names_or_uids")]
    pub users: Vec<String>,
}

/// Users as config.toml has them: a uid may be written as a number.
fn names_or_uids<'de, D: serde::Deserializer<'de>>(from: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(
        untagged,
        expecting = "a user of this host: a name in quotes, or a uid"
    )]
    enum User {
        Uid(u32),
        Name(String),
    }
    let users = Vec::<User>::deserialize(from)?;
    Ok(users
        .into_iter()
        .map(|user| match user {
            User::Uid(uid) => uid.to_string(),
            User::Name(name) => name,
        })
        .collect())
}

/// Who opened the other end of a connection, as the kernel says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Owner {
    /// A process on this host, of this user.
    User(u32),
    /// A process on this host, but the kernel did not say whose.
    Unknown,
    /// Another host.
    Elsewhere,
}

/// A connection to one of the gateway's ports: where it came from, and whose
/// it is, asked once, as it is accepted.
#[derive(Debug, Clone, Copy)]
pub struct Connection {
    pub addr: SocketAddr,
    pub owner: Owner,
}

impl Connected<IncomingStream<'_, TcpListener>> for Connection {
    fn connect_info(stream: IncomingStream<'_, TcpListener>) -> Self {
        let addr = *stream.remote_addr();
        Self {
            addr,
            owner: owner_of(stream.io(), addr),
        }
    }
}

/// Gives each request the address ([`ConnectInfo<SocketAddr>`]) and the
/// [`Owner`] of its [`Connection`].
pub async fn known_connection(mut request: Request, next: Next) -> Response {
    let connection = request
        .extensions()
        .get::<ConnectInfo<Connection>>()
        .map(|ConnectInfo(connection)| *connection);
    if let Some(Connection { addr, owner }) = connection {
        request.extensions_mut().insert(ConnectInfo(addr));
        request.extensions_mut().insert(owner);
    }
    next.run(request).await
}

/// Whose socket is at the other end of `stream`, which came from `peer`.
///
/// The kernel is asked for the socket that has the two addresses the other
/// way round. One its process closed already is nobody's, and the kernel
/// reports it as root's: it has no inode, by which it is told. The addresses
/// could be another process's by the time they are looked up, had the first
/// gone; they are not while this end still holds them, which is checked
/// after the look.
fn owner_of(stream: &TcpStream, peer: SocketAddr) -> Owner {
    let Ok(here) = stream.local_addr() else {
        return Owner::Unknown;
    };
    judged(
        sock_diag(peer, here),
        || proc_net(peer, here),
        || held(stream),
        || from_this_host(peer, here),
    )
}

/// Whether a connection from `peer` to `here`, this end's address, was made
/// on this host: nothing else reaches loopback.
fn from_this_host(peer: SocketAddr, here: SocketAddr) -> bool {
    here.ip().to_canonical().is_loopback() || on_this_host(peer.ip())
}

/// The [`Owner`], by what `sock_diag` answered; where it knows no such
/// socket, or cannot be asked, by what `/proc/net` says. A kernel without
/// `tcp_diag` answers as one that has no such socket does, so for a
/// connection from this host its "none" is never taken alone.
fn judged(
    diag: io::Result<Found>,
    proc: impl FnOnce() -> io::Result<Found>,
    held: impl Fn() -> bool,
    here: impl FnOnce() -> bool,
) -> Owner {
    let found = match diag {
        Ok(Found::None) | Err(_) => {
            if !here() {
                return Owner::Elsewhere;
            }
            // One that is gone already is in no table either.
            if !held() {
                return Owner::Unknown;
            }
            proc()
        }
        found => found,
    };
    match found {
        Ok(Found::Of(uid)) if held() => Owner::User(uid),
        _ => Owner::Unknown,
    }
}

/// A socket looked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Found {
    /// A process of this user holds it.
    Of(u32),
    /// It is there, but no process holds it, or it is not connected.
    Unheld,
    None,
}

const TCP_ESTABLISHED: u8 = 1;
const TCP_FIN_WAIT1: u8 = 4;
const TCP_FIN_WAIT2: u8 = 5;
const TCP_CLOSE_WAIT: u8 = 8;

/// The states the other end of an accepted connection is in while a process
/// holds it: not that of one that still tries to connect from its addresses.
const fn connected(state: u8) -> bool {
    matches!(state, TCP_ESTABLISHED | TCP_FIN_WAIT1 | TCP_FIN_WAIT2)
}

/// Whether this end of the connection still stands, so that no other can
/// have its addresses.
fn held(stream: &TcpStream) -> bool {
    // `tcpi_state`, the first byte of `struct tcp_info`.
    let mut info = [0_u8; 4];
    let Ok(mut len) = libc::socklen_t::try_from(info.len()) else {
        return false;
    };
    // SAFETY: `stream` is an open socket; `info` and `len` are valid for
    // writes of the sizes said, and the kernel writes at most `len` bytes.
    let got = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::IPPROTO_TCP,
            libc::TCP_INFO,
            info.as_mut_ptr().cast(),
            &raw mut len,
        )
    };
    got == 0 && matches!(info[0], TCP_ESTABLISHED | TCP_CLOSE_WAIT)
}

const SOCK_DIAG_BY_FAMILY: u16 = 20;
/// `struct nlmsghdr`.
const NETLINK_HEADER: usize = 16;
/// `struct inet_diag_req_v2`.
const DIAG_REQUEST: usize = 56;
/// `struct inet_diag_msg`, and where in it the uid and the inode are.
const DIAG_ANSWER: usize = 72;
const DIAG_UID: usize = 64;
const DIAG_INODE: usize = 68;

/// The TCP socket from `of` to `to`, from the kernel's `sock_diag`, asked
/// for that one socket.
fn sock_diag(of: SocketAddr, to: SocketAddr) -> io::Result<Found> {
    // SAFETY: no pointers; the descriptor returned is this process's own.
    let socket = unsafe {
        let fd = libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            libc::NETLINK_SOCK_DIAG,
        );
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        OwnedFd::from_raw_fd(fd)
    };
    let request = diag_request(of, to);
    // Unaddressed, netlink sends to the kernel.
    // SAFETY: `request` is valid for reads of its length.
    let sent = unsafe {
        libc::send(
            socket.as_raw_fd(),
            request.as_ptr().cast(),
            request.len(),
            0,
        )
    };
    if sent < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // The kernel has answered by the time it was sent.
    let mut answer = [0_u8; 512];
    // SAFETY: `answer` is valid for writes of its length.
    let got = unsafe {
        libc::recv(
            socket.as_raw_fd(),
            answer.as_mut_ptr().cast(),
            answer.len(),
            0,
        )
    };
    let got = usize::try_from(got).map_err(|_| std::io::Error::last_os_error())?;
    diag_answer(answer.get(..got).unwrap_or_default())
}

fn diag_request(of: SocketAddr, to: SocketAddr) -> Vec<u8> {
    let (from_ip, to_ip) = (of.ip().to_canonical(), to.ip().to_canonical());
    // An IPv4 connection is found as one, whatever sockets its ends use.
    let family = match (from_ip, to_ip) {
        (IpAddr::V4(_), IpAddr::V4(_)) => libc::AF_INET,
        _ => libc::AF_INET6,
    };
    let bytes = |ip: IpAddr| -> [u8; 16] {
        match ip {
            IpAddr::V4(ip) => {
                let mut out = [0; 16];
                out[..4].copy_from_slice(&ip.octets());
                out
            }
            IpAddr::V6(ip) => ip.octets(),
        }
    };
    let scope = match of {
        SocketAddr::V6(of) => of.scope_id(),
        SocketAddr::V4(_) => 0,
    };
    let mut out = Vec::with_capacity(NETLINK_HEADER + DIAG_REQUEST);
    let length = u32::try_from(NETLINK_HEADER + DIAG_REQUEST).unwrap_or_default();
    out.extend_from_slice(&length.to_ne_bytes());
    out.extend_from_slice(&SOCK_DIAG_BY_FAMILY.to_ne_bytes());
    out.extend_from_slice(&1_u16.to_ne_bytes()); // NLM_F_REQUEST
    out.extend_from_slice(&[0; 8]); // sequence, port
    out.push(u8::try_from(family).unwrap_or_default());
    out.push(6); // IPPROTO_TCP
    out.extend_from_slice(&[0; 2]);
    out.extend_from_slice(&u32::MAX.to_ne_bytes()); // every state
    out.extend_from_slice(&of.port().to_be_bytes());
    out.extend_from_slice(&to.port().to_be_bytes());
    out.extend_from_slice(&bytes(from_ip));
    out.extend_from_slice(&bytes(to_ip));
    out.extend_from_slice(&scope.to_ne_bytes());
    out.extend_from_slice(&[0xFF; 8]); // INET_DIAG_NOCOOKIE
    out
}

fn diag_answer(answer: &[u8]) -> io::Result<Found> {
    let cut = || std::io::Error::other("sock_diag gave no whole answer");
    let kind = answer
        .get(4..6)
        .and_then(|b| b.try_into().ok())
        .map(u16::from_ne_bytes)
        .ok_or_else(cut)?;
    let body = answer.get(NETLINK_HEADER..).ok_or_else(cut)?;
    let word = |at: usize| {
        body.get(at..at + 4)
            .and_then(|b| b.try_into().ok())
            .map(u32::from_ne_bytes)
            .ok_or_else(cut)
    };
    if i32::from(kind) == libc::NLMSG_ERROR {
        let error = word(0)?.cast_signed().saturating_neg();
        return if error == libc::ENOENT {
            Ok(Found::None)
        } else {
            Err(std::io::Error::from_raw_os_error(error))
        };
    }
    if kind != SOCK_DIAG_BY_FAMILY || body.len() < DIAG_ANSWER {
        return Err(cut());
    }
    let state = body.get(1).copied().unwrap_or_default();
    // The kernel reads the uid before the inode: with an inode, the socket
    // was still a process's when its uid was read.
    if connected(state) && word(DIAG_INODE)? != 0 {
        Ok(Found::Of(word(DIAG_UID)?))
    } else {
        Ok(Found::Unheld)
    }
}

/// As [`sock_diag`], from `/proc/net/tcp` and `tcp6`. Read twice: a socket
/// that still has its inode the second time had its process when the uid was
/// read the first.
fn proc_net(of: SocketAddr, to: SocketAddr) -> io::Result<Found> {
    let read = || -> io::Result<Option<(u32, u64)>> {
        let four = std::fs::read_to_string("/proc/net/tcp")?;
        if let Some(found) = in_table(&four, of, to) {
            return Ok(Some(found));
        }
        // Not there where IPv6 is off.
        let six = std::fs::read_to_string("/proc/net/tcp6").unwrap_or_default();
        Ok(in_table(&six, of, to))
    };
    let first = read()?;
    Ok(match first {
        Some((uid, _)) if first == read()? => Found::Of(uid),
        _ => Found::None,
    })
}

/// The uid and inode of the socket from `of` to `to` in a table of
/// `/proc/net/tcp`'s form.
fn in_table(table: &str, of: SocketAddr, to: SocketAddr) -> Option<(u32, u64)> {
    let whole = |a: SocketAddr| (a.ip().to_canonical(), a.port());
    table.lines().skip(1).find_map(|line| {
        let mut fields = line.split_whitespace().skip(1);
        let (from, dest) = (fields.next()?, fields.next()?);
        let state = u8::from_str_radix(fields.next()?, 16).ok()?;
        if table_address(from)? != whole(of) || table_address(dest)? != whole(to) {
            return None;
        }
        let uid = fields.nth(3)?.parse().ok()?;
        let inode = fields.nth(1)?.parse().ok()?;
        (connected(state) && inode != 0).then_some((uid, inode))
    })
}

/// An address as `/proc/net/tcp` writes it: each 32 bits of it, in network
/// order in memory, as a number of this machine's in hexadecimal.
fn table_address(text: &str) -> Option<(IpAddr, u16)> {
    let (ip, port) = text.split_once(':')?;
    let port = u16::from_str_radix(port, 16).ok()?;
    let mut bytes = Vec::with_capacity(16);
    for at in (0..ip.len()).step_by(8) {
        let word = u32::from_str_radix(ip.get(at..at + 8)?, 16).ok()?;
        bytes.extend_from_slice(&word.to_ne_bytes());
    }
    let ip = match <[u8; 4]>::try_from(bytes.as_slice()) {
        Ok(four) => IpAddr::from(four),
        Err(_) => IpAddr::from(<[u8; 16]>::try_from(bytes.as_slice()).ok()?),
    };
    Some((ip.to_canonical(), port))
}

/// Whether `ip` is an address of this host; so, too, when it cannot be told.
fn on_this_host(ip: IpAddr) -> bool {
    let ip = ip.to_canonical();
    if ip.is_loopback() {
        return true;
    }
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: `list` is valid for a write; it is freed below.
    if unsafe { libc::getifaddrs(&raw mut list) } != 0 {
        return true;
    }
    let mut found = false;
    let mut at = list;
    while !at.is_null() && !found {
        // SAFETY: `at` is an entry of the list getifaddrs made, not freed yet;
        // `ifa_addr`, when not null, is a socket address of its family's type.
        unsafe {
            let entry = &*at;
            if !entry.ifa_addr.is_null() {
                let own = match i32::from((*entry.ifa_addr).sa_family) {
                    libc::AF_INET => {
                        let four =
                            std::ptr::read_unaligned(entry.ifa_addr.cast::<libc::sockaddr_in>());
                        Some(IpAddr::from(four.sin_addr.s_addr.to_ne_bytes()))
                    }
                    libc::AF_INET6 => {
                        let six =
                            std::ptr::read_unaligned(entry.ifa_addr.cast::<libc::sockaddr_in6>());
                        Some(IpAddr::from(six.sin6_addr.s6_addr))
                    }
                    _ => None,
                };
                found = own == Some(ip);
            }
            at = entry.ifa_next;
        }
    }
    // SAFETY: the list getifaddrs made, freed once.
    unsafe { libc::freeifaddrs(list) };
    found
}

/// What the host's user database says of a uid.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Account {
    name: Option<String>,
    /// In one of [`ADMIN_GROUPS`].
    admin: bool,
}

/// The most a call may ask for to hold an entry of the user database.
const ENTRY_MOST: usize = 1 << 20;

/// `ask`ed with more and more room until its entry fits; `None` when there is
/// no such entry.
///
/// # Errors
///
/// The database could not be read: whether there is one is not known.
fn entry_of<T>(
    mut ask: impl FnMut(&mut [u8]) -> (libc::c_int, Option<T>),
) -> io::Result<Option<T>> {
    let mut buf = vec![0_u8; 16 * 1024];
    loop {
        match ask(&mut buf) {
            (0, entry) => return Ok(entry),
            (libc::EINTR, _) => {}
            (libc::ERANGE, _) if buf.len() < ENTRY_MOST => buf.resize(buf.len() * 2, 0),
            (error, _) => return Err(io::Error::from_raw_os_error(error)),
        }
    }
}

/// `uid` in the host's user database; without a name when it has none there.
///
/// # Errors
///
/// The database could not be read, so nothing is known of `uid`.
fn account(uid: u32) -> io::Result<Account> {
    let found = entry_of(|buf| {
        let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        // SAFETY: the pointers are valid for the call, `buf` for its length.
        // With a result, `entry` is filled in and its name a C string in
        // `buf`, copied here.
        unsafe {
            let error = libc::getpwuid_r(
                uid,
                entry.as_mut_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                &raw mut result,
            );
            let found = (error == 0 && !result.is_null()).then(|| {
                let entry = entry.assume_init();
                (
                    std::ffi::CStr::from_ptr(entry.pw_name).to_owned(),
                    entry.pw_gid,
                )
            });
            (error, found)
        }
    })?;
    let Some((name, gid)) = found else {
        return Ok(Account::default());
    };
    let groups = groups_of(&name, gid)?;
    let mut admin = false;
    for group in ADMIN_GROUPS {
        admin |= group_id(group)?.is_some_and(|gid| groups.contains(&gid));
    }
    Ok(Account {
        // As it is, so that a name that is not text is still seen to start
        // as a helper's does.
        name: Some(name.to_string_lossy().into_owned()),
        admin,
    })
}

/// The groups of the user `name`, whose own is `gid`.
fn groups_of(name: &std::ffi::CStr, gid: libc::gid_t) -> io::Result<Vec<libc::gid_t>> {
    // As many as the kernel lets a process have.
    let mut groups = vec![0; 65_536];
    let mut count = libc::c_int::try_from(groups.len()).unwrap_or_default();
    // SAFETY: `groups` is valid for writes of `count` ids.
    let listed =
        unsafe { libc::getgrouplist(name.as_ptr(), gid, groups.as_mut_ptr(), &raw mut count) };
    if listed < 0 {
        return Err(io::Error::other("the user's groups could not be listed"));
    }
    groups.truncate(usize::try_from(count).unwrap_or_default());
    Ok(groups)
}

/// The id of the group `name`; `None` when there is no such group.
fn group_id(name: &str) -> io::Result<Option<libc::gid_t>> {
    let name = std::ffi::CString::new(name)?;
    entry_of(|buf| {
        let mut entry = std::mem::MaybeUninit::<libc::group>::uninit();
        let mut result: *mut libc::group = std::ptr::null_mut();
        // SAFETY: the pointers are valid for the call, `buf` for its length;
        // with a result, `entry` is filled in.
        unsafe {
            let error = libc::getgrnam_r(
                name.as_ptr(),
                entry.as_mut_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                &raw mut result,
            );
            let found = (error == 0 && !result.is_null()).then(|| entry.assume_init().gr_gid);
            (error, found)
        }
    })
}

/// Whether `uid` is one that adapters or wake-checks run as: a dynamic
/// user, or one named as a helper of Lanting's. It may be another program's.
fn handles_strangers(uid: u32, account: &Account) -> bool {
    DYNAMIC_USERS.contains(&uid)
        || account
            .name
            .as_deref()
            .is_some_and(|name| HELPER_PREFIXES.iter().any(|p| name.starts_with(p)))
}

/// Whether the user `uid`, neither root nor the gateway's own, may use the
/// management API; why not, and what to do, when not. `account` is what the
/// user database says of them: when it could not be read, only a uid that is
/// listed lets in.
fn allowed(
    uid: u32,
    account: &io::Result<Account>,
    access: &LocalAccess,
    trust_header: bool,
) -> Result<(), String> {
    if access
        .users
        .iter()
        .any(|user| user == EVERYONE || *user == uid.to_string())
    {
        return Ok(());
    }
    let account = account.as_ref().map_err(|e| {
        format!(
            "the gateway could not look up the user with uid {uid} of its host ({e}), so it does \
             not let them use its management API: run the command as root (sudo)"
        )
    })?;
    let listed = access
        .users
        .iter()
        .any(|user| Some(user) == account.name.as_ref());
    let helper = handles_strangers(uid, account);
    let taken_for_the_proxy = trust_header && access.users.is_empty() && !helper;
    if listed || account.admin || taken_for_the_proxy {
        return Ok(());
    }
    let who = match &account.name {
        Some(name) => format!("the user {name} (uid {uid})"),
        None => format!("the uid {uid}"),
    };
    if account.name.as_deref() == Some(crate::cron::WAKECHECK_USERNAME) {
        return Err(format!(
            "{who} of the gateway's host may not use its management API: wake-check scripts run \
             as this user"
        ));
    }
    if DYNAMIC_USERS.contains(&uid) {
        return Err(format!(
            "{who} of the gateway's host may not use its management API: systemd gives such uids \
             to units with DynamicUser=yes, as chat apps' adapters are, and an adapter needs \
             /api/v1/channel only. A reverse proxy needs a user of its own (User= in its unit), \
             listed under [local_access] in the gateway's config.toml"
        ));
    }
    let user = account.name.clone().unwrap_or_else(|| uid.to_string());
    if helper {
        return Err(format!(
            "{who} of the gateway's host may not use its management API: chat apps' adapters have \
             users named so, and an adapter needs /api/v1/channel only. If it is another \
             program's, such as a reverse proxy's, add it to users under [local_access] in the \
             gateway's config.toml: users = [\"{user}\"]"
        ));
    }
    Err(format!(
        "{who} of the gateway's host may not use its management API. Run the command as root \
         (sudo), or open the SSH tunnel as root or as a member of the group sudo or wheel. To \
         let this user in (a reverse proxy's, say, never a chat app adapter's), add it to users \
         under [local_access] in the gateway's config.toml: users = [\"{user}\"]; it applies \
         without a restart"
    ))
}

/// How often a refusal of one user is logged.
const SAID_EVERY: Duration = Duration::from_secs(60);

/// When the refusals of each user were last logged, and how many were not
/// since. A user can only be refused as itself, so there are few.
#[derive(Debug, Default)]
struct Said(HashMap<Owner, (Instant, u64)>);

impl Said {
    /// Whether to log a refusal of `owner` at `now`, and then how many went
    /// unlogged before it.
    fn due(&mut self, owner: Owner, now: Instant) -> Option<u64> {
        if let Some((last, unsaid)) = self.0.get_mut(&owner)
            && now.saturating_duration_since(*last) < SAID_EVERY
        {
            *unsaid += 1;
            return None;
        }
        let before = self.0.insert(owner, (now, 0));
        Some(before.map_or(0, |(_, unsaid)| unsaid))
    }
}

static SAID: LazyLock<Mutex<Said>> = LazyLock::new(Mutex::default);

/// Stands before the management API: refuses a connection from this host
/// whose user may not use it. On the dashboard's port, whoever the login let
/// in, or shows only the sign-in page, is the login's to judge.
pub async fn guard(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let path = request.uri().path();
    if matches!(path, "/healthz" | "/api/healthz")
        // The dashboard's scripts, as in every copy of Lanting: the sign-in
        // page loads them.
        || path.starts_with("/_next/")
        || request
            .extensions()
            .get::<crate::login::Caller>()
            .is_some()
    {
        return next.run(request).await;
    }
    let owner = request.extensions().get::<Owner>().copied();
    let access = state.local_access.load_full();
    let trust_header = state.trusted_proxies.is_some();
    let owner = owner.unwrap_or(Owner::Unknown);
    let refused = match owner {
        // Without trust_header the gateway listens on loopback alone.
        Owner::Elsewhere if trust_header => None,
        Owner::Elsewhere => Some(
            "the gateway takes no connection from another host without trust_header".to_string(),
        ),
        // SAFETY: geteuid has no preconditions and cannot fail.
        Owner::User(uid) if uid == 0 || uid == unsafe { libc::geteuid() } => None,
        Owner::User(uid) => tokio::task::spawn_blocking(move || {
            allowed(uid, &account(uid), &access, trust_header).err()
        })
        .await
        .unwrap_or_else(|e| Some(format!("the caller's user could not be looked up: {e}"))),
        Owner::Unknown if access.users.iter().any(|user| user == EVERYONE) => None,
        Owner::Unknown => Some(
            "the gateway could not tell which user of its host opened this connection, so it \
             does not answer it: try again. If every request is refused so, this kernel or \
             container shows the gateway neither sock_diag nor /proc/net/tcp (see Users of the \
             host in configuration.md)"
                .to_string(),
        ),
    };
    let Some(why) = refused else {
        return next.run(request).await;
    };
    let due = SAID
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .due(owner, Instant::now());
    if let Some(unlogged) = due {
        warn!(
            ?owner,
            method = %request.method(),
            path,
            unlogged,
            "refusing a user of this host: {why}"
        );
    }
    let page = !path.starts_with("/api/") && !path.starts_with("/ws/");
    if request
        .extensions()
        .get::<crate::dashboard::SameOrigin>()
        .is_some()
        && page
    {
        return (StatusCode::FORBIDDEN, why).into_response();
    }
    (
        StatusCode::FORBIDDEN,
        Json(serde_json::json!({ "error": why })),
    )
        .into_response()
}

/// Says, as the gateway starts, what `[local_access]` leaves open.
pub fn warn_open(access: &LocalAccess, proxies: Option<&[crate::auth::IpCidr]>) {
    if access.users.iter().any(|user| user == EVERYONE) {
        warn!(
            "[local_access] users has \"*\": every user of this host, the chat apps' adapters \
             too, may use the management API"
        );
    } else if access.users.is_empty()
        && proxies.is_some_and(|p| p.iter().any(|net| net.covers_loopback()))
    {
        warn!(
            "trust_header takes the identity header from this host, and [local_access] users does \
             not say which user the proxy runs as: every user may set it but those of units with \
             DynamicUser=yes and those named lanting-... or havn-..., as adapters and wake-checks \
             are. Name the proxy's, such as users = [\"www-data\"]"
        );
    }
}

/// `[local_access]`, as the config watcher swaps it.
pub type Handle = Arc<ArcSwap<LocalAccess>>;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::net::{Ipv4Addr, Ipv6Addr};
    use std::os::fd::IntoRawFd as _;

    use axum::Router;
    use axum::body::Body;
    use axum::http::header;
    use axum::routing::get;
    use tower::ServiceExt as _;

    use super::*;

    /// A user no test host gives an account.
    const STRANGER: u32 = 54_321;

    fn root() -> bool {
        // SAFETY: geteuid has no preconditions and cannot fail.
        unsafe { libc::geteuid() == 0 }
    }

    fn me() -> u32 {
        // SAFETY: geteuid has no preconditions and cannot fail.
        unsafe { libc::geteuid() }
    }

    /// A socket opened as `uid`, by a thread that takes its filesystem uid,
    /// which is whose the kernel makes a socket.
    fn connect_as(uid: u32, to: SocketAddr) -> std::net::TcpStream {
        std::thread::spawn(move || {
            // SAFETY: an integer argument; it changes this thread alone,
            // which ends here.
            unsafe { libc::syscall(libc::SYS_setfsuid, uid) };
            std::net::TcpStream::connect(to).expect("connect")
        })
        .join()
        .expect("thread")
    }

    async fn accepted(listener: &TcpListener) -> (TcpStream, SocketAddr) {
        listener.accept().await.expect("accept")
    }

    #[tokio::test]
    async fn the_user_at_the_other_end_is_told_over_ipv4_and_ipv6() {
        let v4 = TcpListener::bind(any_port()).await.unwrap();
        let v4_at = v4.local_addr().unwrap();
        let mut ends = vec![(v4, v4_at)];
        if let Ok(v6) = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).await {
            let at = v6.local_addr().unwrap();
            ends.push((v6, at));
        }
        // One that takes both, as `[::]` does.
        if let Ok(both) = TcpListener::bind((Ipv6Addr::UNSPECIFIED, 0)).await {
            let port = both.local_addr().unwrap().port();
            ends.push((both, SocketAddr::from((Ipv4Addr::LOCALHOST, port))));
        }
        for (listener, to) in &ends {
            let mut from = vec![(me(), std::net::TcpStream::connect(to).unwrap())];
            if root() {
                from.push((STRANGER, connect_as(STRANGER, *to)));
            }
            for (uid, client) in from {
                let (stream, peer) = accepted(listener).await;
                assert_eq!(owner_of(&stream, peer), Owner::User(uid), "{to}");
                let here = stream.local_addr().unwrap();
                assert_eq!(sock_diag(peer, here).unwrap(), Found::Of(uid), "{to}");
                assert_eq!(proc_net(peer, here).unwrap(), Found::Of(uid), "{to}");
                // A kernel without tcp_diag says that there is none, one
                // without sock_diag nothing.
                for diag in [
                    Ok(Found::None),
                    Err(io::Error::from_raw_os_error(libc::EPROTONOSUPPORT)),
                ] {
                    let owner = judged(
                        diag,
                        || proc_net(peer, here),
                        || held(&stream),
                        || from_this_host(peer, here),
                    );
                    assert_eq!(owner, Owner::User(uid), "{to}");
                }
                drop(client);
            }
        }
        // An IPv4 connection of a socket that is IPv6's.
        if ends.len() > 1 {
            let mapped = SocketAddr::from((Ipv4Addr::LOCALHOST.to_ipv6_mapped(), v4_at.port()));
            let client = std::net::TcpStream::connect(mapped).unwrap();
            let (stream, peer) = accepted(&ends[0].0).await;
            assert_eq!(owner_of(&stream, peer), Owner::User(me()));
            drop(client);
        }
    }

    fn any_port() -> SocketAddr {
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0))
    }

    #[tokio::test]
    async fn a_connection_its_process_closed_is_nobodys_not_roots() {
        let listener = TcpListener::bind(any_port()).await.unwrap();
        let at = listener.local_addr().unwrap();
        for reset in [false, true] {
            let client = std::net::TcpStream::connect(at).unwrap();
            if reset {
                let now = libc::linger {
                    l_onoff: 1,
                    l_linger: 0,
                };
                // SAFETY: an open socket, and `now` valid for reads.
                let set = unsafe {
                    libc::setsockopt(
                        client.as_raw_fd(),
                        libc::SOL_SOCKET,
                        libc::SO_LINGER,
                        (&raw const now).cast(),
                        libc::socklen_t::try_from(size_of_val(&now)).unwrap(),
                    )
                };
                assert_eq!(set, 0);
            }
            // SAFETY: the descriptor is the client's, closed once.
            unsafe { libc::close(client.into_raw_fd()) };
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            let (stream, peer) = accepted(&listener).await;
            assert_eq!(owner_of(&stream, peer), Owner::Unknown, "reset: {reset}");
        }
        // One that only sends no more is still its process's.
        let client = std::net::TcpStream::connect(at).unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        let (stream, peer) = accepted(&listener).await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(owner_of(&stream, peer), Owner::User(me()));
    }

    #[test]
    fn what_the_kernel_says_of_a_socket_nobody_holds_is_not_taken() {
        let answer = |state: u8, uid: u32, inode: u32| {
            let mut out = vec![0_u8; NETLINK_HEADER + DIAG_ANSWER];
            out[4..6].copy_from_slice(&SOCK_DIAG_BY_FAMILY.to_ne_bytes());
            out[NETLINK_HEADER + 1] = state;
            let at = NETLINK_HEADER + DIAG_UID;
            out[at..at + 4].copy_from_slice(&uid.to_ne_bytes());
            out[at + 4..at + 8].copy_from_slice(&inode.to_ne_bytes());
            out
        };
        let read = |bytes: &[u8]| diag_answer(bytes).ok();
        assert_eq!(read(&answer(TCP_ESTABLISHED, 33, 9)), Some(Found::Of(33)));
        assert_eq!(
            read(&answer(TCP_FIN_WAIT2, 0, 0)),
            Some(Found::Unheld),
            "closed"
        );
        assert_eq!(
            read(&answer(2, 0, 9)),
            Some(Found::Unheld),
            "still connecting"
        );
        assert_eq!(read(&answer(10, 0, 9)), Some(Found::Unheld), "a listener");
        assert_eq!(read(&answer(TCP_ESTABLISHED, 33, 9)[..60]), None, "cut");
        assert_eq!(read(&[]), None);
        // As the kernel answers when it has none, and when it has no tcp_diag.
        let mut none = vec![0_u8; 36];
        none[4..6].copy_from_slice(&2_u16.to_ne_bytes());
        none[16..20].copy_from_slice(&(-libc::ENOENT).to_ne_bytes());
        assert_eq!(read(&none), Some(Found::None));
        none[16..20].copy_from_slice(&(-libc::EPERM).to_ne_bytes());
        assert_eq!(read(&none), None);
    }

    #[test]
    fn a_socket_not_found_is_looked_for_again_and_never_taken_for_another_hosts() {
        let unasked = || -> io::Result<Found> { panic!("/proc is not read") };
        let failed = || io::Error::from_raw_os_error(libc::EPERM);
        // Of this host: what /proc says, else unknown.
        for diag in [Ok(Found::None), Err(failed())] {
            let again = diag.as_ref().map(|f| *f).map_err(|_| failed());
            let by = |proc: io::Result<Found>| {
                let diag = again.as_ref().map(|f| *f).map_err(|_| failed());
                judged(diag, || proc, || true, || true)
            };
            assert_eq!(by(Ok(Found::Of(33))), Owner::User(33));
            assert_eq!(by(Ok(Found::None)), Owner::Unknown);
            assert_eq!(by(Err(failed())), Owner::Unknown);
            assert_eq!(
                judged(diag, unasked, || false, || true),
                Owner::Unknown,
                "this end is gone"
            );
        }
        assert_eq!(
            judged(Ok(Found::Unheld), unasked, || true, || true),
            Owner::Unknown
        );
        assert_eq!(
            judged(Ok(Found::Of(33)), unasked, || false, || true),
            Owner::Unknown
        );
        assert_eq!(
            judged(Ok(Found::None), unasked, || true, || false),
            Owner::Elsewhere
        );
    }

    #[test]
    fn a_uid_may_be_a_number_in_config_toml() {
        let users = |text: &str| toml::from_str::<LocalAccess>(text).map(|a| a.users);
        assert_eq!(
            users("users = [33, \"ada\", \"1000\"]").unwrap(),
            ["33", "ada", "1000"]
        );
        assert_eq!(users("").unwrap(), [""; 0]);
        for wrong in ["users = [-1]", "users = [1.5]", "users = \"ada\""] {
            assert!(users(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn refusals_of_one_user_are_logged_once_a_minute() {
        let mut said = Said::default();
        let now = Instant::now();
        let (a, b) = (Owner::User(997), Owner::User(998));
        assert_eq!(said.due(a, now), Some(0));
        assert_eq!(said.due(a, now), None);
        assert_eq!(said.due(a, now + SAID_EVERY / 2), None);
        assert_eq!(said.due(b, now), Some(0), "another user's are not held");
        assert_eq!(said.due(a, now + SAID_EVERY), Some(2));
        assert_eq!(said.due(a, now + SAID_EVERY), None);
    }

    #[test]
    fn an_entry_that_cannot_be_read_is_not_taken_for_none() {
        assert_eq!(entry_of::<u32>(|_| (0, None)).unwrap(), None);
        for error in [libc::EIO, libc::EMFILE, libc::ENOENT, libc::ERANGE] {
            let failed = entry_of::<u32>(|_| (error, None)).unwrap_err();
            assert_eq!(failed.raw_os_error(), Some(error));
        }
        // One larger than the room there was first.
        let entry = entry_of(|buf| match buf.len() {
            0..100_000 => (libc::ERANGE, None),
            _ => (0, Some(7)),
        });
        assert_eq!(entry.unwrap(), Some(7));

        // Then nobody is let in by it, not even as the proxy: only a uid that
        // is listed.
        let failed = || Err(io::Error::from_raw_os_error(libc::EIO));
        let users = |users: &[&str]| LocalAccess {
            users: users.iter().map(|u| (*u).to_string()).collect(),
        };
        for trust_header in [false, true] {
            for access in [users(&[]), users(&["www-data"])] {
                let why = allowed(33, &failed(), &access, trust_header).unwrap_err();
                assert!(why.contains("could not look up"), "{why}");
            }
            assert!(allowed(33, &failed(), &users(&["33"]), trust_header).is_ok());
        }
    }

    #[test]
    fn a_table_of_proc_is_read() {
        // As a little-endian kernel writes it.
        let table = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
            0: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 11 1 0\n\
            1: 0100007F:9C40 0100007F:1F90 01 00000000:00000000 00:00000000 00000000   997        0 22 1 0\n\
            2: 0100007F:9C41 0100007F:1F90 05 00000000:00000000 00:00000000 00000000     0        0 0 1 0\n\
            3: 0000000000000000FFFF00000100007F:9C42 0000000000000000FFFF00000100007F:1F90 01 \
               00000000:00000000 00:00000000 00000000   998        0 33 1 0\n";
        if cfg!(target_endian = "big") {
            return;
        }
        let gateway = SocketAddr::from((Ipv4Addr::LOCALHOST, 8080));
        let of = |port| {
            in_table(
                table,
                SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
                gateway,
            )
        };
        assert_eq!(of(40000), Some((997, 22)));
        assert_eq!(of(40001), None, "closed by its process");
        assert_eq!(of(40002), Some((998, 33)));
        assert_eq!(of(40003), None);
    }

    #[test]
    fn this_hosts_addresses_are_told_from_others() {
        assert!(on_this_host(IpAddr::V4(Ipv4Addr::new(127, 9, 9, 9))));
        assert!(on_this_host(IpAddr::V6(Ipv6Addr::LOCALHOST)));
        assert!(on_this_host(IpAddr::V6(
            Ipv4Addr::LOCALHOST.to_ipv6_mapped()
        )));
        // Documentation's, no host's.
        assert!(!on_this_host(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 77))));
        assert!(!on_this_host("2001:db8::77".parse().unwrap()));
        let at = |ip: &str| SocketAddr::new(ip.parse().unwrap(), 1);
        for here in ["127.0.0.1", "::1", "::ffff:127.0.0.1"] {
            assert!(from_this_host(at("192.0.2.77"), at(here)), "{here}");
        }
        assert!(!from_this_host(at("192.0.2.77"), at("192.0.2.1")));
    }

    #[test]
    fn who_is_let_in() {
        let named = |name: &str, admin| Account {
            name: Some(name.into()),
            admin,
        };
        let users = |users: &[&str]| LocalAccess {
            users: users.iter().map(|u| (*u).to_string()).collect(),
        };
        let none = users(&[]);
        let may = |uid, account: &Account, access: &LocalAccess, trust_header| {
            allowed(uid, &Ok(account.clone()), access, trust_header).is_ok()
        };
        let adapter = named("lanting-tg", false);
        let proxy = named("www-data", false);
        for (uid, account) in [
            (997, &adapter),
            (995, &named("lanting-wakecheck", false)),
            (33, &proxy),
            (1000, &named("bob", false)),
            (0xEF00, &Account::default()),
            (0xFFEF, &Account::default()),
            (65534, &named("nobody", false)),
            (STRANGER, &Account::default()),
        ] {
            assert!(!may(uid, account, &none, false), "{uid}");
        }
        assert!(may(1000, &named("ada", true), &none, false));

        // Named, by name or uid, and nobody else.
        let listed = users(&["www-data", "1000"]);
        for trust_header in [false, true] {
            assert!(may(33, &proxy, &listed, trust_header));
            assert!(may(1000, &named("bob", false), &listed, trust_header));
            assert!(!may(997, &adapter, &listed, trust_header));
            assert!(!may(34, &named("backup", false), &listed, trust_header));
            assert!(may(997, &adapter, &users(&["*"]), trust_header));
        }

        // With a proxy whose user is not named, all but those known to
        // handle strangers' input.
        assert!(may(33, &proxy, &none, true));
        assert!(may(65532, &Account::default(), &none, true));
        assert!(!may(997, &adapter, &none, true));
        assert!(!may(996, &named("havn-tg", false), &none, true));
        assert!(!may(61184, &Account::default(), &none, true));

        let why = allowed(997, &Ok(adapter.clone()), &none, false).unwrap_err();
        assert!(why.contains("lanting-tg (uid 997)"), "{why}");
        assert!(why.contains("/api/v1/channel only"), "{why}");
        let wakecheck = Ok(named("lanting-wakecheck", false));
        let why = allowed(995, &wakecheck, &none, false).unwrap_err();
        assert!(!why.contains("[local_access]"), "not to be let in: {why}");
        // It may be no adapter's.
        let why = allowed(61184, &Ok(Account::default()), &none, false).unwrap_err();
        assert!(
            why.contains("DynamicUser=yes") && why.contains("User="),
            "{why}"
        );
        let why = allowed(33, &Ok(proxy.clone()), &none, false).unwrap_err();
        assert!(why.contains("www-data (uid 33)"), "{why}");
        assert!(why.contains("[local_access]"), "{why}");
        assert!(why.contains("users = [\"www-data\"]"), "{why}");
    }

    #[test]
    fn an_account_is_looked_up() {
        assert_eq!(account(0).unwrap().name.as_deref(), Some("root"));
        assert_eq!(account(STRANGER).unwrap(), Account::default());
    }

    async fn asked(app: &Router, method: &str, path: &str, owner: Option<Owner>) -> (u16, String) {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, "127.0.0.1:8080")
            .body(Body::empty())
            .expect("request");
        if let Some(owner) = owner {
            request.extensions_mut().insert(ConnectInfo(Connection {
                addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 40000)),
                owner,
            }));
        }
        let answer = app.clone().oneshot(request).await.expect("answer");
        let status = answer.status().as_u16();
        let body = axum::body::to_bytes(answer.into_body(), 1 << 20)
            .await
            .expect("body");
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    #[tokio::test]
    async fn listen_gives_a_strange_user_only_what_an_adapter_needs() {
        let (state, _) = crate::auth::tests::state_with(false).await;
        let app = crate::host_port(crate::management(), state.clone());
        let stranger = Some(Owner::User(STRANGER));
        for (method, path) in [
            ("GET", "/agents"),
            ("GET", "/me"),
            ("GET", "/auth/info"),
            ("GET", "/settings/packs"),
            ("GET", "/settings/chat-apps"),
            ("POST", "/settings/update/start"),
            ("POST", "/people"),
            ("POST", "/login/link"),
            ("GET", "/ws/chat/x"),
            ("POST", "/v1/llm/anthropic"),
        ] {
            for owner in [
                stranger,
                Some(Owner::Elsewhere),
                Some(Owner::User(0xEF00)),
                Some(Owner::Unknown),
                None,
            ] {
                let (status, body) = asked(&app, method, path, owner).await;
                assert_eq!(status, 403, "{method} {path} {owner:?}: {body}");
            }
        }
        for owner in [Owner::User(0), Owner::User(me())] {
            assert_eq!(asked(&app, "GET", "/agents", Some(owner)).await.0, 200);
        }
        // What asks for a token or a secret of its own.
        assert_eq!(asked(&app, "GET", "/healthz", stranger).await.0, 200);
        for (method, path) in [
            ("GET", "/api/v1/channel?channel=telegram&account=a"),
            ("POST", "/api/v1/channel/files"),
            ("GET", "/api/v1/channel/files/a/b"),
            ("POST", "/hooks/x"),
        ] {
            let (_, body) = asked(&app, method, path, stranger).await;
            assert!(!body.contains("management API"), "{method} {path}: {body}");
        }
        // Named in config.toml, which applies in place.
        state.local_access.store(Arc::new(LocalAccess {
            users: vec![STRANGER.to_string()],
        }));
        assert_eq!(asked(&app, "GET", "/agents", stranger).await.0, 200);
        assert_eq!(
            asked(&app, "GET", "/agents", Some(Owner::Unknown)).await.0,
            403
        );
    }

    #[tokio::test]
    async fn the_dashboards_port_asks_whose_a_connection_is_unless_people_sign_in() {
        let (state, user) = crate::auth::tests::state_with(false).await;
        let app = crate::dashboard::router(crate::management(), state.clone());
        let stranger = Some(Owner::User(STRANGER));
        let (status, body) = asked(&app, "GET", "/api/agents", stranger).await;
        assert_eq!(status, 403);
        assert!(body.starts_with("{\"error\""), "{body}");
        // A browser is told in words.
        let (status, body) = asked(&app, "GET", "/", stranger).await;
        assert_eq!(status, 403);
        assert!(body.starts_with("the uid 54321"), "{body}");
        assert_eq!(asked(&app, "GET", "/ws/chat/x", stranger).await.0, 403);
        assert_eq!(asked(&app, "GET", "/api/healthz", stranger).await.0, 200);
        assert_eq!(
            asked(&app, "GET", "/api/agents", Some(Owner::User(0)))
                .await
                .0,
            200
        );

        lanting_db::repo::logins::turn_on(&state.db, user, "ada", None)
            .await
            .unwrap();
        assert_eq!(asked(&app, "GET", "/api/agents", stranger).await.0, 401);
        assert_eq!(asked(&app, "GET", "/api/auth/info", stranger).await.0, 200);
        assert_ne!(asked(&app, "GET", "/_next/x.js", stranger).await.0, 403);
        assert_ne!(asked(&app, "GET", "/login", stranger).await.0, 403);
    }

    #[tokio::test]
    async fn an_identity_header_is_not_taken_from_an_adapter() {
        let (state, user) = crate::auth::tests::state_with(true).await;
        let app = Router::new()
            .route("/agents", get(crate::api::agents::list))
            .layer(axum::middleware::from_fn_with_state(state.clone(), guard))
            .layer(axum::middleware::from_fn(known_connection))
            .with_state(state);
        let call = |owner| {
            let mut request = Request::builder()
                .uri("/agents")
                .header("x-user-id", user.to_string())
                .body(Body::empty())
                .expect("request");
            request.extensions_mut().insert(ConnectInfo(Connection {
                addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 40000)),
                owner,
            }));
            let app = app.clone();
            async move { app.oneshot(request).await.expect("answer").status() }
        };
        assert_eq!(call(Owner::User(0xEF00)).await, StatusCode::FORBIDDEN);
        assert_eq!(call(Owner::Unknown).await, StatusCode::FORBIDDEN);
        // allowed_proxies says whether it may.
        assert_eq!(call(Owner::Elsewhere).await, StatusCode::OK);
        assert_eq!(call(Owner::User(STRANGER)).await, StatusCode::OK);
    }
}
